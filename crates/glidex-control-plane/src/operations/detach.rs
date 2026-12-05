//! The `detach` kind (spec/34-operations.md D36): an operation that follows
//! a node's departure plan (spec/14-clustering.md §5.8.2), a row of the
//! `Meta` table, by the plan's id, and never steps it. The leader freezes
//! the node and writes the plan with the operation in one write; the node
//! takes its bundle and acknowledges it, which commits the plan; the leader
//! aborts a frozen plan past its deadline, and `abort_plan` aborts one a
//! person asked to stop.
//!
//! The plan says `frozen`, `committed` or `aborted`, and an abort by the
//! deadline looks the same in it as one asked by a person: the operation
//! tells them apart by its own cancel (§0 #10). The commit is the point of
//! no return: after it the operation ends `done`, cancel or not.

use super::runner::Step;
use super::{Op, State, Work};
use crate::cluster::departure::Plan;

/// How long the step waits when nothing changed: a write of the plan wakes
/// the runner sooner.
pub const LOOK_AGAIN_MS: u64 = 30_000;

/// What the step's messages name, read with the plan: the node's name (its
/// id when it isn't known) and whether it is a server (a CA rotation
/// follows its departure, D37).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Names {
    pub node: Option<String>,
    pub server: bool,
}

/// The phase an ended `detach` operation shows: the plan's last.
pub fn end_phase(state: State) -> &'static str {
    match state {
        State::Done => "committed",
        _ => "aborted",
    }
}

/// `n` `what`s, in words: "1 VM", "2 disks".
fn count(n: u32, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// One step of a `detach` operation, from its plan as the store has it,
/// read after the operation (`None`: gone), and `names`.
pub fn step(op: &Op, plan: Option<&Plan>, names: &Names, now: u64) -> Step {
    let Work::Detach {
        node,
        plan: id,
        vms,
        disks,
        images,
    } = &op.spec.work
    else {
        return Step::Fail("not a detach".into());
    };
    let name = names.node.as_deref().unwrap_or(node);
    let Some(p) = plan else {
        return Step::Fail(format!("the departure plan {id} of {name} is gone"));
    };
    match p.state.as_str() {
        "frozen" => {
            let message = format!("waiting for {name} to take its bundle");
            let s = &op.status;
            if s.phase == "frozen" && s.message == message {
                return Step::Wait(now.saturating_add(LOOK_AGAIN_MS));
            }
            Step::Progress {
                phase: "frozen".into(),
                done: 0,
                total: 0,
                message,
                cursor: s.cursor.clone(),
            }
        }
        // The point of no return: done, whatever was asked since.
        "committed" => {
            let mut m = format!(
                "{name} left the cluster with {}, {} and {}; it becomes a standalone host on its own",
                count(*vms, "VM"),
                count(*disks, "disk"),
                count(*images, "image"),
            );
            if names.server {
                m.push_str("; a CA rotation follows, since it held the CA key");
            }
            Step::Done(m)
        }
        // An abort someone asked for, through the operation or the old
        // route (D21's alias rule), ends it cancelled; the deadline's,
        // failed.
        "aborted" if op.spec.cancel.is_some() => {
            Step::Cancelled(format!("aborted; {name} stays in the cluster"))
        }
        "aborted" => Step::Fail(format!(
            "{name} didn't take its bundle within {} s; it stays in the cluster",
            p.deadline.saturating_sub(p.started_at)
        )),
        other => Step::Fail(format!("the departure plan says {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::departure::DetachOptions;
    use crate::operations::Scope;

    const T0: u64 = 1_800_000_000_000;

    fn op() -> Op {
        Op::new(
            "op1".into(),
            Work::Detach {
                node: "n1".into(),
                plan: "p1".into(),
                vms: 1,
                disks: 2,
                images: 0,
            },
            "node:n1".into(),
            "api:u1".into(),
            Scope::default(),
            T0,
        )
    }

    fn plan(state: &str) -> Plan {
        Plan {
            plan: "p1".into(),
            node: "n1".into(),
            options: DetachOptions::default(),
            started_at: 1_800_000_000,
            deadline: 1_800_000_300,
            state: state.into(),
            receipt: None,
            network_names: Default::default(),
        }
    }

    fn names() -> Names {
        Names {
            node: Some("agent1".into()),
            server: false,
        }
    }

    /// Frozen waits for the node, by name; recorded already, a wait.
    #[test]
    fn a_frozen_plan_waits_for_the_node() {
        let mut o = op();
        assert_eq!(
            step(&o, Some(&plan("frozen")), &names(), T0),
            Step::Progress {
                phase: "frozen".into(),
                done: 0,
                total: 0,
                message: "waiting for agent1 to take its bundle".into(),
                cursor: vec![],
            }
        );
        o.status.phase = "frozen".into();
        o.status.message = "waiting for agent1 to take its bundle".into();
        assert_eq!(
            step(&o, Some(&plan("frozen")), &names(), T0),
            Step::Wait(T0 + LOOK_AGAIN_MS)
        );
        // Its id when its name isn't known.
        let o = op();
        assert!(matches!(
            step(&o, Some(&plan("frozen")), &Names::default(), T0),
            Step::Progress { message, .. } if message == "waiting for n1 to take its bundle"
        ));
    }

    /// Committed is done, saying what left, and for a server that a CA
    /// rotation follows; a cancel asked before doesn't change it.
    #[test]
    fn a_committed_plan_is_done_even_after_a_cancel() {
        let mut o = op();
        let done = Step::Done(
            "agent1 left the cluster with 1 VM, 2 disks and 0 images; it becomes a standalone host on its own"
                .into(),
        );
        assert_eq!(step(&o, Some(&plan("committed")), &names(), T0), done);
        o.spec.cancel = Some(glidex_ops::Cancel {
            by: "api:u2".into(),
            at_ms: T0 + 1,
        });
        assert_eq!(step(&o, Some(&plan("committed")), &names(), T0), done);
        let server = Names {
            server: true,
            ..names()
        };
        assert!(matches!(
            step(&o, Some(&plan("committed")), &server, T0),
            Step::Done(m) if m.ends_with("; a CA rotation follows, since it held the CA key")
        ));
    }

    /// Aborted after a cancel is cancelled; at the deadline, failed with how
    /// long the node had; a plan gone, or one in a state no build writes,
    /// failed.
    #[test]
    fn an_abort_is_cancelled_or_failed_and_a_plan_gone_fails() {
        let mut o = op();
        assert_eq!(
            step(&o, Some(&plan("aborted")), &names(), T0),
            Step::Fail(
                "agent1 didn't take its bundle within 300 s; it stays in the cluster".into()
            )
        );
        o.spec.cancel = Some(glidex_ops::Cancel {
            by: "api:u2".into(),
            at_ms: T0 + 1,
        });
        assert_eq!(
            step(&o, Some(&plan("aborted")), &names(), T0),
            Step::Cancelled("aborted; agent1 stays in the cluster".into())
        );
        assert_eq!(
            step(&o, None, &names(), T0),
            Step::Fail("the departure plan p1 of agent1 is gone".into())
        );
        assert!(matches!(
            step(&op(), Some(&plan("odd")), &names(), T0),
            Step::Fail(m) if m.contains("odd")
        ));
        assert_eq!(end_phase(State::Done), "committed");
        assert_eq!(end_phase(State::Cancelled), "aborted");
        assert_eq!(end_phase(State::Failed), "aborted");
    }
}
