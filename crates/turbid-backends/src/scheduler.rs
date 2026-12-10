//! Per-backend priority scheduler (ADR-018). Implemented by plan task T5.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::oneshot;
use turbid_core::types::Priority;

/// Most sessions whose last grant is remembered for round-robin.
pub const MAX_SESSIONS: usize = 64;

/// Hands out a fixed number of slots on one backend.
pub struct Scheduler {
    state: Mutex<State>,
}

/// One held slot. Dropping it frees the slot and hands it to the next waiter.
pub struct Permit {
    sched: Arc<Scheduler>,
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Permit").finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SchedError {
    #[error("local work is paused: {0}")]
    Paused(String),
}

type Grant = Result<(), String>;

struct Waiter {
    id: u64,
    priority: Priority,
    session: Option<String>,
    tx: oneshot::Sender<Grant>,
}

struct State {
    slots: u32,
    busy: u32,
    paused: Option<String>,
    next_id: u64,
    /// Queued waiters in arrival order (ids grow monotonically).
    waiters: Vec<Waiter>,
    /// Grant counter, used to stamp sessions for round-robin.
    tick: u64,
    /// The tick at which each session was last granted a slot.
    last_served: HashMap<Option<String>, u64>,
}

impl State {
    /// Grants free slots to the best waiters while not paused.
    fn dispatch(&mut self) {
        while self.paused.is_none() && self.busy < self.slots && !self.waiters.is_empty() {
            let Some(idx) = self.best() else { return };
            let w = self.waiters.remove(idx);
            self.tick += 1;
            self.last_served.insert(w.session.clone(), self.tick);
            self.busy += 1;
            if w.tx.send(Ok(())).is_err() {
                // The waiter is gone; take the slot back.
                self.busy -= 1;
            }
        }
        self.prune_sessions();
    }

    /// Lowest priority value first, then the session served least recently, then FIFO.
    fn best(&self) -> Option<usize> {
        self.waiters
            .iter()
            .enumerate()
            .min_by_key(|(_, w)| {
                let served = self.last_served.get(&w.session).copied().unwrap_or(0);
                (w.priority, served, w.id)
            })
            .map(|(i, _)| i)
    }

    /// Keeps the round-robin history bounded: past [`MAX_SESSIONS`] entries, forgets the
    /// least recently served sessions that are not waiting. History survives an empty
    /// queue, so a session that was just served still yields to one that was not.
    fn prune_sessions(&mut self) {
        while self.last_served.len() > MAX_SESSIONS {
            let oldest = self
                .last_served
                .iter()
                .filter(|(sess, _)| !self.waiters.iter().any(|w| &w.session == *sess))
                .min_by_key(|(_, t)| **t)
                .map(|(sess, _)| sess.clone());
            match oldest {
                Some(sess) => {
                    self.last_served.remove(&sess);
                }
                None => return,
            }
        }
    }
}

/// An `acquire` in flight. Dropping it before it resolves removes its waiter, or frees
/// the slot if one was already granted to it.
struct Pending {
    sched: Arc<Scheduler>,
    id: u64,
    rx: oneshot::Receiver<Grant>,
    resolved: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.resolved {
            return;
        }
        let mut st = self.sched.lock();
        if let Some(pos) = st.waiters.iter().position(|w| w.id == self.id) {
            st.waiters.remove(pos);
            st.prune_sessions();
            return;
        }
        if let Ok(Ok(())) = self.rx.try_recv() {
            st.busy = st.busy.saturating_sub(1);
            st.dispatch();
        }
    }
}

