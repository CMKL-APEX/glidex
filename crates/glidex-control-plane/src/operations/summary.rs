//! How operations go, for those who watch the cluster (spec/34-operations.md
//! D13): by kind, how many run, how many ended in the last hour and how,
//! and the oldest running one's age; and the running ones that need a look.
//! `GET /system/operations` answers it whole; `cluster status` (and so
//! gxctl's `SLOW OPERATIONS` line and the UI's card) carries the ones that
//! need a look.

use super::{Op, State};
use serde::Serialize;
use std::collections::BTreeMap;

/// Failed tries from which a running operation needs a look (D13).
pub const RETRYING_AT: u32 = 3;
/// The window of "ended in the last hour".
pub const ENDED_WITHIN_MS: u64 = 3_600_000;
/// `cluster status` names at most this many of the operations that need a
/// look; it counts them all.
pub const SHOWN: usize = 5;

/// What `GET /system/operations` answers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    /// False until every server has the operations table (D15): there are
    /// no operations yet, and the rest is empty.
    pub enabled: bool,
    /// By kind's name: the kinds with an operation running or ended in the
    /// last hour.
    pub kinds: BTreeMap<String, KindSummary>,
    /// Running operations that need a look, oldest first.
    pub slow: Vec<Slow>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct KindSummary {
    pub running: u32,
    /// Those that ended in the last hour, by how.
    pub ended_last_hour: Ended,
    /// The oldest running one's age, in seconds; absent when none runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_running_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Ended {
    pub done: u32,
    pub failed: u32,
    pub cancelled: u32,
}

/// Why a running operation needs a look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Reason {
    /// It failed [`RETRYING_AT`] tries or more, and is tried again.
    #[serde(rename = "retrying")]
    Retrying,
    /// Less than a tenth of the time it was given is left (or none: its
    /// runner hasn't ended it yet).
    #[serde(rename = "near deadline")]
    NearDeadline,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Retrying => "retrying",
            Reason::NearDeadline => "near deadline",
        }
    }
}

/// A running operation that needs a look.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Slow {
    pub id: String,
    pub kind: String,
    pub target: String,
    pub attempts: u32,
    pub last_error: String,
    /// One that is both near its deadline and retrying is near its
    /// deadline: that is what ends it.
    pub reason: Reason,
    /// Since it started, in seconds.
    pub age_secs: u64,
}

/// Whether `op`, running, has less than a tenth of its time left at `now`.
/// One with no deadline never has.
fn near_deadline(op: &Op, now_ms: u64) -> bool {
    let Some(deadline) = op.spec.deadline_ms else {
        return false;
    };
    let left = deadline.saturating_sub(now_ms);
    let given = deadline.saturating_sub(op.meta.created_ms);
    left == 0 || left.saturating_mul(10) < given
}

/// The summary of `ops` at `now_ms`.
pub fn summarize(ops: &[Op], now_ms: u64) -> Summary {
    let mut s = Summary {
        enabled: true,
        ..Default::default()
    };
    let mut slow: Vec<(u64, Slow)> = Vec::new();
    for op in ops {
        let age = now_ms.saturating_sub(op.meta.created_ms) / 1000;
        let kind = op.spec.work.kind();
        match op.status.state {
            State::Running => {
                let k = s.kinds.entry(kind.to_string()).or_default();
                k.running += 1;
                k.oldest_running_secs = Some(k.oldest_running_secs.map_or(age, |a| a.max(age)));
                let reason = if near_deadline(op, now_ms) {
                    Some(Reason::NearDeadline)
                } else if op.status.attempts >= RETRYING_AT {
                    Some(Reason::Retrying)
                } else {
                    None
                };
                if let Some(reason) = reason {
                    slow.push((
                        op.meta.created_ms,
                        Slow {
                            id: op.meta.id.clone(),
                            kind: kind.to_string(),
                            target: op.spec.target.clone(),
                            attempts: op.status.attempts,
                            last_error: op.status.last_error.clone(),
                            reason,
                            age_secs: age,
                        },
                    ));
                }
            }
            ended => {
                // An end stamped after `now` (a clock that moved back) is recent.
                if now_ms.saturating_sub(op.status.finished_ms) > ENDED_WITHIN_MS {
                    continue;
                }
                let e = &mut s.kinds.entry(kind.to_string()).or_default().ended_last_hour;
                match ended {
                    State::Done => e.done += 1,
                    State::Failed => e.failed += 1,
                    State::Cancelled => e.cancelled += 1,
                    State::Running => unreachable!(),
                }
            }
        }
    }
    slow.sort_by(|(a_ms, a), (b_ms, b)| a_ms.cmp(b_ms).then_with(|| a.id.cmp(&b.id)));
    s.slow = slow.into_iter().map(|(_, o)| o).collect();
    s
}

/// The summary below the feature level (D15): none yet.
pub fn disabled() -> Summary {
    Summary::default()
}

#[cfg(all(test, feature = "test-kinds"))]
mod tests {
    use super::*;
    use crate::operations::{Scope, Work};

    const NOW: u64 = 1_800_000_000_000;
    const MIN: u64 = 60_000;

    fn op(id: &str, work: Work, started: u64) -> Op {
        Op::new(
            id.into(),
            work,
            "cluster".into(),
            "api:u1".into(),
            Scope::default(),
            started,
        )
    }

