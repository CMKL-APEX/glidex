//! A fork's post-fork hook, as the control plane follows it
//! (spec/33-agent-sandboxes.md D27, D28): the guest agent's report, and
//! the 60 s it is given.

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

/// What a node knows of its VMs' agents, in memory: when each last asked,
/// and the forks whose agents reported the hook done. Lost with the
/// process: an agent asks again within 20 s, and a fork whose report is
/// lost times out with its NICs up.
#[derive(Default)]
pub struct Agents {
    seen: Mutex<HashMap<String, Instant>>,
    reported: Mutex<HashSet<String>>,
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
