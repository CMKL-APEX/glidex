//! The `rotate-ca` kind (spec/34-operations.md D37, D38, O19): an operation
//! that follows a rotation of the cluster's CA (spec/14-clustering.md
//! §12.5) in the CA state (`ca_bundle`) and `issued_certs`, and never steps
//! it. Steps 1 and 2 (the new CA to every server, the bundle trusting both)
//! happen inside the request that starts it, whose write of the state also
//! writes the operation; step 3 is every node renewing its certificate from
//! the new CA, which `issued_certs` shows; step 4, the leader's, retires the
//! old CAs once every node renewed or the grace is over.
//!
//! A newer rotation (another server left, or a person started one again)
//! replaces the one followed: the state then signs with another CA, and the
//! operation follows that one, its progress going back and its message
//! saying why (O19). It can't be cancelled (D38).

use super::runner::Step;
use super::{Op, State, Work};
use crate::cluster::rotation::CaState;
use std::collections::BTreeSet;

/// How long the step waits when nothing changed: nodes renew within a few
/// of the CA tasks' 3 s rounds.
pub const LOOK_AGAIN_MS: u64 = 5_000;

/// What a step reads, after the operation's record: the CA state, the
/// cluster's nodes (tombstones left out; id and name), and which of them
/// the state's signing CA issued a node certificate to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rotation {
    pub state: Option<CaState>,
    pub nodes: Vec<(String, String)>,
    pub renewed: BTreeSet<String>,
}

impl Rotation {
    pub fn read(db: &std::sync::Arc<crate::store::Db>) -> Rotation {
        let state = crate::cluster::rotation::read_ca_state(db);
        let renewed = state
            .as_ref()
            .map(|s| crate::cluster::rotation::issued_by(db, &s.signing_fp))
            .unwrap_or_default();
        let nodes = crate::node::NodeStore::new(db.clone())
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|n| !n.status.phase.is_tombstone())
            .map(|n| (n.meta.id, n.spec.name))
            .collect();
        Rotation {
            state,
            nodes,
            renewed,
        }
    }
}

/// Why the rotation followed was replaced by a newer one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Restart {
    #[default]
    None,
    /// The newer state covers a server the one before didn't: it left, and
    /// held the CA key.
    ServerLeft,
    /// Started again otherwise (a person's start while one ran).
    Again,
}

/// The step's cursor: the signing CA followed now, how many departed
/// servers its state covers, and why it replaced the one before.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cursor {
    pub fp: String,
    pub covers: usize,
    pub restart: Restart,
}

impl Cursor {
    pub fn read(c: &[u8]) -> Cursor {
        let s = String::from_utf8_lossy(c);
        let mut it = s.split('\n');
        Cursor {
            fp: it.next().unwrap_or("").to_string(),
            covers: it.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            restart: match it.next() {
                Some("server-left") => Restart::ServerLeft,
                Some("again") => Restart::Again,
                _ => Restart::None,
            },
        }
    }

    pub fn bytes(&self) -> Vec<u8> {
        let why = match self.restart {
            Restart::None => "",
            Restart::ServerLeft => "server-left",
            Restart::Again => "again",
        };
        format!("{}\n{}\n{why}", self.fp, self.covers).into_bytes()
    }

    /// What the messages add.
    fn note(&self) -> &'static str {
        match self.restart {
            Restart::None => "",
            Restart::ServerLeft => " (started again with a newer CA: a server left)",
            Restart::Again => " (started again with a newer CA)",
        }
    }
}

/// The phase an ended `rotate-ca` operation shows.
pub fn end_phase(state: State) -> &'static str {
    match state {
        State::Done => "retired",
        _ => "failed",
    }
}

/// A CA's fingerprint, short, as messages give it.
fn short(fp: &str) -> &str {
    fp.get(..12).unwrap_or(fp)
}

