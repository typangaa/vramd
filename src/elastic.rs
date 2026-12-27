//! Change the VRAM of a running server, and check that it happened.
//!
//! The caller drains the server first (Strata refuses, HTTP 400, while batch
//! slots are decoding), stops it instead on any error, and resizes again when
//! a restarted server has lost the setting (see `over`).

use std::future::Future;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use http_body_util::{BodyExt, Limited};
use hyper::header::HeaderValue;
use tokio::net::TcpStream;
use tokio::process::Command;

use crate::client;
use crate::config::{fill, Hook};
use crate::probe::{GpuProcess, Snapshot};
use crate::sched::RESIZE_MARGIN_MIB;

/// Looks at the card this often after a shrink, this far apart.
const SETTLE_TRIES: u32 = 8;
const SETTLE: Duration = Duration::from_millis(250);

/// What the server really holds, and could: per card, on whichever of its
/// cards that is most.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Measured {
    pub server_mib: u64,
    /// Its own memory and what is free beside it.
    pub room_mib: u64,
}

/// The processes on `cards` whose control group is `own`. `None` when a card
/// cannot be read or nothing there is.
pub fn measure(snap: &Snapshot, own: impl Fn(&str) -> bool, cards: &[u32]) -> Option<Measured> {
    let mut most = Measured::default();
    for index in cards {
        let card = snap.gpus.iter().find(|g| g.index == *index)?;
        let ours = |p: &&GpuProcess| p.uuid == card.uuid && own(&p.cgroup);
        let own: u64 = snap.processes.iter().filter(ours).map(|p| p.used_mib).sum();
        most.server_mib = most.server_mib.max(own);
        most.room_mib = most.room_mib.max(own.saturating_add(card.free_mib));
    }
    (most.server_mib > 0).then_some(most)
}

/// Grown well past what it was asked to be, as after a restart. A server that
/// landed a step high grows a little more while it decodes: that is not it.
pub fn over(server_mib: u64, target_mib: u64) -> bool {
    server_mib > target_mib.saturating_add(2 * RESIZE_MARGIN_MIB)
}

/// Make the server use `target` on each of its cards, or with `None` run a
/// `restore` hook. Returns its real size, which is an error if above `limit`: a server may say yes
/// without getting there.
pub async fn resize<F, Fut>(
    (backend, key): (&str, Option<&HeaderValue>),
    hook: &Hook,
    target: Option<u64>,
    limit: u64,
    timeout: Duration,
    probe: F,
) -> Result<u64>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<Measured>>,
{
    let work = async {
        // Counted on the card with the most room: leaving that much free, the
        // server is above `target` on none.
        let mut room = probe().await?.room_mib;
        let asked = target.unwrap_or(0);
        call((backend, key), hook, asked, room.saturating_sub(asked)).await?;
        let mut now = probe().await?;
        let Some(target) = target else {
            return Ok(now.server_mib);
        };
        for _ in 1..SETTLE_TRIES {
            if now.server_mib <= limit {
                return Ok(now.server_mib);
            }
            if now.room_mib > room + RESIZE_MARGIN_MIB {
                // A job beside it ended: that much is free without shrinking.
                room = now.room_mib;
                call((backend, key), hook, asked, room.saturating_sub(asked)).await?;
            }
            tokio::time::sleep(SETTLE).await;
            now = probe().await?;
        }
        let size = now.server_mib;
        bail!("still {size} MiB after asking for {target} MiB (at most {limit})")
    };
    tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| anyhow!("resize timed out after {timeout:?}"))?
}