    fn sleep() -> Work {
        Work::Sleep {
            ms: 10,
            steps: 1,
            fail: 0,
        }
    }

    fn ended(mut o: Op, state: State, at: u64) -> Op {
        assert!(o.finish(state, "", at));
        o
    }

    #[test]
    fn counts_by_kind_with_the_last_hours_ends_and_the_oldest_age() {
        let ops = vec![
            op("r1", sleep(), NOW - 10 * MIN),
            op("r2", sleep(), NOW - 2 * MIN),
            // Another kind (never stored; any kind is counted on its own).
            op("n1", Work::None, NOW - 1000),
            ended(
                op("d1", sleep(), NOW - 90 * MIN),
                State::Done,
                NOW - 5 * MIN,
            ),
            ended(
                op("d2", sleep(), NOW - 90 * MIN),
                State::Done,
                NOW - 60 * MIN,
            ),
            ended(op("f1", sleep(), NOW - 90 * MIN), State::Failed, NOW - MIN),
            ended(op("c1", sleep(), NOW - 90 * MIN), State::Cancelled, NOW),
            // Ended 61 minutes ago: not in the last hour.
            ended(
                op("old", sleep(), NOW - 90 * MIN),
                State::Done,
                NOW - 61 * MIN,
            ),
            // A kind with only old ends isn't listed.
            ended(
                op("n0", Work::None, NOW - 90 * MIN),
                State::Failed,
                NOW - 61 * MIN,
            ),
        ];
        let s = summarize(&ops, NOW);
        assert!(s.enabled);
        assert_eq!(s.kinds.len(), 2, "{s:?}");
        assert_eq!(
            s.kinds["sleep"],
            KindSummary {
                running: 2,
                ended_last_hour: Ended {
                    done: 2,
                    failed: 1,
                    cancelled: 1
                },
                oldest_running_secs: Some(600),
            }
        );
        assert_eq!(
            s.kinds["none"],
            KindSummary {
                running: 1,
                ended_last_hour: Ended::default(),
                oldest_running_secs: Some(1),
            }
        );
        assert!(s.slow.is_empty(), "{s:?}");
        // Only ends: no oldest age.
        let s = summarize(&ops[3..4], NOW);
        assert_eq!(s.kinds["sleep"].running, 0);
        assert_eq!(s.kinds["sleep"].oldest_running_secs, None);
        let j = serde_json::to_value(&s).unwrap();
        assert!(
            j["kinds"]["sleep"].get("oldest_running_secs").is_none(),
            "{j}"
        );
    }

    #[test]
    fn retrying_from_three_tries_and_near_a_deadline_from_its_last_tenth() {
        let at = |id: &str, attempts: u32, deadline: Option<u64>| {
            let mut o = op(id, sleep(), NOW - 100 * MIN);
            for _ in 0..attempts {
                o.retry("step 1 failed", NOW - MIN);
            }
            o.spec.deadline_ms = deadline;
            o
        };
        // Given 100 minutes from its start, with `left` to go.
        let given_100 = |id: &str, left: u64| {
            let mut o = at(id, 0, Some(NOW + left));
            o.meta.created_ms = NOW + left - 100 * MIN;
            o
        };
        let ops = vec![
            at("two", 2, None),
            at("three", 3, None),
            // Given 200 minutes, 100 gone: not near.
            at("half", 0, Some(NOW + 100 * MIN)),
            // Exactly a tenth left: not less.
            given_100("tenth", 10 * MIN),
            // A millisecond less: near.
            given_100("near", 10 * MIN - 1),
            // Past it (its runner hasn't ended it yet).
            at("past", 0, Some(NOW - MIN)),
            // Both: near its deadline is what ends it.
            at("both", 4, Some(NOW + MIN)),
        ];
        let s = summarize(&ops, NOW);
        let got: Vec<(&str, Reason)> = s.slow.iter().map(|o| (o.id.as_str(), o.reason)).collect();
        // Oldest first; of the same start, by id.
        assert_eq!(
            got,
            [
                ("both", Reason::NearDeadline),
                ("past", Reason::NearDeadline),
                ("three", Reason::Retrying),
                ("near", Reason::NearDeadline),
            ]
        );
        let three = s.slow.iter().find(|o| o.id == "three").unwrap();
        assert_eq!(
            (three.attempts, three.last_error.as_str(), three.age_secs),
            (3, "step 1 failed", 6000)
        );
        assert_eq!(
            (three.kind.as_str(), three.target.as_str()),
            ("sleep", "cluster")
        );
        // Oldest first.
        let mut young = at("young", 3, None);
        young.meta.created_ms = NOW - MIN;
        let s = summarize(&[young, at("aged", 3, None)], NOW);
        let ids: Vec<&str> = s.slow.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["aged", "young"]);
        // An ended one never needs a look.
        let s = summarize(&[ended(at("over", 5, Some(NOW)), State::Failed, NOW)], NOW);
        assert!(s.slow.is_empty());
        let j = serde_json::to_value(summarize(&ops, NOW)).unwrap();
        assert_eq!(j["slow"][0]["reason"], "near deadline", "{j}");
        assert_eq!(j["slow"][2]["reason"], "retrying", "{j}");
    }

    #[test]
    fn below_the_feature_level_there_is_nothing() {
        let s = disabled();
        assert!(!s.enabled);
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({ "enabled": false, "kinds": {}, "slow": [] })
        );
    }
}
