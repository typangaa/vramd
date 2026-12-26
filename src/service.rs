//! Shared state between the daemon, which starts and stops a server, and the
//! gate, which holds and forwards its clients' requests.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Stopped,
    Starting,
    /// Requests may be forwarded.
    Running,
    /// New requests are held while the in-flight ones finish.
    Draining,
    /// Held while its VRAM changes; the server is up.
    Resizing,
    Stopping,
}

#[derive(Debug)]
pub struct Handle {
    name: String,
    state: watch::Sender<State>,
    in_flight: AtomicUsize,
    waiting: AtomicUsize,
    last_active: Mutex<Instant>,
    timeouts: Mutex<Timeouts>,
}

/// What the gate goes by for each new request.
#[derive(Debug, Clone, Copy, Default)]
pub struct Timeouts {
    pub max_hold: Duration,
    /// Longest wait for the server to begin its answer.
    pub response: Duration,
}

/// One forwarded request. Keep it alive until the response body ends.
#[derive(Debug)]
pub struct InFlight(Arc<Handle>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.touch();
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Waiting<'a>(&'a Handle);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Handle {
    pub fn new(name: &str, state: State) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            state: watch::Sender::new(state),
            in_flight: AtomicUsize::new(0),
            waiting: AtomicUsize::new(0),
            last_active: Mutex::new(Instant::now()),
            timeouts: Mutex::default(),
        })
    }

    pub fn timeouts(&self) -> Timeouts {
        *self.timeouts.lock().expect("lock")
    }

    pub fn set_timeouts(&self, new: Timeouts) {
        *self.timeouts.lock().expect("lock") = new;
    }

    pub fn state(&self) -> State {
        *self.state.borrow()
    }

    pub fn set_state(&self, state: State) {
        if state == State::Running {
            self.touch();
        }
        self.turn(state);
    }

    /// Running again after a resize, which is no sign of use.
    pub fn resume(&self) {
        self.turn(State::Running);
    }

    fn turn(&self, new: State) {
        if self.state.send_replace(new) != new {
            let state = format!("{new:?}").to_lowercase();
            eprintln!("vramd: service {}: {state}", self.name);
        }
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    /// Requests held until the server is running.
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// Zero while anything is in flight or waiting.
    pub fn idle_for(&self) -> Duration {
        if self.in_flight() > 0 || self.waiting() > 0 {
            return Duration::ZERO;
        }
        self.last_active.lock().expect("lock").elapsed()
    }

    fn touch(&self) {
        *self.last_active.lock().expect("lock") = Instant::now();
    }

    /// Wait until the server is running, without counting as someone who needs it.
    pub async fn up(&self, max_hold: Duration) -> bool {
        let mut state = self.state.subscribe();
        let up = tokio::time::timeout(max_hold, state.wait_for(|s| *s == State::Running));
        let up = up.await.is_ok_and(|s| s.is_ok());
        up
    }

    /// Wait until the server is running, then count one request in flight.
    /// Waiting is also how the daemon learns that the server is wanted.
    /// `None` when it did not come within `max_hold`.
    pub async fn enter(self: &Arc<Self>, max_hold: Duration) -> Option<InFlight> {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let _waiting = Waiting(self);
        let mut state = self.state.subscribe();
        let entered = tokio::time::timeout(max_hold, async {
            loop {
                if state.wait_for(|s| *s == State::Running).await.is_err() {
                    return None;
                }
                // Count first, then look again: a drain may have just begun.
                self.in_flight.fetch_add(1, Ordering::SeqCst);
                let guard = InFlight(self.clone());
                if self.state() == State::Running {
                    return Some(guard);
                }
            }
        })
        .await;
        entered.ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn holds_until_running() {
        let h = Handle::new("t", State::Stopped);
        let t = tokio::spawn({
            let h = h.clone();
            async move { h.enter(Duration::from_secs(5)).await }
        });
        while h.waiting() == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(h.idle_for(), Duration::ZERO);
        h.set_state(State::Running);
        let guard = t.await.unwrap().unwrap();
        assert_eq!((h.in_flight(), h.waiting()), (1, 0));
        assert!(h.up(Duration::ZERO).await);
        drop(guard);
        assert_eq!(h.in_flight(), 0);
    }

    #[tokio::test]
    async fn gives_up_after_max_hold() {
        let h = Handle::new("t", State::Draining);
        assert!(h.enter(Duration::from_millis(20)).await.is_none());
        assert!(!h.up(Duration::from_millis(20)).await);
        assert_eq!(h.waiting(), 0);
    }
}