/// Run the hook. Dropping this kills a command and closes a connection.
async fn call(
    (backend, key): (&str, Option<&HeaderValue>),
    hook: &Hook,
    target_mib: u64,
    free_mib: u64,
) -> Result<()> {
    let filled = |t: &String| fill(t, target_mib, free_mib);
    match hook {
        Hook::Command(argv) => {
            let argv: Vec<String> = argv.iter().map(filled).collect();
            let status = Command::new(&argv[0])
                .args(&argv[1..])
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .status()
                .await?;
            if !status.success() {
                bail!("{}: {status}", argv[0]);
            }
        }
        Hook::Http { path, method, body } => {
            let stream = TcpStream::connect(backend).await?;
            // No Origin header: Strata refuses its control routes to browsers.
            let route = (method.as_str(), backend, &*filled(path));
            let response = client::send(stream, route, key, filled(body).into()).await?;
            let status = response.status();
            if !status.is_success() {
                let body = Limited::new(response.into_body(), 4096).collect().await;
                let text = body.map(|b| b.to_bytes()).unwrap_or_default();
                bail!("refused: {status} {}", String::from_utf8_lossy(&text));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    use std::sync::Arc;

    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::{Json, Router};

    use super::*;

    const CARD: u64 = 24_000;
    const FULL: u64 = 23_000;
    const FLOOR: u64 = 6_000;
    const SECOND: Duration = Duration::from_secs(5);

    #[derive(Clone, Copy, PartialEq)]
    enum Mood {
        Works,
        Refuses,
        Hangs,
        /// Says yes and does nothing.
        Lies,
        /// Stops at the next 512 MiB step above what it was asked for.
        Coarse,
    }

    fn key() -> HeaderValue {
        "Bearer llm-key".parse().unwrap()
    }

    /// Like Strata: told how much to leave free, never below its floor. It
    /// answers only to its key.
    async fn server(mood: Mood) -> (String, Arc<AtomicU64>) {
        let size = Arc::new(AtomicU64::new(FULL));
        let state = size.clone();
        let app = Router::new().route(
            "/v1/vram",
            post(
                move |headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                    if headers.get("authorization") != Some(&key()) {
                        return (StatusCode::UNAUTHORIZED, "no key");
                    }
                    match mood {
                        Mood::Refuses => {
                            return (StatusCode::BAD_REQUEST, "batch slots are decoding")
                        }
                        Mood::Hangs => std::future::pending().await,
                        Mood::Lies => {}
                        Mood::Works | Mood::Coarse => {
                            let mut next = body["reserve_mib"]
                                .as_u64()
                                .map_or(FULL, |free| CARD.saturating_sub(free).clamp(FLOOR, FULL));
                            if mood == Mood::Coarse {
                                next = next.next_multiple_of(512);
                            }
                            state.store(next, SeqCst);
                        }
                    }
                    (StatusCode::OK, "ok")
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (address, size)
    }

    fn hook(body: &str) -> Hook {
        Hook::Http {
            path: "/v1/vram".into(),
            method: "POST".into(),
            body: body.into(),
        }
    }

    async fn shrink(backend: &str, size: &AtomicU64, target: u64, limit: Duration) -> Result<u64> {
        let hook = hook("{\"reserve_mib\":{free_mib}}");
        resize(
            (backend, Some(&key())),
            &hook,
            Some(target),
            target + RESIZE_MARGIN_MIB,
            limit,
            || async {
                let server_mib = size.load(SeqCst);
                Ok(Measured {
                    server_mib,
                    room_mib: CARD,
                })
            },
        )
        .await
    }

    #[tokio::test]
    async fn a_job_that_ends_beside_it_does_not_spoil_a_shrink() {
        let (backend, size) = server(Mood::Works).await;
        let looks = AtomicU64::new(0);
        let probe = || async {
            // 6000 MiB more from the second look on.
            let gone = looks.fetch_add(1, SeqCst) > 0;
            Ok(Measured {
                server_mib: size.load(SeqCst),
                room_mib: if gone { CARD } else { CARD - 6_000 },
            })
        };
        let (key, hook) = (key(), hook("{\"reserve_mib\":{free_mib}}"));
        let limit = 10_000 + RESIZE_MARGIN_MIB;
        let to = (&*backend, Some(&key));
        let done = resize(to, &hook, Some(10_000), limit, 5 * SECOND, probe).await;
        assert_eq!(done.unwrap(), 10_000);
    }

    #[tokio::test]
    async fn shrinks_restores_and_resizes_again_after_a_restart() {
        let (backend, size) = server(Mood::Works).await;
        assert_eq!(
            shrink(&backend, &size, 10_000, SECOND).await.unwrap(),
            10_000
        );
        // A restart loses the setting; asking again brings it back.
        size.store(FULL, SeqCst);
        assert!(over(size.load(SeqCst), 10_000));
        assert_eq!(
            shrink(&backend, &size, 10_000, SECOND).await.unwrap(),
            10_000
        );
        let undo = hook("{\"reserve_mib\":null}");
        let key = key();
        let back = resize((&backend, Some(&key)), &undo, None, 0, SECOND, || async {
            let server_mib = size.load(SeqCst);
            Ok(Measured {
                server_mib,
                room_mib: CARD,
            })
        });
        assert_eq!(back.await.unwrap(), FULL);
    }

    #[tokio::test]
    async fn a_server_that_moves_in_steps_still_makes_room() {
        let (backend, size) = server(Mood::Coarse).await;
        // The scheduler asks `RESIZE_MARGIN_MIB` below what must be free.
        for fits in [10_241, 10_500, 10_752] {
            let hook = hook("{\"reserve_mib\":{free_mib}}");
            let target = Some(fits - RESIZE_MARGIN_MIB);
            let key = key();
            let got = resize(
                (&backend, Some(&key)),
                &hook,
                target,
                fits,
                SECOND,
                || async {
                    let server_mib = size.load(SeqCst);
                    Ok(Measured {
                        server_mib,
                        room_mib: CARD,
                    })
                },
            );
            let landed = got.await.unwrap();
            assert!(landed <= fits);
            // Its buffers while decoding do not start another resize.
            assert!(!over(landed + 100, fits - RESIZE_MARGIN_MIB));
        }
    }

    #[tokio::test]
    async fn refusal_hang_and_lies_are_errors() {
        for (mood, target, limit, why) in [
            (Mood::Refuses, 10_000, SECOND, "batch slots"),
            (Mood::Hangs, 10_000, Duration::from_millis(100), "timed out"),
            (Mood::Lies, 10_000, SECOND, "still 23000 MiB"),
            (Mood::Works, 1_000, SECOND, "still 6000 MiB"),
        ] {
            let (backend, size) = server(mood).await;
            let error = shrink(&backend, &size, target, limit).await.unwrap_err();
            assert!(error.to_string().contains(why), "{error:#}");
        }
    }

    #[tokio::test]
    async fn commands_are_filled_in_and_must_succeed() {
        let run = |script: &str| {
            let hook = Hook::Command(vec!["sh".into(), "-c".into(), script.into()]);
            async move { call(("", None), &hook, 100, 200).await }
        };
        run("test {target_mib}-{free_mib} = 100-200").await.unwrap();
        assert!(run("exit 3").await.is_err());
    }

    #[test]
    fn measures_the_unit_on_all_its_cards() {
        let snap: Snapshot = serde_json::from_str(
            r#"{"gpus":[{"index":1,"uuid":"b","total_mib":100,"free_mib":40},
                        {"index":2,"uuid":"c","total_mib":100,"free_mib":70}],
                "processes":[{"uuid":"b","pid":1,"used_mib":50,"cgroup":"/x/llm.service"},
                             {"uuid":"b","pid":2,"used_mib":10,"cgroup":"/x/other.service"},
                             {"uuid":"c","pid":1,"used_mib":30,"cgroup":"/x/llm.service"}],
                "ram_total_mib":1,"ram_available_mib":1,"cpus":1}"#,
        )
        .unwrap();
        let on = |unit: &str, cards: &[u32]| {
            measure(&snap, |group| group.split('/').any(|c| c == unit), cards)
                .map(|m| (m.server_mib, m.room_mib))
        };
        assert_eq!(on("llm.service", &[1]), Some((50, 90)));
        // The most of each, though on different cards.
        assert_eq!(on("llm.service", &[1, 2]), Some((50, 100)));
        assert_eq!(on("llm.service", &[2, 1]), Some((50, 100)));
        // Card 0 cannot be read: what is there is not known.
        assert_eq!(on("llm.service", &[1, 0]), None);
        assert_eq!(on("gone.service", &[1, 2]), None);
    }
}
