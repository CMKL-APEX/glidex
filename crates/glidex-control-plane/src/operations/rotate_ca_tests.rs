//! The `rotate-ca` kind against a model of the CA state
//! (spec/34-operations.md D37, D38, O19): starts written as the leader's
//! `rotate_ca` writes them (a person's, and the leader's own as
//! `system:ca`; a start while one runs followed by the running operation),
//! nodes renewing (and DPU chassis certificates, which aren't a renewal),
//! the leader retiring the old CAs, nodes joining and leaving, and leader
//! changes (the runner opened again over the store, on another member).

use super::rotate_ca::{Cursor, Restart, Rotation};
use super::runner::{Next, advance};
use super::{CLUSTER_TARGET, OnCancel, Op, Operations, Scope, State, Work};
use crate::cluster::rotation::{CaState, SYSTEM_CA, rotation_operation, write_ca_state};
use crate::node::{Node, NodePhase, NodeRole, NodeSpec, NodeStore};
use crate::state::VmManager;
use crate::store::{Origin, TableId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// xorshift: deterministic pseudo-random numbers.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

async fn manager() -> (tempfile::TempDir, Arc<VmManager>) {
    let dir = tempfile::tempdir().unwrap();
    let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
    assert!(m.op4_operations_supported(), "always on a standalone host");
    (dir, m)
}

fn put_node(m: &VmManager, id: &str, phase: NodePhase) {
    let mut n = Node::new(
        id,
        NodeSpec {
            name: format!("name-{id}"),
            role: NodeRole::Agent,
            unschedulable: false,
            labels: Default::default(),
            br_int_datapath: Default::default(),
            bridge_mappings: Default::default(),
            drop_spare_files_before: None,
            cordoned_devices: Default::default(),
        },
    );
    n.status.phase = phase;
    NodeStore::new(m.database()).put(&n).unwrap();
}

/// A certificate of `kind` for `node` from CA `fp`, as `/cluster/v1/renew`
/// (or the DPU chassis route) records it.
fn issue(m: &VmManager, node: &str, fp: &str, kind: &str, serial: u64) {
    m.database()
        .write(Origin::Api, |tx| -> Result<(), crate::store::StoreError> {
            tx.open_table(TableId::IssuedCerts.definition())?.insert(
                format!("s{serial}").as_str(),
                serde_json::to_vec(&serde_json::json!({
                    "node": node, "kind": kind, "issuer": fp, "not_after": 0
                }))
                .unwrap()
                .as_slice(),
            )?;
            Ok(())
        })
        .unwrap();
}

/// A rotation's start as `rotate_ca` writes it: a new signing CA `fp`, the
/// old one retiring, covering `covers`; its operation new, or the running
/// one (O19).
fn start(m: &VmManager, fp: &str, covers: &[String], actor: &str) -> (Op, bool) {
    let db = m.database();
    let old = crate::cluster::rotation::read_ca_state(&db)
        .map(|s| s.signing_fp)
        .unwrap_or_else(|| "first".into());
    let st = CaState {
        trust_pem: String::new(),
        signing_fp: fp.into(),
        retiring: vec![old],
        started_at: 1_800_000_000,
        retire_at: Some(1_800_003_600),
        covers: covers.to_vec(),
    };
    let (op, new) = rotation_operation(&db, fp, 3600, actor).unwrap();
    write_ca_state(&db, &st, new.then_some(&op)).unwrap();
    (op, new)
}

/// Step 4, as the leader's CA tick writes it: nothing retiring.
fn retire(m: &VmManager) {
    let db = m.database();
    let mut st = crate::cluster::rotation::read_ca_state(&db).unwrap();
    st.retiring.clear();
    st.retire_at = None;
    write_ca_state(&db, &st, None).unwrap();
}

fn run(ops: &Operations, id: &str) -> Option<Op> {
    for _ in 0..10 {
        match advance(ops, id, glidex_ops::now_ms()).unwrap() {
            Next::Now => {}
            Next::After(_) | Next::Over => return None,
            Next::Ended(o) => return Some(*o),
            Next::Act(a) => panic!("a rotation asks nothing: {a:?}"),
        }
    }
    panic!("no wait or end in 10 steps")
}

/// The kind's identity: the cluster's, under `rotateCa`, unit `nodes`, no
/// deadline, following (nothing to ask), its progress allowed to go back,
/// one at a time.
#[test]
fn a_rotation_is_the_clusters_operation_under_rotate_ca() {
    let w = Work::RotateCa {
        signing_fp: "f".into(),
        grace_secs: 60,
    };
    assert_eq!(w.kind(), "rotate-ca");
    assert_eq!(w.unit(), "nodes");
    assert_eq!(w.controller(), "ca");
    assert_eq!(w.start_action(), "rotateCa");
    assert_eq!(w.cancel_action(), "rotateCa");
    assert_eq!(w.read_on(&Scope::default()).0, "readCluster");
    assert_eq!(w.default_deadline(), None);
    assert!(matches!(w.on_cancel(), OnCancel::Follow));
    assert!(w.progress_may_go_back());
    let other = Work::RotateCa {
        signing_fp: "g".into(),
        grace_secs: 0,
    };
    assert!(glidex_ops::Work::same(&w, &other), "one runs at a time");
}

/// The start writes the state and the operation in one write; a second
/// start, the leader's, is followed by the running one, which says why its
/// progress went back; a DPU chassis certificate isn't a renewal; retired,
/// it ends done naming the node left.
#[tokio::test]
async fn a_start_and_a_restart_are_one_operation_to_its_end() {
    let (_d, m) = manager().await;
    for n in ["n1", "n2", "n3"] {
        put_node(&m, n, NodePhase::Active);
    }
    put_node(&m, "gone", NodePhase::Removed);
    let ops = m.operations().clone();
    let (op, new) = start(&m, "ca1", &[], "api:u1");
    assert!(new);
    assert_eq!(op.spec.target, CLUSTER_TARGET);
    assert_eq!(op.meta.created_by, "api:u1");
    assert!(ops.get(&op.meta.id).unwrap().unwrap().running());
    let id = op.meta.id.clone();

    issue(&m, "n1", "ca1", "node", 1);
    issue(&m, "n2", "ca1", "dpu-chassis", 2);
    assert_eq!(run(&ops, &id), None);
    let o = ops.get(&id).unwrap().unwrap();
    assert_eq!(
        (o.status.phase.as_str(), o.status.done, o.status.total),
        ("renewing", 1, 3),
        "tombstones and chassis certificates left out"
    );

    // A server left: the leader starts again, and the running one follows.
    let (again, new) = start(&m, "ca2", &["s9".into()], SYSTEM_CA);
    assert!(!new);
    assert_eq!(again.meta.id, id);
    assert_eq!(ops.running().unwrap().len(), 1);
    issue(&m, "n1", "ca2", "node", 3);
    assert_eq!(run(&ops, &id), None);
    let o = ops.get(&id).unwrap().unwrap();
    assert_eq!(o.status.done, 1);
    assert!(
        o.status
            .message
            .ends_with("(started again with a newer CA: a server left)"),
        "{}",
        o.status.message
    );
    assert_eq!(Cursor::read(&o.status.cursor).restart, Restart::ServerLeft);

    issue(&m, "n2", "ca2", "node", 4);
    retire(&m);
    let o = run(&ops, &id).expect("ended");
    assert_eq!(o.status.state, State::Done);
    assert_eq!(o.status.phase, "retired");
    assert!(
        o.status.message.starts_with(
            "the old CA is retired; name-n3 still holds a certificate from it and needs a rejoin token"
        ),
        "{}",
        o.status.message
    );
    // The next start is a new operation, as the leader's own.
    let (next, new) = start(&m, "ca3", &["s9".into()], SYSTEM_CA);
    assert!(new);
    assert_ne!(next.meta.id, id);
    assert_eq!(next.meta.created_by, SYSTEM_CA);
}

/// What the model expects of one operation.
#[derive(Debug, Default)]
struct Known {
    /// Ended, as the runner said (exactly once).
    ended: Option<State>,
    /// The CA it follows now: a start while it runs moves it on.
    fp: String,
}

/// Starts (a person's, the leader's; while one runs, followed by it), nodes
/// renewing, chassis certificates, nodes joining and leaving, the leader
/// retiring the old CAs, and leader changes, at random, against a model:
/// one runs at a time and a start answers it; each ends exactly once,
/// `done`, and only once nothing is retiring, naming the nodes left; its
/// progress counts the live nodes the CA it follows issued to; the step
/// never writes the state, a node or a certificate.
#[tokio::test]
async fn random_rotations_against_a_model() {
    for seed in 1..=8u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15) | 1);
        let (_d, m) = manager().await;
        let db = m.database();
        let mut ops = Operations::new(db.clone());
        ops.set_member("node-0");
        let mut member = 0u32;
        let mut nodes: BTreeMap<String, bool> = BTreeMap::new(); // id -> live
        for i in 0..3 {
            let id = format!("n{i}");
            put_node(&m, &id, NodePhase::Active);
            nodes.insert(id, true);
        }
        let mut known: BTreeMap<String, Known> = BTreeMap::new();
        let mut fps = 0u32;
        let mut serial = 0u64;
        let mut covers: Vec<String> = Vec::new();
        let mut retiring = false;
        for round in 0..400u32 {
            let ctx = format!("seed {seed} round {round}");
            match rng.below(100) {
                // A start: a person's, or the leader's after a server left.
                0..=7 => {
                    fps += 1;
                    let fp = format!("ca{fps}");
                    let actor = if rng.below(2) == 0 {
                        covers.push(format!("s{round}"));
                        SYSTEM_CA
                    } else {
                        "api:u1"
                    };
                    let running: Vec<Op> = ops.running().unwrap();
                    let (op, new) = start(&m, &fp, &covers, actor);
                    match running.first() {
                        Some(r) => {
                            assert!(!new, "{ctx}");
                            assert_eq!(op.meta.id, r.meta.id, "{ctx}");
                        }
                        None => {
                            assert!(new, "{ctx}");
                            assert_eq!(op.meta.created_by, actor, "{ctx}");
                            known.insert(op.meta.id.clone(), Known::default());
                        }
                    }
                    known.get_mut(&op.meta.id).unwrap().fp = fp;
                    retiring = true;
                }
                // A node renews from the signing CA, or a DPU chassis
                // certificate comes from it.
                8..=39 => {
                    let Some(st) = crate::cluster::rotation::read_ca_state(&db) else {
                        continue;
                    };
                    let live: Vec<&String> =
                        nodes.iter().filter(|(_, l)| **l).map(|(n, _)| n).collect();
                    if live.is_empty() {
                        continue;
                    }
                    let n = live[rng.below(live.len() as u64) as usize].clone();
                    serial += 1;
                    let kind = if rng.below(5) == 0 {
                        "dpu-chassis"
                    } else {
                        "node"
                    };
                    issue(&m, &n, &st.signing_fp, kind, serial);
                }
                // A node joins, or one leaves.
                40..=45 => {
                    if rng.below(2) == 0 {
                        let id = format!("j{round}");
                        put_node(&m, &id, NodePhase::Active);
                        nodes.insert(id, true);
                    } else {
                        let live: Vec<String> = nodes
                            .iter()
                            .filter(|(_, l)| **l)
                            .map(|(n, _)| n.clone())
                            .collect();
                        if live.len() > 1 {
                            let n = live[rng.below(live.len() as u64) as usize].clone();
                            put_node(&m, &n, NodePhase::Removed);
                            nodes.insert(n, false);
                        }
                    }
                }
                // The leader retires the old CAs (every node renewed, or
                // the grace over).
                46..=52 if retiring => {
                    retire(&m);
                    retiring = false;
                }
                // A leader change.
                53..=57 => {
                    member += 1;
                    ops = Operations::new(db.clone());
                    ops.set_member(&format!("node-{member}"));
                }
                // The runner steps the running one.
                _ => {
                    let running = ops.running().unwrap();
                    assert!(running.len() <= 1, "{ctx}: two running");
                    let Some(op) = running.into_iter().next() else {
                        continue;
                    };
                    let id = op.meta.id;
                    let before = Rotation::read(&db);
                    let n = advance(&ops, &id, glidex_ops::now_ms()).unwrap();
                    assert_eq!(Rotation::read(&db), before, "{ctx}: the step wrote");
                    let o = ops.get(&id).unwrap().unwrap();
                    let live: BTreeSet<&String> =
                        nodes.iter().filter(|(_, l)| **l).map(|(n, _)| n).collect();
                    if let Next::Ended(e) = n {
                        let k = known.get_mut(&id).unwrap();
                        assert!(k.ended.is_none(), "{ctx}: ended twice");
                        k.ended = Some(e.status.state);
                        assert_eq!(e.status.state, State::Done, "{ctx}: {e:?}");
                        assert!(!retiring, "{ctx}: done while the old CA is trusted");
                        let left: Vec<String> = live
                            .iter()
                            .filter(|n| !before.renewed.contains(**n))
                            .map(|n| format!("name-{n}"))
                            .collect();
                        // The end's count leaves out the nodes left.
                        assert_eq!(
                            (e.status.done, e.status.total),
                            ((live.len() - left.len()) as u64, live.len() as u64),
                            "{ctx}"
                        );
                        if left.is_empty() {
                            assert!(e.status.message.starts_with("every node renewed"), "{ctx}");
                        } else {
                            assert!(
                                e.status.message.contains(&left.join(", ")),
                                "{ctx}: {} names {left:?}",
                                e.status.message
                            );
                        }
                    } else if o.status.phase == "renewing" {
                        let k = &known[&id];
                        assert_eq!(Cursor::read(&o.status.cursor).fp, k.fp, "{ctx}");
                        assert_eq!(o.status.total, live.len() as u64, "{ctx}");
                        let renewed = live.iter().filter(|n| before.renewed.contains(**n)).count();
                        assert_eq!(o.status.done, renewed as u64, "{ctx}");
                    }
                }
            }
        }
        // Drain: retire, and the runner ends the one running.
        if retiring {
            retire(&m);
        }
        for o in ops.running().unwrap() {
            let e = run(&ops, &o.meta.id).expect("ends once retired");
            let k = known.get_mut(&o.meta.id).unwrap();
            assert!(k.ended.is_none(), "seed {seed}: ended twice");
            k.ended = Some(e.status.state);
        }
        assert!(ops.running().unwrap().is_empty(), "seed {seed}");
        assert!(!known.is_empty(), "seed {seed}: no rotation started");
        for (id, k) in &known {
            assert_eq!(k.ended, Some(State::Done), "seed {seed}: {id}");
        }
    }
}