impl Scheduler {
    /// A scheduler with `slots` concurrent permits; `0` counts as one.
    pub fn new(slots: u32) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                slots: slots.max(1),
                busy: 0,
                paused: None,
                next_id: 0,
                waiters: Vec::new(),
                tick: 0,
                last_served: HashMap::new(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for a slot. Waiters are served by `Priority` (Interactive first), then
    /// round-robin across `session` (None counts as one session), then FIFO.
    /// Returns `Paused` immediately while paused; waiters queued when a pause starts
    /// are woken with `Paused`.
    pub async fn acquire(
        self: &Arc<Self>,
        priority: Priority,
        session: Option<&str>,
    ) -> Result<Permit, SchedError> {
        let (id, rx) = {
            let mut st = self.lock();
            if let Some(reason) = &st.paused {
                return Err(SchedError::Paused(reason.clone()));
            }
            let id = st.next_id;
            st.next_id += 1;
            let (tx, rx) = oneshot::channel();
            st.waiters.push(Waiter {
                id,
                priority,
                session: session.map(str::to_string),
                tx,
            });
            st.dispatch();
            (id, rx)
        };
        let mut pending = Pending {
            sched: self.clone(),
            id,
            rx,
            resolved: false,
        };
        let grant = (&mut pending.rx).await;
        pending.resolved = true;
        match grant {
            Ok(Ok(())) => Ok(Permit {
                sched: self.clone(),
            }),
            Ok(Err(reason)) => Err(SchedError::Paused(reason)),
            // Unreachable in practice: every waiter is answered before its sender drops.
            Err(_) => Err(SchedError::Paused(
                "the scheduler dropped this request; retry it".to_string(),
            )),
        }
    }

    /// Pauses local work: new `acquire` calls and every queued waiter get `Paused`.
    /// Permits already held stay valid.
    pub fn pause(&self, reason: String) {
        let mut st = self.lock();
        st.paused = Some(reason.clone());
        for w in st.waiters.drain(..) {
            let _ = w.tx.send(Err(reason.clone()));
        }
        st.prune_sessions();
    }

    pub fn resume(&self) {
        let mut st = self.lock();
        st.paused = None;
        st.dispatch();
    }

    pub fn paused(&self) -> Option<String> {
        self.lock().paused.clone()
    }

    pub fn busy(&self) -> u32 {
        self.lock().busy
    }

    pub fn queued(&self) -> u32 {
        u32::try_from(self.lock().waiters.len()).unwrap_or(u32::MAX)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut st = self.sched.lock();
        st.busy = st.busy.saturating_sub(1);
        st.dispatch();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use tokio::task::JoinHandle;

    /// Lets spawned tasks on the current-thread runtime run until they block.
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    /// Spawns a waiter that records `label` in `log` once granted and holds its permit
    /// until `release` fires.
    fn waiter(
        s: &Arc<Scheduler>,
        p: Priority,
        session: Option<&'static str>,
        label: &'static str,
        log: &Arc<StdMutex<Vec<&'static str>>>,
    ) -> JoinHandle<Result<Permit, SchedError>> {
        let s = s.clone();
        let log = log.clone();
        tokio::spawn(async move {
            let permit = s.acquire(p, session).await?;
            log.lock().unwrap().push(label);
            Ok(permit)
        })
    }

    /// Drops each permit as soon as its waiter is granted, so the slot passes on.
    async fn release_in_grant_order(mut pending: Vec<JoinHandle<Result<Permit, SchedError>>>) {
        while !pending.is_empty() {
            settle().await;
            let idx = pending
                .iter()
                .position(|h| h.is_finished())
                .expect("one waiter holds the slot");
            drop(pending.remove(idx).await.unwrap().unwrap());
        }
    }

    #[tokio::test]
    async fn grants_up_to_slots_then_queues() {
        let s = Scheduler::new(2);
        let a = s.acquire(Priority::Interactive, None).await.unwrap();
        let _b = s.acquire(Priority::Interactive, None).await.unwrap();
        assert_eq!(s.busy(), 2);
        assert_eq!(s.queued(), 0);

        let log = Arc::new(StdMutex::new(Vec::new()));
        let c = waiter(&s, Priority::Interactive, None, "c", &log);
        settle().await;
        assert_eq!(s.queued(), 1);
        assert!(log.lock().unwrap().is_empty());

        drop(a);
        let _c = c.await.unwrap().unwrap();
        assert_eq!(s.busy(), 2);
        assert_eq!(s.queued(), 0);
        assert_eq!(*log.lock().unwrap(), vec!["c"]);
    }

    #[tokio::test]
    async fn zero_slots_counts_as_one() {
        let s = Scheduler::new(0);
        let _a = s.acquire(Priority::Background, None).await.unwrap();
        assert_eq!(s.busy(), 1);
    }

    #[tokio::test]
    async fn permit_drop_frees_slot() {
        let s = Scheduler::new(1);
        let a = s.acquire(Priority::Interactive, None).await.unwrap();
        assert_eq!(s.busy(), 1);
        drop(a);
        assert_eq!(s.busy(), 0);
    }

    #[tokio::test]
    async fn serves_by_priority_then_fifo() {
        let s = Scheduler::new(1);
        let hold = s.acquire(Priority::Interactive, None).await.unwrap();
        let log = Arc::new(StdMutex::new(Vec::new()));
        let mut handles = Vec::new();
        for (p, l) in [
            (Priority::Background, "bg1"),
            (Priority::Compaction, "co1"),
            (Priority::Interactive, "in1"),
            (Priority::Background, "bg2"),
            (Priority::Interactive, "in2"),
        ] {
            handles.push(waiter(&s, p, None, l, &log));
            settle().await;
        }
        assert_eq!(s.queued(), 5);
        drop(hold);
        release_in_grant_order(handles).await;
        assert_eq!(
            *log.lock().unwrap(),
            vec!["in1", "in2", "co1", "bg1", "bg2"]
        );
    }

    #[tokio::test]
    async fn round_robin_across_sessions_within_priority() {
        let s = Scheduler::new(1);
        let hold = s.acquire(Priority::Interactive, Some("x")).await.unwrap();
        let log = Arc::new(StdMutex::new(Vec::new()));
        let mut handles = Vec::new();
        for (sess, l) in [
            (Some("a"), "a1"),
            (Some("a"), "a2"),
            (Some("a"), "a3"),
            (Some("b"), "b1"),
            (Some("b"), "b2"),
            (None, "n1"),
        ] {
            handles.push(waiter(&s, Priority::Interactive, sess, l, &log));
            settle().await;
        }
        drop(hold);
        release_in_grant_order(handles).await;
        assert_eq!(
            *log.lock().unwrap(),
            vec!["a1", "b1", "n1", "a2", "b2", "a3"]
        );
    }

    #[tokio::test]
    async fn round_robin_history_survives_an_empty_queue() {
        // A takes the slot with nobody waiting; while A holds it, A queues again and then
        // B queues. B has never been served, so B goes before A's second request.
        let s = Scheduler::new(1);
        let log = Arc::new(StdMutex::new(Vec::new()));
        let a1 = waiter(&s, Priority::Interactive, Some("a"), "A1", &log);
        settle().await;
        assert_eq!(s.busy(), 1);
        let a2 = waiter(&s, Priority::Interactive, Some("a"), "A2", &log);
        settle().await;
        let b1 = waiter(&s, Priority::Interactive, Some("b"), "B1", &log);
        settle().await;
        release_in_grant_order(vec![a1, a2, b1]).await;
        assert_eq!(*log.lock().unwrap(), vec!["A1", "B1", "A2"]);
    }

    #[tokio::test]
    async fn round_robin_history_is_bounded() {
        let s = Scheduler::new(1);
        for i in 0..(MAX_SESSIONS + 40) {
            let session = format!("s{i}");
            drop(
                s.acquire(Priority::Interactive, Some(&session))
                    .await
                    .unwrap(),
            );
        }
        assert!(s.lock().last_served.len() <= MAX_SESSIONS);
    }

    #[tokio::test]
    async fn pause_rejects_new_and_wakes_queued_waiters() {
        let s = Scheduler::new(1);
        let held = s.acquire(Priority::Interactive, None).await.unwrap();
        let log = Arc::new(StdMutex::new(Vec::new()));
        let w1 = waiter(&s, Priority::Interactive, None, "w1", &log);
        let w2 = waiter(&s, Priority::Background, Some("s"), "w2", &log);
        settle().await;
        assert_eq!(s.queued(), 2);

        s.pause("game.exe is using 8000 MB of VRAM".into());
        assert_eq!(
            s.paused().as_deref(),
            Some("game.exe is using 8000 MB of VRAM")
        );
        for w in [w1, w2] {
            match w.await.unwrap() {
                Err(SchedError::Paused(r)) => assert_eq!(r, "game.exe is using 8000 MB of VRAM"),
                Ok(_) => panic!("waiter granted while paused"),
            }
        }
        assert_eq!(s.queued(), 0);
        // Permits held when the pause starts stay valid.
        assert_eq!(s.busy(), 1);

        let err = s.acquire(Priority::Interactive, None).await.err().unwrap();
        assert_eq!(
            err.to_string(),
            "local work is paused: game.exe is using 8000 MB of VRAM"
        );
        drop(held);
        assert_eq!(s.busy(), 0);

        s.resume();
        assert_eq!(s.paused(), None);
        let _p = s.acquire(Priority::Interactive, None).await.unwrap();
        assert_eq!(s.busy(), 1);
    }

    #[tokio::test]
    async fn cancelled_acquire_removes_its_waiter() {
        let s = Scheduler::new(1);
        let held = s.acquire(Priority::Interactive, None).await.unwrap();
        let log = Arc::new(StdMutex::new(Vec::new()));
        let w = waiter(&s, Priority::Interactive, None, "w", &log);
        settle().await;
        assert_eq!(s.queued(), 1);
        w.abort();
        settle().await;
        assert_eq!(s.queued(), 0);
        drop(held);
        assert_eq!(s.busy(), 0);
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelled_after_grant_releases_slot() {
        // A waiter that is granted a slot but dropped before it observes the grant
        // must not keep the slot busy.
        let s = Scheduler::new(1);
        let held = s.acquire(Priority::Interactive, None).await.unwrap();
        let fut = s.acquire(Priority::Interactive, None);
        let mut fut = Box::pin(fut);
        // Poll once so the waiter is queued.
        assert!(futures::poll!(fut.as_mut()).is_pending());
        assert_eq!(s.queued(), 1);
        drop(held);
        // The slot was handed to the queued waiter.
        assert_eq!(s.busy(), 1);
        assert_eq!(s.queued(), 0);
        drop(fut);
        assert_eq!(s.busy(), 0);
    }
}