/// One step of a `rotate-ca` operation, from what the store has now.
pub fn step(op: &Op, r: &Rotation, now: u64) -> Step {
    let Work::RotateCa { signing_fp, .. } = &op.spec.work else {
        return Step::Fail("not a CA rotation".into());
    };
    let Some(st) = &r.state else {
        return Step::Fail("the cluster's CA state is gone".into());
    };
    let s = &op.status;
    let mut cur = Cursor::read(&s.cursor);
    if cur.fp.is_empty() {
        cur.fp = signing_fp.clone();
        cur.covers = if st.signing_fp == *signing_fp {
            st.covers.len()
        } else {
            0
        };
    }
    // A newer rotation replaced the one followed: follow it (O19).
    if st.signing_fp != cur.fp {
        cur.restart = if st.covers.len() > cur.covers {
            Restart::ServerLeft
        } else {
            Restart::Again
        };
        cur.fp = st.signing_fp.clone();
        cur.covers = st.covers.len();
    }
    let total = r.nodes.len() as u64;
    let left: Vec<&str> = r
        .nodes
        .iter()
        .filter(|(id, _)| !r.renewed.contains(id))
        .map(|(_, name)| name.as_str())
        .collect();
    let done = total - left.len() as u64;
    if st.retiring.is_empty() {
        let m = if left.is_empty() {
            format!(
                "every node renewed from CA {}; the old CA is retired",
                short(&cur.fp)
            )
        } else {
            format!(
                "the old CA is retired; {} still {} a certificate from it and {} a rejoin token",
                left.join(", "),
                if left.len() == 1 { "holds" } else { "hold" },
                if left.len() == 1 { "needs" } else { "need" },
            )
        };
        let message = format!("{m}{}", cur.note());
        // A node left unrenewed stays out of the count at the end too.
        return if left.is_empty() {
            Step::Done(message)
        } else {
            Step::DoneOf {
                message,
                done,
                total,
            }
        };
    }
    let retire = match st.retire_at {
        Some(t) => format!(
            "the old CA is retired at {}",
            crate::metering::query::rfc3339(t)
        ),
        None => "the old CA is retired once every node renewed".into(),
    };
    let message = format!(
        "{done} of {total} nodes renewed from CA {}; {retire}{}",
        short(&cur.fp),
        cur.note()
    );
    let cursor = cur.bytes();
    if s.phase == "renewing"
        && s.done == done
        && s.total == total
        && s.message == message
        && s.cursor == cursor
    {
        return Step::Wait(now.saturating_add(LOOK_AGAIN_MS));
    }
    Step::Progress {
        phase: "renewing".into(),
        done,
        total,
        message,
        cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::Scope;

    const T0: u64 = 1_800_000_000_000;
    const FP: &str = "aaaaaaaaaaaaaaaa";
    const NEWER: &str = "bbbbbbbbbbbbbbbb";

    fn op() -> Op {
        Op::new(
            "op1".into(),
            Work::RotateCa {
                signing_fp: FP.into(),
                grace_secs: 3600,
            },
            "cluster".into(),
            "api:u1".into(),
            Scope::default(),
            T0,
        )
    }

    fn state(fp: &str, retiring: bool, covers: &[&str]) -> CaState {
        CaState {
            trust_pem: String::new(),
            signing_fp: fp.into(),
            retiring: if retiring { vec!["old".into()] } else { vec![] },
            started_at: 1_800_000_000,
            retire_at: retiring.then_some(1_800_003_600),
            covers: covers.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn rotation(st: CaState, renewed: &[&str]) -> Rotation {
        Rotation {
            state: Some(st),
            nodes: vec![
                ("n1".into(), "server1".into()),
                ("n2".into(), "agent1".into()),
                ("n3".into(), "agent2".into()),
            ],
            renewed: renewed.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// Applies a progress step to the operation, as the runner records it.
    fn apply(o: &mut Op, s: &Step) {
        if let Step::Progress {
            phase,
            done,
            total,
            message,
            cursor,
        } = s
        {
            o.status.phase = phase.clone();
            o.status.done = *done;
            o.status.total = *total;
            o.status.message = message.clone();
            o.status.cursor = cursor.clone();
        }
    }

    /// Renewing: the nodes the new CA issued to, of every node, and when the
    /// old CA retires; unchanged, a wait.
    #[test]
    fn renewing_counts_the_nodes_and_waits_when_nothing_changed() {
        let mut o = op();
        let r = rotation(state(FP, true, &[]), &["n1"]);
        let s = step(&o, &r, T0);
        let Step::Progress {
            phase,
            done,
            total,
            message,
            ..
        } = &s
        else {
            panic!("{s:?}")
        };
        assert_eq!((phase.as_str(), *done, *total), ("renewing", 1, 3));
        assert_eq!(
            message,
            "1 of 3 nodes renewed from CA aaaaaaaaaaaa; the old CA is retired at 2027-01-15T09:00:00Z"
        );
        apply(&mut o, &s);
        assert_eq!(step(&o, &r, T0), Step::Wait(T0 + LOOK_AGAIN_MS));
        let r = rotation(state(FP, true, &[]), &["n1", "n3"]);
        assert!(matches!(step(&o, &r, T0), Step::Progress { done: 2, .. }));
    }

    /// Retired with every node renewed: done. Retired at `retire_at` with a
    /// node left: done, naming it and that it needs a rejoin token.
    #[test]
    fn retired_is_done_naming_any_node_left() {
        let o = op();
        assert_eq!(
            step(
                &o,
                &rotation(state(FP, false, &[]), &["n1", "n2", "n3"]),
                T0
            ),
            Step::Done("every node renewed from CA aaaaaaaaaaaa; the old CA is retired".into())
        );
        assert_eq!(
            step(&o, &rotation(state(FP, false, &[]), &["n1", "n2"]), T0),
            Step::DoneOf {
                message: "the old CA is retired; agent2 still holds a certificate from it and needs a rejoin token"
                    .into(),
                done: 2,
                total: 3,
            }
        );
        assert_eq!(
            step(&o, &rotation(state(FP, false, &[]), &["n1"]), T0),
            Step::DoneOf {
                message: "the old CA is retired; agent1, agent2 still hold a certificate from it and need a rejoin token"
                    .into(),
                done: 1,
                total: 3,
            }
        );
        assert_eq!(end_phase(State::Done), "retired");
        assert_eq!(end_phase(State::Failed), "failed");
    }

    /// Replaced by a newer rotation: followed, its progress going back, and
    /// the message saying why: a server that left, or started again.
    #[test]
    fn a_newer_rotation_is_followed_and_says_why() {
        let mut o = op();
        let s = step(&o, &rotation(state(FP, true, &[]), &["n1", "n2"]), T0);
        apply(&mut o, &s);
        assert_eq!(o.status.done, 2);
        // A server left: the newer state covers it.
        let s = step(&o, &rotation(state(NEWER, true, &["n9"]), &[]), T0);
        let Step::Progress {
            done,
            message,
            cursor,
            ..
        } = &s
        else {
            panic!("{s:?}")
        };
        assert_eq!(*done, 0, "back");
        assert!(
            message.ends_with("(started again with a newer CA: a server left)"),
            "{message}"
        );
        assert!(message.contains("CA bbbbbbbbbbbb"), "{message}");
        assert_eq!(
            Cursor::read(cursor),
            Cursor {
                fp: NEWER.into(),
                covers: 1,
                restart: Restart::ServerLeft
            }
        );
        apply(&mut o, &s);
        // The note stays to the end.
        assert!(matches!(
            step(&o, &rotation(state(NEWER, false, &["n9"]), &["n1", "n2", "n3"]), T0),
            Step::Done(m) if m.ends_with("(started again with a newer CA: a server left)")
        ));
        // Started again by a person: covers no more servers.
        let o = op();
        assert!(matches!(
            step(&o, &rotation(state(NEWER, true, &[]), &[]), T0),
            Step::Progress { message, .. } if message.ends_with("(started again with a newer CA)")
        ));
    }

    /// The state gone, or another kind: failed.
    #[test]
    fn no_state_fails() {
        let r = Rotation::default();
        assert!(matches!(step(&op(), &r, T0), Step::Fail(m) if m.contains("gone")));
    }

    #[test]
    fn the_cursor_reads_what_it_wrote() {
        for c in [
            Cursor::default(),
            Cursor {
                fp: FP.into(),
                covers: 2,
                restart: Restart::Again,
            },
        ] {
            assert_eq!(Cursor::read(&c.bytes()), c);
        }
    }
}
