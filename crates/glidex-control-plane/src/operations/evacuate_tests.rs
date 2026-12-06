//! The `evacuate` kind against a model of a node's VMs and their migrations
//! (spec/34-operations.md D33–D35, O16–O18), on a manager of its own: the
//! start's one write, the runner's steps doing what they ask (the children
//! started as the leader's start writes them, refused by the check, or lost
//! to a crash before or after the start), the children's ends (done,
//! failed, cancelled alone, done past their switch after a cancel), VMs
//! stopped, deleted or started meanwhile, the evacuation's cancel, and
//! leader changes (the runner opened again over the store).

use super::evacuate::{Cursor, Entry, Outcome, Started, record_cancels, record_start};
use super::runner::{Act, Next, advance};
use super::{Op, Operations, State, Work};
use crate::cluster::membership::MemberError;
use crate::models::{Migration, MigrationPhase, PowerState, VmPhase};
use crate::node::{Node, NodePhase, NodeRole, NodeSpec, NodeStore};
use crate::state::VmManager;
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

    fn pick<T: Clone>(&mut self, v: &[T]) -> T {
        v[self.below(v.len() as u64) as usize].clone()
    }
}

fn put_node(m: &VmManager, id: &str, phase: NodePhase) {
    let mut n = Node::new(
        id,
        NodeSpec {
            name: format!("{id}-name"),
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

fn node(m: &VmManager, id: &str) -> Node {
    NodeStore::new(m.database()).get(id).unwrap().unwrap()
}

/// A running VM named `name` placed on `node`.
async fn running_vm(m: &VmManager, name: &str, node: &str) -> String {
    let config = serde_json::from_value(serde_json::json!({
        "vcpu_count": 1, "mem_size_mib": 256, "kernel_image_path": "/k",
        "rootfs_path": "/r", "kernel_args": ""
    }))
    .unwrap();
    let vm = m.create_vm(name.into(), config).await.unwrap();
    edit(m, &vm.id, |v| {
        v.spec.power = PowerState::Running;
        v.status.phase = VmPhase::Running;
        v.status.placement = Some(placement(node));
    })
    .await;
    vm.id
}

fn placement(node: &str) -> crate::models::Placement {
    serde_json::from_value(serde_json::json!({ "node": node, "at": 1 })).unwrap()
}

async fn edit(m: &VmManager, id: &str, f: impl FnOnce(&mut crate::models::Vm)) {
    let mut vms = m.vms.write().await;
    let mut v = vms[id].clone();
    f(&mut v);
    v.resource_version += 1;
    m.put_locked(&mut vms, v, vec![]).unwrap();
}

fn record(target: &str) -> Migration {
    let now = crate::tenancy::now();
    Migration {
        target: target.into(),
        phase: MigrationPhase::Copying,
        started_at: now,
        updated_at: now,
        downtime_ms: 300,
        placement: Some(placement(target)),
        ..Default::default()
    }
}

/// A standalone manager (operations on) with node `node-a`, active, and
/// `n` running VMs placed on it.
async fn manager(n: usize) -> (tempfile::TempDir, Arc<VmManager>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
    assert!(m.op4_operations_supported(), "always on a standalone host");
    put_node(&m, "node-a", NodePhase::Active);
    let mut ids = Vec::new();
    for i in 0..n {
        ids.push(running_vm(&m, &format!("vm{i}"), "node-a").await);
    }
    (dir, m, ids)
}

fn plan(m: &VmManager) -> Vec<Entry> {
    m.evacuation_plan("node-a")
        .iter()
        .map(Entry::waiting)
        .collect()
}

fn cursor(ops: &Operations, id: &str) -> Cursor {
    Cursor::read(&ops.get(id).unwrap().unwrap().status.cursor)
}

/// The start drains the node and writes the operation with its plan in one
/// write; a repeat answers it (D6); a node departing is refused, an
/// unknown one not found; stopped VMs aren't in the plan (O18).
#[tokio::test]
async fn a_start_drains_the_node_and_records_its_plan() {
    let (_d, m, ids) = manager(2).await;
    let stopped = running_vm(&m, "stopped", "node-a").await;
    edit(&m, &stopped, |v| v.spec.power = PowerState::Stopped).await;
    let _elsewhere = running_vm(&m, "elsewhere", "node-b").await;
    let mut p = plan(&m);
    assert_eq!(
        p.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["vm0", "vm1"]
    );
    // One the starter may not migrate is left from the start.
    p[1] = Entry::left(
        &m.get_vm(&ids[1]).await.unwrap(),
        "the person who started the evacuation may not migrate it (migrateVm)".into(),
    );
    let s = m.begin_evacuation("node-a", p, 0, "api:u1").unwrap();
    assert!(s.new);
    assert_eq!(s.node.status.phase, NodePhase::Draining);
    assert!(s.node.spec.unschedulable);
    let n = node(&m, "node-a");
    assert_eq!(n.status.phase, NodePhase::Draining);
    assert!(n.spec.unschedulable);
    let op = &s.operation;
    assert_eq!(op.spec.target, "node:node-a");
    assert_eq!(op.spec.work.kind(), "evacuate");
    assert_eq!(op.spec.work.unit(), "vms");
    assert_eq!(op.spec.work.start_action(), "drainNode");
    assert_eq!(op.spec.work.controller(), "evacuate");
    assert_eq!(op.spec.deadline_ms, None, "its children have theirs");
    assert_eq!((op.status.done, op.status.total), (1, 2));
    let c = Cursor::read(&op.status.cursor);
    assert_eq!(c.parallel, 1, "at least one at a time");
    assert_eq!(c.vms[0].outcome, Outcome::Waiting);
    assert_eq!(c.vms[1].outcome, Outcome::Left);
    // The API's children.
    let ch = crate::service::operation::children_pb(op);
    assert_eq!(
        ch.iter()
            .map(|c| (c.name.as_str(), c.outcome.as_str()))
            .collect::<Vec<_>>(),
        [("vm0", "waiting"), ("vm1", "left")]
    );
    // A repeat answers it, the node as it is.
    let again = m.begin_evacuation("node-a", plan(&m), 2, "api:u2").unwrap();
    assert!(!again.new);
    assert_eq!(again.operation.meta.id, op.meta.id);
    assert_eq!(
        m.operations().running().unwrap().len(),
        1,
        "one per node (D6)"
    );
    // A node departing, or unknown.
    put_node(&m, "node-c", NodePhase::Departing);
    assert!(matches!(
        m.begin_evacuation("node-c", vec![], 1, "api:u1"),
        Err(MemberError::Conflict(_))
    ));
    assert!(matches!(
        m.begin_evacuation("nope", vec![], 1, "api:u1"),
        Err(MemberError::NotFound(_))
    ));
    // A draining node stays draining.
    put_node(&m, "node-d", NodePhase::Draining);
    let s = m.begin_evacuation("node-d", vec![], 1, "api:u1").unwrap();
    assert!(s.new);
    assert_eq!(node(&m, "node-d").status.phase, NodePhase::Draining);
    // Draining only until its import is confirmed (spec/14-clustering.md
    // §5.9): an evacuation keeps it drained, its report no longer undrains it.
    put_node(&m, "node-e", NodePhase::Draining);
    let mut n = node(&m, "node-e");
    n.status.awaiting_confirmation = true;
    NodeStore::new(m.database()).put(&n).unwrap();
    m.begin_evacuation("node-e", vec![], 1, "api:u1").unwrap();
    let n = node(&m, "node-e");
    assert_eq!(n.status.phase, NodePhase::Draining);
    assert!(!n.status.awaiting_confirmation);
}

/// A child started by the runner, as the leader's start writes it (the
/// migration record and its operation in one write).
async fn start_child(m: &VmManager, vm: &str, by: &str) -> (Op, bool) {
    m.__start_migration_for_tests(vm, None, record("node-b"), by)
        .await
        .unwrap()
        .operation
        .unwrap()
}

/// Ends child `child` of VM `vm` as `state`, as the migration's end writes
/// it: the record cleared, and at done the VM placed on the target.
async fn end_child(m: &VmManager, ops: &Operations, vm: &str, child: &str, state: State) {
    edit(m, vm, |v| {
        v.status.migration = None;
        v.status.operation = None;
        if state == State::Done {
            v.status.placement = Some(placement("node-b"));
        }
    })
    .await;
    ops.update(child, |o| {
        o.finish(state, format!("{state:?}"), glidex_ops::now_ms());
    })
    .unwrap();
}

/// Steps `id` until it asks something, waits or ends.
fn step_until(ops: &Operations, id: &str) -> Next {
    for _ in 0..20 {
        match advance(ops, id, glidex_ops::now_ms()).unwrap() {
            Next::Now => continue,
            n => return n,
        }
    }
    panic!("it kept stepping");
}

/// Through the runner's steps: each VM's child started and followed in
/// turn, one refused by the check, then `failed` listing it (O16); the
/// children's start audited by their parent's step.
#[tokio::test]
async fn the_runner_starts_each_child_in_turn_and_lists_what_is_left() {
    let (_d, m, ids) = manager(3).await;
    let ops = m.operations().clone();
    let s = m.begin_evacuation("node-a", plan(&m), 1, "api:u1").unwrap();
    let id = s.operation.meta.id.clone();
    // vm0: started, done.
    let Next::Act(Act::StartMigration {
        vm,
        by,
        at_ms,
        parent,
    }) = step_until(&ops, &id)
    else {
        panic!("a start");
    };
    assert_eq!(
        (vm.as_str(), by.as_str(), parent.as_str()),
        (ids[0].as_str(), "api:u1", id.as_str())
    );
    let (child, new) = start_child(&m, &vm, &by).await;
    assert!(new);
    assert_eq!(
        child.meta.created_by, "api:u1",
        "as the person who started it"
    );
    assert!(
        record_start(
            &ops,
            &id,
            &vm,
            at_ms,
            &Started::Child(child.meta.id.clone())
        )
        .unwrap()
    );
    // Recorded once only.
    assert!(!record_start(&ops, &id, &vm, at_ms, &Started::Left("x".into())).unwrap());
    assert!(matches!(step_until(&ops, &id), Next::After(_)));
    let o = ops.get(&id).unwrap().unwrap();
    assert_eq!(o.status.phase, "migrating");
    assert_eq!(
        o.status.message,
        "migrating vm0 off node-a-name; 0 of 3 dealt with"
    );
    end_child(&m, &ops, &vm, &child.meta.id, State::Done).await;
    // vm1: refused by the check.
    let Next::Act(Act::StartMigration { vm, at_ms, .. }) = step_until(&ops, &id) else {
        panic!("the next start");
    };
    assert_eq!(vm, ids[1]);
    record_start(
        &ops,
        &id,
        &vm,
        at_ms,
        &Started::Left("it can't migrate: it passes through PCI devices".into()),
    )
    .unwrap();
    // vm2: started, its migration fails.
    let Next::Act(Act::StartMigration { vm, by, at_ms, .. }) = step_until(&ops, &id) else {
        panic!("the last start");
    };
    let (child, _) = start_child(&m, &vm, &by).await;
    record_start(
        &ops,
        &id,
        &vm,
        at_ms,
        &Started::Child(child.meta.id.clone()),
    )
    .unwrap();
    step_until(&ops, &id);
    end_child(&m, &ops, &vm, &child.meta.id, State::Failed).await;
    let Next::Ended(o) = step_until(&ops, &id) else {
        panic!("its end");
    };
    assert_eq!(o.status.state, State::Failed);
    assert_eq!(o.status.phase, "left");
    assert_eq!(
        o.status.message,
        "2 VMs still running on node-a-name: vm1 (it can't migrate: it passes through PCI devices); vm2 (its migration failed: Failed); 1 VM moved"
    );
    assert_eq!((o.status.done, o.status.total), (3, 3));
    assert!(matches!(
        advance(&ops, &id, glidex_ops::now_ms()).unwrap(),
        Next::Over
    ));
    // The node stays draining (D33).
    assert_eq!(node(&m, "node-a").status.phase, NodePhase::Draining);
}

/// A cancel mid-copy: the child's cancel is asked through its own
/// operation, as the asker (D34), once; the child past its switch finishes,
/// and the evacuation ends `cancelled` with the counts.
#[tokio::test]
async fn a_cancel_asks_the_running_childs_and_ends_once_it_has() {
    let (_d, m, _ids) = manager(2).await;
    let ops = m.operations().clone();
    let s = m.begin_evacuation("node-a", plan(&m), 1, "api:u1").unwrap();
    let id = s.operation.meta.id.clone();
    let Next::Act(Act::StartMigration { vm, by, at_ms, .. }) = step_until(&ops, &id) else {
        panic!("a start");
    };
    let (child, _) = start_child(&m, &vm, &by).await;
    record_start(
        &ops,
        &id,
        &vm,
        at_ms,
        &Started::Child(child.meta.id.clone()),
    )
    .unwrap();
    ops.cancel(&id, "api:u2", glidex_ops::now_ms()).unwrap();
    let Next::Act(Act::CancelChildren { children, by, .. }) = step_until(&ops, &id) else {
        panic!("its children's cancel");
    };
    assert_eq!(
        (children.clone(), by.as_str()),
        (vec![child.meta.id.clone()], "api:u2")
    );
    for c in &children {
        ops.cancel(c, &by, glidex_ops::now_ms()).unwrap();
    }
    assert!(record_cancels(&ops, &id, &children).unwrap().is_some());
    assert!(
        record_cancels(&ops, &id, &children).unwrap().is_none(),
        "once"
    );
    let c = ops.get(&child.meta.id).unwrap().unwrap();
    assert_eq!(c.spec.cancel.map(|c| c.by).as_deref(), Some("api:u2"));
    assert!(matches!(step_until(&ops, &id), Next::After(_)));
    assert_eq!(ops.get(&id).unwrap().unwrap().status.phase, "cancelling");
    // Past its switch, it finishes moving.
    end_child(&m, &ops, &vm, &child.meta.id, State::Done).await;
    let Next::Ended(o) = step_until(&ops, &id) else {
        panic!("its end");
    };
    assert_eq!(o.status.state, State::Cancelled);
    assert_eq!(o.status.phase, "cancelled");
    assert_eq!(
        o.status.message,
        "cancelled; 1 VM moved off node-a-name, 0 VMs left there, 1 VM not reached"
    );
}

/// A VM already migrating when reached: the start answers its running
/// operation (D6), which is followed as the child.
#[tokio::test]
async fn a_vm_already_migrating_is_followed_as_its_child() {
    let (_d, m, ids) = manager(1).await;
    let ops = m.operations().clone();
    let (theirs, _) = start_child(&m, &ids[0], "api:someone").await;
    let s = m.begin_evacuation("node-a", plan(&m), 1, "api:u1").unwrap();
    let id = s.operation.meta.id.clone();
    let Next::Act(Act::StartMigration { vm, by, at_ms, .. }) = step_until(&ops, &id) else {
        panic!("a start");
    };
    let (child, new) = start_child(&m, &vm, &by).await;
    assert!(!new, "the running one, answered");
    assert_eq!(child.meta.id, theirs.meta.id);
    record_start(
        &ops,
        &id,
        &vm,
        at_ms,
        &Started::Child(child.meta.id.clone()),
    )
    .unwrap();
    assert_eq!(
        cursor(&ops, &id).vms[0].child.as_deref(),
        Some(theirs.meta.id.as_str())
    );
    end_child(&m, &ops, &vm, &theirs.meta.id, State::Done).await;
    let Next::Ended(o) = step_until(&ops, &id) else {
        panic!("its end");
    };
    assert_eq!(o.status.state, State::Done);
}

/// What the model knows of one evacuation.
#[derive(Default)]
struct Known {
    /// New children started, by VM: never more than one (D35).
    started: BTreeMap<String, Vec<String>>,
    refused: BTreeSet<String>,
    stopped: BTreeSet<String>,
    deleted: BTreeSet<String>,
    not_allowed: BTreeSet<String>,
    /// VMs started on the node meanwhile, still running there.
    extra: BTreeSet<String>,
    cancelled: bool,
}

/// Starts, refusals, crashes before and after a start (its record lost),
/// the children's ends (done, failed, cancelled alone, done past the switch
/// after a cancel), VMs stopped, deleted or started meanwhile, the
/// evacuation's cancel and leader changes, at random, against a model: no
/// VM is started twice, no child is lost, at most `parallel` run at once,
/// `done` counts what is dealt with, it ends once, and as O16 says.
#[tokio::test]
async fn random_evacuations_against_a_model() {
    for seed in 1..=8u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15) | 1);
        let (_d, m, ids) = manager(6).await;
        let db = m.database();
        let mut ops = Operations::new(db.clone());
        let mut member = 0u32;
        ops.set_member("node-0");
        let mut known = Known::default();
        let mut p = plan(&m);
        // One the starter may not migrate.
        if rng.below(2) == 0 {
            let i = rng.below(p.len() as u64) as usize;
            let vm = m.get_vm(&p[i].vm).await.unwrap();
            known.not_allowed.insert(vm.id.clone());
            p[i] = Entry::left(&vm, "not allowed".into());
        }
        let parallel = 1 + rng.below(3) as u32;
        let s = m.begin_evacuation("node-a", p, parallel, "api:u1").unwrap();
        let id = s.operation.meta.id.clone();
        let mut ended: Option<Op> = None;
        let mut next_vm = 0;
        for round in 0..600u32 {
            let ctx = format!("seed {seed} round {round}");
            if ended.is_some() {
                break;
            }
            let c = cursor(&ops, &id);
            // Invariants of the record.
            let o = ops.get(&id).unwrap().unwrap();
            // A start's record lands between steps; the next step counts it.
            assert!(
                o.status.done as usize <= c.vms.iter().filter(|e| e.outcome.settled()).count(),
                "{ctx}: done counts what is dealt with"
            );
            assert!(
                c.vms.iter().filter(|e| e.outcome.active()).count() <= parallel as usize,
                "{ctx}: at most {parallel} at once"
            );
            let running_children: Vec<(String, String)> = c
                .vms
                .iter()
                .filter(|e| e.outcome == Outcome::Migrating)
                .filter_map(|e| e.child.clone().map(|ch| (e.vm.clone(), ch)))
                .filter(|(_, ch)| ops.get(ch).unwrap().is_some_and(|o| o.running()))
                .collect();
            // Lost children too: started, not recorded.
            let lost: Vec<(String, String)> = known
                .started
                .iter()
                .flat_map(|(vm, cs)| cs.iter().map(move |c| (vm.clone(), c.clone())))
                .filter(|(_, ch)| ops.get(ch).unwrap().is_some_and(|o| o.running()))
                .collect();
            match rng.below(100) {
                // A child ends: done, failed; cancelled only if asked.
                0..=24 if !lost.is_empty() || !running_children.is_empty() => {
                    let all: Vec<_> = running_children
                        .iter()
                        .chain(lost.iter())
                        .cloned()
                        .collect();
                    let (vm, ch) = rng.pick(&all);
                    let asked = ops.get(&ch).unwrap().unwrap().spec.cancel.is_some();
                    let state = match (asked, rng.below(3)) {
                        (true, 0) => State::Done,
                        (true, _) => State::Cancelled,
                        (false, 0) => State::Failed,
                        (false, _) => State::Done,
                    };
                    end_child(&m, &ops, &vm, &ch, state).await;
                }
                // A person cancels one child alone (D35).
                25..=28 if !running_children.is_empty() => {
                    let (vm, ch) = rng.pick(&running_children);
                    ops.cancel(&ch, "api:u9", glidex_ops::now_ms()).unwrap();
                    end_child(&m, &ops, &vm, &ch, State::Cancelled).await;
                }
                // A waiting VM stops, or is deleted.
                29..=33 => {
                    let waiting: Vec<String> = c
                        .vms
                        .iter()
                        .filter(|e| e.outcome == Outcome::Waiting)
                        .map(|e| e.vm.clone())
                        .collect();
                    if waiting.is_empty() {
                        continue;
                    }
                    let vm = rng.pick(&waiting);
                    if rng.below(2) == 0 {
                        edit(&m, &vm, |v| v.spec.power = PowerState::Stopped).await;
                        known.stopped.insert(vm);
                    } else {
                        edit(&m, &vm, |v| v.deletion_requested_at = Some(1)).await;
                        known.deleted.insert(vm);
                    }
                }
                // A VM starts on the node meanwhile (pinned there).
                34..=35 if known.extra.len() < 2 => {
                    let vm = running_vm(&m, &format!("extra{next_vm}"), "node-a").await;
                    next_vm += 1;
                    known.extra.insert(vm);
                }
                // The evacuation's cancel, once.
                36..=38 if !known.cancelled => {
                    ops.cancel(&id, "api:u2", glidex_ops::now_ms()).unwrap();
                    known.cancelled = true;
                }
                // A leader change.
                39..=43 => {
                    member += 1;
                    ops = Operations::new(db.clone());
                    ops.set_member(&format!("node-{member}"));
                }
                // The runner steps, doing what it asks (or crashing).
                _ => {
                    let n = advance(&ops, &id, glidex_ops::now_ms()).unwrap();
                    match n {
                        Next::Act(Act::StartMigration {
                            parent,
                            vm,
                            by,
                            at_ms,
                        }) => {
                            assert_eq!(parent, id);
                            assert_eq!(by, "api:u1", "{ctx}: as its starter");
                            let r = rng.below(10);
                            if r == 0 {
                                // Crashed before starting it.
                                continue;
                            }
                            let started = if r == 1 && !known.refused.contains(&vm) {
                                known.refused.insert(vm.clone());
                                Started::Left("it can't migrate".into())
                            } else {
                                let (child, new) = start_child(&m, &vm, &by).await;
                                if new {
                                    let s = known.started.entry(vm.clone()).or_default();
                                    s.push(child.meta.id.clone());
                                    assert_eq!(s.len(), 1, "{ctx}: {vm} started twice");
                                }
                                if r == 2 {
                                    // Crashed after starting it: lost.
                                    continue;
                                }
                                Started::Child(child.meta.id)
                            };
                            record_start(&ops, &id, &vm, at_ms, &started).unwrap();
                        }
                        Next::Act(Act::CancelChildren {
                            parent,
                            children,
                            by,
                        }) => {
                            assert_eq!(parent, id);
                            assert_eq!(by, "api:u2");
                            for ch in &children {
                                ops.cancel(ch, &by, glidex_ops::now_ms()).unwrap();
                            }
                            if rng.below(5) != 0 {
                                record_cancels(&ops, &id, &children).unwrap();
                            }
                        }
                        Next::Act(other) => panic!("{ctx}: {other:?}"),
                        Next::Ended(o) => ended = Some(*o),
                        Next::Over => panic!("{ctx}: over without an end"),
                        Next::Now | Next::After(_) => {}
                    }
                }
            }
        }
        // Drain: the runner steps, and every child ends, until it does.
        for _ in 0..400 {
            if ended.is_some() {
                break;
            }
            match advance(&ops, &id, glidex_ops::now_ms()).unwrap() {
                Next::Act(Act::StartMigration { vm, by, at_ms, .. }) => {
                    let (child, new) = start_child(&m, &vm, &by).await;
                    if new {
                        let s = known.started.entry(vm.clone()).or_default();
                        s.push(child.meta.id.clone());
                        assert_eq!(s.len(), 1, "seed {seed}: {vm} started twice");
                    }
                    record_start(&ops, &id, &vm, at_ms, &Started::Child(child.meta.id)).unwrap();
                }
                Next::Act(Act::CancelChildren { children, by, .. }) => {
                    for ch in &children {
                        ops.cancel(ch, &by, glidex_ops::now_ms()).unwrap();
                    }
                    record_cancels(&ops, &id, &children).unwrap();
                }
                Next::Act(other) => panic!("seed {seed}: {other:?}"),
                Next::Ended(o) => ended = Some(*o),
                Next::Over => panic!("seed {seed}: over without an end"),
                Next::Now => {}
                Next::After(_) => {
                    for (vm, cs) in known.started.clone() {
                        for ch in cs {
                            if ops.get(&ch).unwrap().is_some_and(|o| o.running()) {
                                end_child(&m, &ops, &vm, &ch, State::Done).await;
                            }
                        }
                    }
                }
            }
        }
        let o = ended.unwrap_or_else(|| panic!("seed {seed}: it never ended"));
        assert!(
            matches!(
                advance(&ops, &id, glidex_ops::now_ms()).unwrap(),
                Next::Over
            ),
            "seed {seed}: ended once"
        );
        let c = Cursor::read(&o.status.cursor);
        assert_eq!(c.vms.len(), ids.len(), "seed {seed}: the plan's VMs");
        assert_eq!(o.status.total as usize, c.vms.len());
        assert_eq!(
            o.status.done as usize,
            c.vms.iter().filter(|e| e.outcome.settled()).count(),
            "seed {seed}: the counts add up"
        );
        let by_vm: BTreeMap<&str, &Entry> = c.vms.iter().map(|e| (e.vm.as_str(), e)).collect();
        // No child lost: each started is its VM's.
        for (vm, cs) in &known.started {
            assert_eq!(
                by_vm[vm.as_str()].child.as_ref(),
                cs.first(),
                "seed {seed}: {vm}'s child"
            );
        }
        let mut left = false;
        for e in &c.vms {
            let child = e
                .child
                .as_ref()
                .map(|ch| ops.get(ch).unwrap().unwrap().status.state);
            match e.outcome {
                Outcome::Moved => assert_eq!(child, Some(State::Done), "seed {seed}: {}", e.name),
                Outcome::Left => {
                    left = true;
                    assert!(
                        child == Some(State::Failed)
                            || known.refused.contains(&e.vm)
                            || known.not_allowed.contains(&e.vm),
                        "seed {seed}: {} left: {}",
                        e.name,
                        e.reason
                    );
                }
                Outcome::Cancelled => {
                    left = true;
                    assert_eq!(child, Some(State::Cancelled), "seed {seed}: {}", e.name);
                }
                Outcome::Stopped => assert!(known.stopped.contains(&e.vm), "seed {seed}"),
                Outcome::Gone => assert!(known.deleted.contains(&e.vm), "seed {seed}"),
                Outcome::Waiting => assert!(known.cancelled, "seed {seed}: not reached"),
                Outcome::Starting | Outcome::Migrating => {
                    panic!("seed {seed}: {} still {:?}", e.name, e.outcome)
                }
            }
        }
        let expected = if known.cancelled && o.status.state == State::Cancelled {
            State::Cancelled
        } else if left || !known.extra.is_empty() {
            State::Failed
        } else {
            State::Done
        };
        // A cancel asked after the end decided is too late: the end stands.
        if known.cancelled && o.status.state != State::Cancelled {
            assert!(
                o.spec.cancel.is_none(),
                "seed {seed}: a cancel asked before its end ends it cancelled"
            );
        }
        assert_eq!(
            o.status.state, expected,
            "seed {seed}: {}",
            o.status.message
        );
        assert!(matches!(&o.spec.work, Work::Evacuate { node } if node == "node-a"));
    }
}
