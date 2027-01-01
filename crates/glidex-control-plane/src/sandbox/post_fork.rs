//! What a node knows of its VMs' guest agents (spec/33-agent-sandboxes.md
//! D26): a fork's post-fork hook as the control plane follows it (D27,
//! D28: the agent's report, and the 60 s it is given), and the freeze
//! around a checkpoint (D29: the orders its open `wait` is answered with,
//! and its report).

use crate::models::PostFork;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a fork's agent has to report once its guest runs (D27).
pub const TIMEOUT_SECS: u64 = 60;

/// How recently a VM's agent must have asked to count as running: its
/// `wait` is answered every 20 s at most (D26), and it reconnects within
/// 30 s of a broken one.
pub const AGENT_LIVE: Duration = Duration::from_secs(60);

/// How long a checkpoint waits for its VM's agent to freeze the guest's
/// filesystems before it goes on crash-consistent (D29).
pub const FREEZE_WAIT: Duration = Duration::from_secs(5);

/// The longest a `wait` is held here: metad asks for less than the
/// agent's own 30 s read timeout.
pub const MAX_HOLD: Duration = Duration::from_secs(25);

/// What a VM's agent is asked to do next, with the checkpoint it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Order {
    Freeze(String),
    Thaw(String),
}

impl Order {
    pub fn action(&self) -> &'static str {
        match self {
            Order::Freeze(_) => "freeze",
            Order::Thaw(_) => "thaw",
        }
    }

    pub fn checkpoint(&self) -> &str {
        match self {
            Order::Freeze(c) | Order::Thaw(c) => c,
        }
    }
}

/// How a checkpoint's freeze went (D29).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freeze {
    /// The agent reported its filesystems frozen.
    Frozen,
    /// It took the order but didn't report in time: it may freeze yet,
    /// so it is sent a thaw all the same.
    Asked,
    /// It never took the order, which is withdrawn.
    NotAsked,
}

/// What a node knows of its VMs' agents, in memory: when each last asked,
/// the forks whose agents reported the hook done, each VM's next order and
/// the freeze it last reported. Lost with the process: an agent asks again
/// within 20 s, a fork whose report is lost times out with its NICs held,
/// and an agent thaws by itself 30 s after freezing.
#[derive(Default)]
pub struct Agents {
    seen: Mutex<HashMap<String, Instant>>,
    reported: Mutex<HashSet<String>>,
    orders: Mutex<HashMap<String, Order>>,
    frozen: Mutex<HashMap<String, String>>,
    /// Woken on each new order and freeze report.
    changed: tokio::sync::Notify,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Agents {
    /// VM `vm`'s agent asked just now.
    pub fn seen(&self, vm: &str) {
        let now = Instant::now();
        let mut s = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        s.retain(|_, t| now.duration_since(*t) < AGENT_LIVE);
        s.insert(vm.to_string(), now);
    }

    /// Whether VM `vm`'s agent asked within `AGENT_LIVE`.
    pub fn live(&self, vm: &str) -> bool {
        let s = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        s.get(vm).is_some_and(|t| t.elapsed() < AGENT_LIVE)
    }

    /// Fork `vm`'s agent reported the hook done.
    pub fn report(&self, vm: &str) {
        self.reported
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(vm.to_string());
    }

    /// Whether fork `vm`'s agent reported, forgetting it.
    pub fn take_report(&self, vm: &str) -> bool {
        self.reported
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(vm)
    }

    /// VM `vm`'s agent is to do `o` next, in place of any order it hasn't
    /// taken.
    pub fn order(&self, vm: &str, o: Order) {
        lock(&self.orders).insert(vm.to_string(), o);
        self.changed.notify_waiters();
    }

    /// VM `vm`'s next order, waiting up to `hold` for one.
    pub async fn next_order(&self, vm: &str, hold: Duration) -> Option<Order> {
        let until = tokio::time::Instant::now() + hold.min(MAX_HOLD);
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(o) = lock(&self.orders).remove(vm) {
                return Some(o);
            }
            if tokio::time::timeout_at(until, changed).await.is_err() {
                return None;
            }
        }
    }

    /// VM `vm`'s agent froze its filesystems for `checkpoint`.
    pub fn frozen(&self, vm: &str, checkpoint: &str) {
        lock(&self.frozen).insert(vm.to_string(), checkpoint.to_string());
        self.changed.notify_waiters();
    }

    /// Ask VM `vm`'s agent to freeze its filesystems for `checkpoint`, and
    /// wait up to `within` for it to report them frozen.
    pub async fn freeze(&self, vm: &str, checkpoint: &str, within: Duration) -> Freeze {
        lock(&self.frozen).remove(vm);
        self.order(vm, Order::Freeze(checkpoint.to_string()));
        let until = tokio::time::Instant::now() + within;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if lock(&self.frozen).get(vm).is_some_and(|c| c == checkpoint) {
                lock(&self.frozen).remove(vm);
                return Freeze::Frozen;
            }
            if tokio::time::timeout_at(until, changed).await.is_err() {
                let mut orders = lock(&self.orders);
                return match orders.get(vm) {
                    Some(Order::Freeze(c)) if c == checkpoint => {
                        orders.remove(vm);
                        Freeze::NotAsked
                    }
                    _ => Freeze::Asked,
                };
            }
        }
    }
}

