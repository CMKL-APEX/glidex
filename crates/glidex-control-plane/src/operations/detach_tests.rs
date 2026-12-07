//! The `detach` kind against a model of a departure plan
//! (spec/34-operations.md D36): the runner's steps over plans the test
//! writes as the leader and the node would (frozen, committed when the
//! node acknowledges its bundle, aborted by a person or at the deadline,
//! gone), cancels through the operation and through the old abort route,
//! and leader changes (the runner opened again over the store).

use super::runner::{Act, Next, abort_departure, acted, advance};
use super::{Op, Operations, Scope, State, Work};
use crate::cluster::departure::{DetachOptions, Plan, abort_plan, put_plan_for_tests, read_plan};
use crate::node::{Node, NodePhase, NodeRole, NodeSpec, NodeStore};
use crate::state::VmManager;
use std::collections::BTreeMap;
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

/// Node `id`, named `name`, in `phase`.
fn put_node(m: &VmManager, id: &str, name: &str, role: NodeRole, phase: NodePhase) {
    let mut n = Node::new(
        id,
        NodeSpec {
            name: name.into(),
            role,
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

fn phase_of(m: &VmManager, id: &str) -> NodePhase {
    NodeStore::new(m.database())
        .get(id)
        .unwrap()
        .unwrap()
        .status
        .phase
}

fn plan(id: &str, node: &str, state: &str) -> Plan {
    Plan {
        plan: id.into(),
        node: node.into(),
        options: DetachOptions::default(),
        started_at: 1_800_000_000,
        deadline: 1_800_000_600,
        state: state.into(),
        receipt: None,
        network_names: Default::default(),
    }
}

fn set_state(m: &VmManager, id: &str, state: &str) {
    let mut p = read_plan(&m.database(), id).unwrap();
    p.state = state.into();
    put_plan_for_tests(&m.database(), &p);
}

/// A running `detach` operation of plan `p` on node `node`, as the start
/// writes it.
fn begin(ops: &Operations, node: &str, p: &str) -> Op {
    let (op, new) = ops
        .begin(&super::new_op(
            Work::Detach {
                node: node.into(),
                plan: p.into(),
                vms: 2,
                disks: 1,
                images: 1,
            },
            super::node_target(node),
            "api:u1".into(),
            Scope::default(),
            None,
            glidex_ops::now_ms(),
        ))
        .unwrap();
    assert!(new);
    op
}

/// Steps operation `id` as the runner does, doing what it asks, until it
/// waits or ends; its end, if this ended it.
fn run(m: &VmManager, ops: &Operations, id: &str) -> Option<Op> {
    for _ in 0..10 {
        match advance(ops, id, glidex_ops::now_ms()).unwrap() {
            Next::Now => {}
            Next::After(_) | Next::Over => return None,
            Next::Ended(o) => return Some(*o),
            Next::Act(Act::AbortDeparture { plan, .. }) => {
                abort_departure(&m.database(), &plan).unwrap();
                acted(ops, id).unwrap();
            }
            Next::Act(a) => panic!("a detach asks only for its abort: {a:?}"),
        }
    }
    panic!("operation {id} didn't settle")
}

/// The kind's properties, and its read and start checks.
#[test]
fn a_detach_is_a_nodes_operation_under_detach_node() {
    let w = Work::Detach {
        node: "n1".into(),
        plan: "p1".into(),
        vms: 0,
        disks: 0,
        images: 0,
    };
    assert_eq!(w.kind(), "detach");
    assert_eq!(w.unit(), "");
    assert_eq!(w.controller(), "departure");
    assert_eq!(w.start_action(), "detachNode");
    assert_eq!(w.cancel_action(), "detachNode");
    assert_eq!(w.on_cancel(), super::OnCancel::Follow);
    assert_eq!(w.default_deadline(), None);
    assert!(!w.progress_may_go_back());
    let (action, e, _) = w.read_on(&Scope::default());
    assert_eq!(action, "readNode");
    assert_eq!(e, crate::authz::Ent::host_of("n1"));
    // `detachNode` is the cluster's, as its route checks it.
    assert_eq!(
        w.target_entity(&Scope::default()).0,
        crate::authz::Ent::Cluster
    );
    // One runs per node, whatever its plan (D6).
    let other = Work::Detach {
        node: "n1".into(),
        plan: "p2".into(),
        vms: 1,
        disks: 0,
        images: 0,
    };
    assert!(glidex_ops::Work::same(&w, &other));
    let elsewhere = Work::Detach {
        node: "n2".into(),
        plan: "p1".into(),
        vms: 0,
        disks: 0,
        images: 0,
    };
    assert!(!glidex_ops::Work::same(&w, &elsewhere));
    // A row survives the store as it was written (the counts are optional
    // in a row).
    let back: Work =
        serde_json::from_value(serde_json::json!({"kind": "detach", "node": "n1", "plan": "p1"}))
            .unwrap();
    assert_eq!(back, w);
}

/// Each end: committed done (with what left), aborted at the deadline
/// failed, a cancel through the operation aborting the plan and ending it
/// cancelled with the node `Active` again, and a plan gone failed.
#[tokio::test]
async fn each_plan_state_ends_it_as_d36_says() {
    let (_d, m) = manager().await;
    let ops = m.operations().clone();
    put_node(&m, "n1", "agent1", NodeRole::Agent, NodePhase::Departing);

    // Frozen: waits for the node, by name.
    put_plan_for_tests(&m.database(), &plan("p1", "n1", "frozen"));
    let op = begin(&ops, "n1", "p1");
    assert_eq!(run(&m, &ops, &op.meta.id), None);
    let o = ops.get(&op.meta.id).unwrap().unwrap();
    assert_eq!(
        (o.status.phase.as_str(), o.status.message.as_str()),
        ("frozen", "waiting for agent1 to take its bundle")
    );
    // The node acknowledged its bundle: committed, done.
    set_state(&m, "p1", "committed");
    let o = run(&m, &ops, &op.meta.id).expect("ended");
    assert_eq!(o.status.state, State::Done);
    assert_eq!(o.status.phase, "committed");
    assert_eq!(
        o.status.message,
        "agent1 left the cluster with 2 VMs, 1 disk and 1 image; it becomes a standalone host on its own"
    );

    // The deadline's abort: failed, saying how long it had.
    put_node(&m, "n2", "server2", NodeRole::Server, NodePhase::Departing);
    put_plan_for_tests(&m.database(), &plan("p2", "n2", "frozen"));
    let op = begin(&ops, "n2", "p2");
    run(&m, &ops, &op.meta.id);
    abort_plan(&m.database(), "p2").unwrap();
    let o = run(&m, &ops, &op.meta.id).expect("ended");
    assert_eq!(o.status.state, State::Failed);
    assert_eq!(o.status.phase, "aborted");
    assert_eq!(
        o.status.message,
        "server2 didn't take its bundle within 600 s; it stays in the cluster"
    );
    assert_eq!(phase_of(&m, "n2"), NodePhase::Active);

    // A cancel through the operation aborts the plan: cancelled, the node
    // back to Active.
    put_node(&m, "n2", "server2", NodeRole::Server, NodePhase::Departing);
    put_plan_for_tests(&m.database(), &plan("p3", "n2", "frozen"));
    let op = begin(&ops, "n2", "p3");
    run(&m, &ops, &op.meta.id);
    ops.cancel(&op.meta.id, "api:u2", glidex_ops::now_ms())
        .unwrap();
    let o = run(&m, &ops, &op.meta.id).expect("ended");
    assert_eq!(o.status.state, State::Cancelled);
    assert_eq!(o.status.message, "aborted; server2 stays in the cluster");
    assert_eq!(read_plan(&m.database(), "p3").unwrap().state, "aborted");
    assert_eq!(phase_of(&m, "n2"), NodePhase::Active);

    // A server's commit says a CA rotation follows.
    put_node(&m, "n2", "server2", NodeRole::Server, NodePhase::Departing);
    put_plan_for_tests(&m.database(), &plan("p4", "n2", "frozen"));
    let op = begin(&ops, "n2", "p4");
    set_state(&m, "p4", "committed");
    let o = run(&m, &ops, &op.meta.id).expect("ended");
    assert!(
        o.status
            .message
            .ends_with("a CA rotation follows, since it held the CA key"),
        "{o:?}"
    );

    // A plan gone: failed.
    let op = begin(&ops, "n3", "nope");
    let o = run(&m, &ops, &op.meta.id).expect("ended");
    assert_eq!(o.status.state, State::Failed);
    assert_eq!(o.status.message, "the departure plan nope of n3 is gone");
}

/// The commit is the point of no return: a cancel asked after it is
/// refused by the plan, and the operation finishes done. An abort asked
/// again of a plan that ended changes nothing, not even a later plan's
/// freeze of the same node.
#[tokio::test]
async fn a_cancel_after_the_commit_finishes_done() {
    let (_d, m) = manager().await;
    let ops = m.operations().clone();
    put_node(&m, "n1", "agent1", NodeRole::Agent, NodePhase::Departing);
    put_plan_for_tests(&m.database(), &plan("p1", "n1", "frozen"));
    let op = begin(&ops, "n1", "p1");
    run(&m, &ops, &op.meta.id);
    set_state(&m, "p1", "committed");
    ops.cancel(&op.meta.id, "api:u2", glidex_ops::now_ms())
        .unwrap();
    // The runner asks the abort, which the plan refuses.
    assert!(matches!(
        advance(&ops, &op.meta.id, glidex_ops::now_ms()).unwrap(),
        Next::Act(Act::AbortDeparture { ref plan, ref by, .. }) if plan == "p1" && by == "api:u2"
    ));
    assert!(abort_plan(&m.database(), "p1").is_err());
    let o = run(&m, &ops, &op.meta.id).expect("ended");
    assert_eq!(o.status.state, State::Done);
    assert_eq!(read_plan(&m.database(), "p1").unwrap().state, "committed");

    // An aborted plan, its node frozen again by a later plan: an abort of
    // the old one again (a new leader repeating a cancel) leaves both.
    put_node(&m, "n2", "agent2", NodeRole::Agent, NodePhase::Departing);
    put_plan_for_tests(&m.database(), &plan("old", "n2", "aborted"));
    put_plan_for_tests(&m.database(), &plan("new", "n2", "frozen"));
    abort_departure(&m.database(), "old").unwrap();
    assert_eq!(phase_of(&m, "n2"), NodePhase::Departing);
    assert_eq!(read_plan(&m.database(), "new").unwrap().state, "frozen");
    assert_eq!(read_plan(&m.database(), "old").unwrap().state, "aborted");
}

/// An imported node detached before it confirmed, the detach aborted, then
/// evacuated (spec/14-clustering.md §5.9 step 6): no mark is left for its
/// next report to undo the evacuation's drain with.
#[tokio::test]
async fn an_aborted_detach_and_an_evacuation_leave_no_import_mark() {
    let (_d, m) = manager().await;
    let store = NodeStore::new(m.database());
    // Departing with the import's mark, as a freeze before this fix left it.
    put_node(&m, "n1", "agent1", NodeRole::Agent, NodePhase::Departing);
    let mut n = store.get("n1").unwrap().unwrap();
    n.status.awaiting_confirmation = true;
    n.spec.unschedulable = true;
    store.put(&n).unwrap();
    put_plan_for_tests(&m.database(), &plan("p1", "n1", "frozen"));
    abort_plan(&m.database(), "p1").unwrap();
    let n = store.get("n1").unwrap().unwrap();
    assert_eq!(n.status.phase, NodePhase::Active);
    assert!(
        !n.status.awaiting_confirmation,
        "an Active node has no mark"
    );

    // A stale mark on an Active node (a server of another version): the
    // evacuation's drain clears it.
    let mut n = n;
    n.status.awaiting_confirmation = true;
    store.put(&n).unwrap();
    m.begin_evacuation("n1", vec![], 1, "api:u1").unwrap();
    let n = store.get("n1").unwrap().unwrap();
    assert_eq!(n.status.phase, NodePhase::Draining);
    assert!(!n.status.awaiting_confirmation);

    // And a mark that survived anyway can't confirm a node that has
    // reported: its next report leaves the drain.
    let mut cur = serde_json::to_value(&n).unwrap();
    cur["status"]["awaiting_confirmation"] = true.into();
    cur["status"]["features"]["feature_level"] = crate::node::FEATURE_LEVEL.into();
    let report = serde_json::to_vec(&cur).unwrap();
    assert_eq!(crate::cluster::sync::confirm_import(&cur, &report), None);
    cur["status"]["features"]["feature_level"] = 0.into();
    assert!(
        crate::cluster::sync::confirm_import(&cur, &report).is_some(),
        "the same record, never reported, is the import's to confirm"
    );
}

/// What the model knows of one operation.
#[derive(Debug, Default)]
struct Known {
    node: String,
    plan: String,
    /// A cancel was asked (through the operation or the old route).
    cancel: bool,
    /// Ended, as the runner said (exactly once).
    ended: Option<State>,
}

/// Starts, acknowledgements (commits), aborts by a person through the old
/// route, cancels through the operation, expiries at the deadline, plans
/// gone, and leader changes, at random, against a model of the plan: each
/// operation ends exactly once, and as its plan ended (done at committed,
/// whatever was asked; cancelled at aborted after a cancel; failed at
/// aborted without one, or gone); one runs per node; the step never writes
/// a plan; a cancel never aborts a committed plan.
#[tokio::test]
async fn random_detaches_against_a_model() {
    for seed in 1..=8u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15) | 1);
        let (_d, m) = manager().await;
        let db = m.database();
        let mut ops = Operations::new(db.clone());
        let nodes = ["n0", "n1", "n2", "n3"];
        for (i, n) in nodes.iter().enumerate() {
            let role = if i % 2 == 0 {
                NodeRole::Server
            } else {
                NodeRole::Agent
            };
            put_node(&m, n, &format!("node-{i}"), role, NodePhase::Active);
        }
        let mut known: BTreeMap<String, Known> = BTreeMap::new();
        let mut next = 0u32;
        let plans_now = |db: &crate::store::Db| crate::cluster::departure::plans(db);
        for round in 0..400u32 {
            let ctx = format!("seed {seed} round {round}");
            let node = nodes[rng.below(nodes.len() as u64) as usize];
            // The running operation on the node, if any.
            let running = ops
                .running_on(&super::node_target(node))
                .unwrap()
                .map(|o| o.meta.id);
            let frozen = plans_now(&db)
                .into_iter()
                .find(|p| p.node == node && p.state == "frozen");
            match rng.below(100) {
                // A start: the plan and its operation (one write in the
                // start; here, the plan, then the operation).
                0..=14 if frozen.is_none() && running.is_none() => {
                    let p = format!("p{next}");
                    next += 1;
                    put_plan_for_tests(&db, &plan(&p, node, "frozen"));
                    let mut n = NodeStore::new(db.clone()).get(node).unwrap().unwrap();
                    n.status.phase = NodePhase::Departing;
                    NodeStore::new(db.clone()).put(&n).unwrap();
                    let op = begin(&ops, node, &p);
                    known.insert(
                        op.meta.id.clone(),
                        Known {
                            node: node.into(),
                            plan: p,
                            ..Default::default()
                        },
                    );
                }
                // The node takes its bundle: the commit.
                15..=24 => {
                    if let Some(p) = &frozen {
                        set_state(&m, &p.plan, "committed");
                    }
                }
                // A person's abort through the old route: the running
                // operation's cancel first, then the plan's abort.
                25..=31 => {
                    if let Some(p) = &frozen {
                        if let Some(id) = &running {
                            ops.cancel(id, "api:u2", glidex_ops::now_ms()).unwrap();
                            known.get_mut(id).unwrap().cancel = true;
                        }
                        abort_plan(&db, &p.plan).unwrap();
                    }
                }
                // A cancel through the operation: its runner aborts.
                32..=39 => {
                    if let Some(id) = &running {
                        let o = ops.cancel(id, "api:u3", glidex_ops::now_ms()).unwrap();
                        if o.is_some_and(|o| o.running()) {
                            known.get_mut(id).unwrap().cancel = true;
                        }
                    }
                }
                // The deadline: the leader aborts a frozen plan.
                40..=45 => {
                    if let Some(p) = &frozen {
                        abort_plan(&db, &p.plan).unwrap();
                    }
                }
                // A leader change: the runner opened again over the store.
                46..=50 => ops = Operations::new(db.clone()),
                // The runner steps the node's operation.
                _ => {
                    let Some(id) = running else { continue };
                    let before = plans_now(&db);
                    let n = advance(&ops, &id, glidex_ops::now_ms()).unwrap();
                    assert_eq!(plans_now(&db), before, "{ctx}: the step wrote a plan");
                    match n {
                        Next::Act(Act::AbortDeparture { plan, .. }) => {
                            let k = &known[&id];
                            assert_eq!(plan, k.plan, "{ctx}");
                            assert!(k.cancel, "{ctx}: an abort nobody asked for");
                            let was = read_plan(&db, &plan).map(|p| p.state);
                            abort_departure(&db, &plan).unwrap();
                            if was.as_deref() == Some("committed") {
                                assert_eq!(
                                    read_plan(&db, &plan).unwrap().state,
                                    "committed",
                                    "{ctx}: a cancel aborted a committed plan"
                                );
                            }
                            acted(&ops, &id).unwrap();
                        }
                        Next::Act(a) => panic!("{ctx}: {a:?}"),
                        Next::Ended(o) => {
                            let k = known.get_mut(&id).unwrap();
                            assert!(k.ended.is_none(), "{ctx}: ended twice");
                            k.ended = Some(o.status.state);
                            let state = read_plan(&db, &k.plan).map(|p| p.state);
                            let want = match state.as_deref() {
                                Some("committed") => State::Done,
                                Some("aborted") if k.cancel => State::Cancelled,
                                Some("aborted") => State::Failed,
                                other => panic!("{ctx}: ended with the plan {other:?}"),
                            };
                            assert_eq!(o.status.state, want, "{ctx}: {o:?}");
                        }
                        _ => {}
                    }
                }
            }
            // One running per node.
            let mut per_node = BTreeMap::new();
            for o in ops.running().unwrap() {
                assert!(
                    per_node.insert(o.spec.target.clone(), ()).is_none(),
                    "{ctx}: two running on {}",
                    o.spec.target
                );
            }
            // A node whose plan committed starts no other (it has left):
            // in the model, it rejoins as Active for the next start.
            for p in plans_now(&db).into_iter().filter(|p| p.state != "frozen") {
                let mut n = NodeStore::new(db.clone()).get(&p.node).unwrap().unwrap();
                let open = ops
                    .running_on(&super::node_target(&p.node))
                    .unwrap()
                    .is_some();
                if !open && n.status.phase == NodePhase::Departing {
                    n.status.phase = NodePhase::Active;
                    NodeStore::new(db.clone()).put(&n).unwrap();
                }
            }
        }
        // Drain: every frozen plan ends (a commit or an expiry), and the
        // runner sees each operation end once.
        for p in plans_now(&db).into_iter().filter(|p| p.state == "frozen") {
            if rng.below(2) == 0 {
                set_state(&m, &p.plan, "committed");
            } else {
                abort_plan(&db, &p.plan).unwrap();
            }
        }
        for o in ops.running().unwrap() {
            let k = known.get_mut(&o.meta.id).unwrap();
            let end = run(&m, &ops, &o.meta.id).expect("ended");
            assert!(k.ended.is_none(), "seed {seed}: ended twice");
            k.ended = Some(end.status.state);
        }
        assert!(ops.running().unwrap().is_empty(), "seed {seed}");
        for (id, k) in &known {
            let state = read_plan(&db, &k.plan).unwrap().state;
            let want = match state.as_str() {
                "committed" => State::Done,
                "aborted" if k.cancel => State::Cancelled,
                _ => State::Failed,
            };
            assert_eq!(k.ended, Some(want), "seed {seed}: {id} on {}", k.node);
            assert_eq!(ops.get(id).unwrap().unwrap().status.state, want);
        }
        assert!(known.len() > 5, "seed {seed}: only {} starts", known.len());
    }
}