/// A fork's next post-fork state, and when to look again: from `cur`
/// (`None` when its guest has just run for the first time), whether its
/// checkpoint's VM had the agent, whether the agent has reported, and
/// the time now (unix s).
pub fn next(
    cur: Option<(PostFork, Option<u64>)>,
    agent: bool,
    reported: bool,
    now: u64,
) -> (PostFork, Option<u64>, Option<Duration>) {
    match cur {
        // A report wins: its NICs are already up.
        None if reported => (PostFork::Done, None, None),
        None if !agent => (PostFork::NoAgent, None, None),
        None => (
            PostFork::Pending,
            Some(now),
            Some(Duration::from_secs(TIMEOUT_SECS)),
        ),
        Some((PostFork::Pending, since)) => {
            let since = since.unwrap_or(now);
            if reported {
                (PostFork::Done, None, None)
            } else if now >= since + TIMEOUT_SECS {
                (PostFork::TimedOut, None, None)
            } else {
                (
                    PostFork::Pending,
                    Some(since),
                    Some(Duration::from_secs(since + TIMEOUT_SECS - now)),
                )
            }
        }
        Some((s, since)) => (s, since, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PostFork::*;

    /// A freeze is answered to the agent's open `wait`, and its report
    /// ends the checkpoint's wait; an order nobody takes is withdrawn.
    #[tokio::test]
    async fn a_freeze_is_an_order_and_a_report() {
        let a = std::sync::Arc::new(Agents::default());
        let hold = Duration::from_secs(20);
        let within = Duration::from_millis(200);
        assert_eq!(
            a.next_order("v", Duration::from_millis(50)).await,
            None,
            "nothing to do"
        );

        let agent = {
            let a = a.clone();
            tokio::spawn(async move {
                let o = a.next_order("v", hold).await;
                if let Some(Order::Freeze(c)) = &o {
                    a.frozen("v", c);
                }
                o
            })
        };
        tokio::task::yield_now().await;
        assert_eq!(a.freeze("v", "c1", within).await, Freeze::Frozen);
        assert_eq!(agent.await.unwrap(), Some(Order::Freeze("c1".into())));

        // Taken, never reported: thawed all the same.
        let agent = {
            let a = a.clone();
            tokio::spawn(async move { a.next_order("v", hold).await })
        };
        tokio::task::yield_now().await;
        assert_eq!(a.freeze("v", "c2", within).await, Freeze::Asked);
        assert_eq!(agent.await.unwrap(), Some(Order::Freeze("c2".into())));
        a.order("v", Order::Thaw("c2".into()));
        assert_eq!(
            a.next_order("v", hold).await,
            Some(Order::Thaw("c2".into())),
            "an order waits for the next wait"
        );

        // No agent asking: withdrawn, so no thaw is owed.
        assert_eq!(a.freeze("v", "c3", within).await, Freeze::NotAsked);
        assert_eq!(a.next_order("v", Duration::ZERO).await, None);
        // An old report doesn't count for a new checkpoint.
        a.frozen("v", "c3");
        assert_eq!(a.freeze("v", "c4", within).await, Freeze::NotAsked);
    }

    #[test]
    fn a_fork_waits_60_s_for_its_agent() {
        assert_eq!(next(None, false, false, 100), (NoAgent, None, None));
        assert_eq!(
            next(None, false, true, 100),
            (Done, None, None),
            "an agent the checkpoint didn't see reported"
        );
        assert_eq!(
            next(None, true, true, 100),
            (Done, None, None),
            "reported before the guest was seen running"
        );
        assert_eq!(
            next(None, true, false, 100),
            (Pending, Some(100), Some(Duration::from_secs(60)))
        );
        assert_eq!(
            next(Some((Pending, Some(100))), true, false, 130),
            (Pending, Some(100), Some(Duration::from_secs(30)))
        );
        assert_eq!(
            next(Some((Pending, Some(100))), true, true, 130),
            (Done, None, None)
        );
        assert_eq!(
            next(Some((Pending, Some(100))), true, false, 160),
            (TimedOut, None, None)
        );
        for s in [NoAgent, Done, TimedOut] {
            assert_eq!(
                next(Some((s, None)), true, true, 500),
                (s, None, None),
                "{s:?} stays"
            );
        }
    }

    #[test]
    fn an_agent_is_live_while_it_asks() {
        let a = Agents::default();
        assert!(!a.live("v"));
        a.seen("v");
        assert!(a.live("v") && !a.live("w"));
        assert!(!a.take_report("v"));
        a.report("v");
        assert!(a.take_report("v") && !a.take_report("v"));
    }
}
