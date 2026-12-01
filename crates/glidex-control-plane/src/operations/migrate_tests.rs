//! The `migrate` kind against a model of the migration record
//! (spec/34-operations.md D19–D21), on a manager of its own: starts as the
//! leader's start writes them (repeated ones, other nodes), the record's
//! steps as the leader, the source and the target write them, cancels
//! through the operation and the old route, before and after the point of
//! no return, and leader changes (the runner opened again over the store).

use super::runner::{Act, Next, acted, advance};
use super::{Op, Operations, State, Work};
use crate::controller::migration::MigrationStart;
use crate::models::{Migration, MigrationPhase, Vm};
use crate::state::{VmManager, VmManagerError};
use std::collections::{BTreeMap, HashSet};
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

const MIB: u64 = 1024 * 1024;

/// A standalone manager (operations on) with `n` VMs placed on `node-a`.
async fn manager(n: usize) -> (tempfile::TempDir, Arc<VmManager>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
    assert!(m.operations_supported());
    let mut ids = Vec::new();
    for i in 0..n {
        let config = serde_json::from_value(serde_json::json!({
            "vcpu_count": 1, "mem_size_mib": 256, "kernel_image_path": "/k",
            "rootfs_path": "/r", "kernel_args": ""
        }))
        .unwrap();
        let vm = m.create_vm(format!("vm{i}"), config).await.unwrap();
        let mut vms = m.vms.write().await;
        let mut v = vms[&vm.id].clone();
        v.status.placement = Some(placement("node-a"));
        v.resource_version += 1;
        m.put_locked(&mut vms, v, vec![]).unwrap();
        ids.push(vm.id);
    }
    (dir, m, ids)
}

fn placement(node: &str) -> crate::models::Placement {
    serde_json::from_value(serde_json::json!({ "node": node, "at": 1 })).unwrap()
}

fn record(target: &str) -> Migration {
    let now = crate::tenancy::now();
    Migration {
        target: target.into(),
        phase: MigrationPhase::Preparing,
        started_at: now,
        updated_at: now,
        downtime_ms: 300,
        placement: Some(placement(target)),
        ..Default::default()
    }
}

/// The VM as the store has it: what the step reads.
fn stored(m: &VmManager, id: &str) -> Option<Vm> {
    crate::store::stored_vm(&m.database(), id).unwrap()
}

/// A start, a migration's steps and its operation's end, through the
/// manager: the record and the operation are written together, a repeated
/// start answers the running one, and the end follows the record's.
#[tokio::test]
async fn a_start_records_both_and_the_operation_follows_to_the_commit() {
    let (_d, m, ids) = manager(1).await;
    let id = &ids[0];
    let ops = m.operations().clone();
    let r = m
        .__start_migration_for_tests(id, Some("node-b"), record("node-b"), "api:u1")
        .await
        .unwrap();
    let (op, new) = r.operation.clone().unwrap();
    assert!(new);
    assert_eq!(op.spec.target, format!("vm:{id}"));
    assert_eq!(
        op.meta.scope.project.as_deref(),
        Some(r.vm.project.as_str())
    );
    assert_eq!(op.spec.deadline_ms, None, "no deadline of its own (O7)");
    let vm = stored(&m, id).unwrap();
    assert_eq!(vm.status.operation.as_deref(), Some(op.meta.id.as_str()));
    assert_eq!(
        vm.status.migration.unwrap().operation.as_deref(),
        Some(op.meta.id.as_str())
    );
    // Asked again, to the same node or anywhere: the running one (D6); to
    // another node: migrating.
    for node in [Some("node-b"), None] {
        let again = m
            .__start_migration_for_tests(id, node, record("node-b"), "api:u2")
            .await
            .unwrap();
        assert_eq!(again.operation, Some((op.clone(), false)));
    }
    assert!(matches!(
        m.__start_migration_for_tests(id, Some("node-c"), record("node-c"), "api:u2")
            .await,
        Err(VmManagerError::Migrating { .. })
    ));
    assert_eq!(ops.running().unwrap().len(), 1);

    let step = |now| advance(&ops, &op.meta.id, now).unwrap();
    assert_eq!(step(1), Next::Now);
    let o = ops.get(&op.meta.id).unwrap().unwrap();
    assert_eq!(
        (o.status.phase.as_str(), o.status.done, o.status.total),
        ("preparing", 0, 256 * MIB)
    );
    assert_eq!(o.spec.work.unit(), "bytes");
    assert!(matches!(step(2), Next::After(_)));
    m.write_migration(id, |r| {
        r.phase = MigrationPhase::Copying;
        r.bytes = 100 * MIB;
        r.iteration = 1;
    })
    .await
    .unwrap();
    assert_eq!(step(3), Next::Now);
    let o = ops.get(&op.meta.id).unwrap().unwrap();
    assert_eq!(o.status.done, 100 * MIB);
    assert_eq!(o.status.message, "copying to node node-b, pass 1");
    m.write_migration(id, |r| {
        r.sent = true;
        r.phase = MigrationPhase::Switching;
        r.received = Some(
            serde_json::from_value(serde_json::json!({
                "instance_id": "i-2", "runner": { "kind": "detached" }, "boot_id": "b",
                "launched_generation": 1, "launched_at": 5,
            }))
            .unwrap(),
        );
        r.source_released = true;
    })
    .await
    .unwrap();
    m.commit_for_tests(id).await.unwrap();
    let vm = stored(&m, id).unwrap();
    assert!(vm.status.migration.is_none() && vm.status.operation.is_none());
    let Next::Ended(o) = step(4) else { panic!() };
    assert_eq!(o.status.state, State::Done);
    assert_eq!(o.status.message, "migrated to node node-b");
    assert_eq!(o.status.done, o.status.total);
}

/// Below the operations' feature level there are none (D20, D23); a
/// migration without one blocks a start as before.
#[tokio::test]
async fn a_migration_without_an_operation_is_left_as_it_was() {
    let (_d, m, ids) = manager(1).await;
    let id = &ids[0];
    m.__set_migration_for_tests(id, Some(record("node-b")))
        .await
        .unwrap();
    assert!(matches!(
        m.__start_migration_for_tests(id, Some("node-b"), record("node-b"), "api:u1")
            .await,
        Err(VmManagerError::Migrating { .. })
    ));
    assert!(m.operations().list().unwrap().is_empty());
}

/// What the model knows of an operation.
#[derive(Debug, Default)]
struct Known {
    vm: String,
    /// How its migration ended, as the record said: what it must end as.
    expect: Option<State>,
    ends: u32,
    end: Option<Op>,
    done: u64,
}

struct Run {
    m: Arc<VmManager>,
    ops: Operations,
    known: BTreeMap<String, Known>,
    following: HashSet<String>,
    seed: u64,
}

impl Run {
    /// The record's end: what the operation it names must end as.
    fn record_ended(&mut self, r: &Migration, committed: bool) {
        let Some(id) = &r.operation else { return };
        let k = self.known.get_mut(id).expect("an operation we started");
        assert!(
            k.expect.is_none(),
            "seed {}: the record ended twice",
            self.seed
        );
        k.expect = Some(if committed {
            State::Done
        } else if r.cancel_asked {
            State::Cancelled
        } else {
            State::Failed
        });
    }

    async fn write(&mut self, vm: &str, f: impl FnOnce(&mut Migration)) {
        let r = self.m.write_migration(vm, f).await.unwrap().unwrap();
        let r = r.status.migration.unwrap();
        if r.phase == MigrationPhase::Failed {
            self.record_ended(&r, false);
        }
    }

    async fn commit(&mut self, vm: &str) {
        let r = self.m.get_vm(vm).await.unwrap().status.migration.unwrap();
        self.m.commit_for_tests(vm).await.unwrap();
        self.record_ended(&r, true);
    }

    /// One of the record's steps, as its writers make them, chosen among
    /// those its phase allows; `false` when it has none in progress.
    async fn advance_record(&mut self, rng: &mut Rng, vm: &str) -> bool {
        let Some(r) = self.m.get_vm(vm).await.unwrap().status.migrating().cloned() else {
            return false;
        };
        let received = || {
            serde_json::from_value(serde_json::json!({
                "instance_id": "i-2", "runner": { "kind": "detached" }, "boot_id": "b",
                "launched_generation": 1, "launched_at": 5,
            }))
            .unwrap()
        };
        match r.phase {
            MigrationPhase::Preparing => match rng.below(3) {
                0 | 1 => self.write(vm, |r| r.phase = MigrationPhase::Copying).await,
                _ => {
                    self.write(vm, |r| {
                        r.phase = MigrationPhase::Cancelling;
                        r.reason = "attaching a disk failed".into();
                    })
                    .await
                }
            },
            MigrationPhase::Copying => match rng.below(6) {
                0..=2 => {
                    let more = rng.below(200) * MIB;
                    self.write(vm, |r| {
                        r.bytes += more;
                        r.iteration += 1;
                    })
                    .await
                }
                3 => {
                    self.write(vm, |r| {
                        r.sent = true;
                        r.phase = MigrationPhase::Switching;
                    })
                    .await
                }
                4 => {
                    self.write(vm, |r| {
                        r.phase = MigrationPhase::Cancelling;
                        r.reason = "the send failed".into();
                    })
                    .await
                }
                // The leader: the source stopped reporting.
                _ => {
                    self.write(vm, |r| {
                        r.phase = MigrationPhase::Failed;
                        r.reason = "node node-a stopped reporting".into();
                    })
                    .await
                }
            },
            MigrationPhase::Switching | MigrationPhase::Cancelling if r.moved() => {
                if r.received.is_none() {
                    if rng.below(5) == 0 {
                        // The leader: nothing runs the guest.
                        self.write(vm, |r| {
                            r.phase = MigrationPhase::Failed;
                            r.reason = "the guest didn't start".into();
                        })
                        .await
                    } else {
                        self.write(vm, |r| r.received = Some(received())).await
                    }
                } else if !r.source_released {
                    self.write(vm, |r| r.source_released = true).await
                } else {
                    self.commit(vm).await
                }
            }
            MigrationPhase::Cancelling => match rng.below(2) {
                0 => self.write(vm, |r| r.target_released = true).await,
                _ => self.write(vm, |r| r.phase = MigrationPhase::Failed).await,
            },
            p => panic!("seed {}: phase {p:?} in progress", self.seed),
        }
        true
    }

    /// A step of a followed operation, as the runner's task makes it: the
    /// step never writes the VM; what it asks the runner to do, the runner
    /// does.
    async fn step(&mut self, id: &str, now: u64) {
        let vm = self.known[id].vm.clone();
        let before = stored(&self.m, &vm);
        let next = advance(&self.ops, id, now).unwrap();
        assert_eq!(
            stored(&self.m, &vm),
            before,
            "seed {}: the step wrote the VM",
            self.seed
        );
        let k = self.known.get_mut(id).unwrap();
        match next {
            Next::Act(Act::CancelMigration { vm, by, operation }) => {
                assert_eq!(operation, id);
                match self.m.cancel_migration_of(&vm, &by, Some(&operation)).await {
                    Ok(_) | Err(VmManagerError::NotMigrating(_)) => {}
                    Err(e) => panic!("seed {}: {e}", self.seed),
                }
                acted(&self.ops, id).unwrap();
            }
            Next::Act(a) => panic!("seed {}: not a migration's: {a:?}", self.seed),
            Next::Ended(o) => {
                k.ends += 1;
                assert_eq!(
                    Some(o.status.state),
                    k.expect,
                    "seed {}: it ended before, or other than, its migration: {o:?}",
                    self.seed
                );
                k.end = Some(*o);
                self.following.remove(id);
            }
            Next::Over => {
                assert!(k.end.is_some(), "seed {}: {id} over, not ended", self.seed);
                self.following.remove(id);
            }
            Next::Now | Next::After(_) => {}
        }
    }

    async fn check(&mut self, ids: &[String], round: u32) {
        let seed = self.seed;
        let all = self.ops.list().unwrap();
        let mut running = HashSet::new();
        for o in &all {
            let k = self.known.get_mut(&o.meta.id).unwrap();
            assert!(k.ends <= 1);
            match &k.end {
                Some(end) => assert_eq!(o, end, "seed {seed} round {round}: an end is final"),
                None => {
                    assert!(o.running(), "seed {seed}: ended unseen: {o:?}");
                    assert!(
                        running.insert(o.spec.target.clone()),
                        "seed {seed} round {round}: two running on {}",
                        o.spec.target
                    );
                }
            }
            assert!(o.status.done >= k.done, "seed {seed}: progress went back");
            assert!(o.status.done <= o.status.total || o.status.total == 0);
            k.done = o.status.done;
        }
        // The VM names the operation of its migration in progress, which
        // runs until the record has ended; none otherwise.
        for id in ids {
            let vm = stored(&self.m, id).unwrap();
            match vm.status.migrating() {
                Some(r) => {
                    assert_eq!(vm.status.operation, r.operation, "seed {seed}");
                    let op = r.operation.as_ref().unwrap();
                    assert!(self.known[op].end.is_none(), "seed {seed} round {round}");
                }
                None => assert_eq!(vm.status.operation, None, "seed {seed} round {round}"),
            }
        }
    }
}

/// Random starts (repeated ones, other nodes), steps of the record, its
/// failures, cancels through the operation and the old route before and
/// after the point of no return, and leader changes, against a model: one
/// running operation per VM; a repeated start answers it; each operation
/// ends exactly once, after its migration, as the record ended (done at the
/// commit, cancelled when it failed after a cancel was asked, failed
/// otherwise); the step never writes the VM.
#[tokio::test]
async fn random_migrations_against_a_model() {
    for seed in 1..=8u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15) | 1);
        let (_d, m, ids) = manager(3).await;
        let db = m.database();
        let mut run = Run {
            ops: Operations::new(db.clone()),
            m: m.clone(),
            known: BTreeMap::new(),
            following: HashSet::new(),
            seed,
        };
        let mut now = 1u64;
        for round in 0..300u32 {
            now += 1;
            match rng.below(100) {
                0..=14 => {
                    let vm = rng.pick(&ids);
                    let node = rng.pick(&[Some("node-b"), Some("node-c"), None]);
                    let cur = m.get_vm(&vm).await.unwrap();
                    let busy =
                        run.ops.running().unwrap().into_iter().find(
                            |o| matches!(&o.spec.work, Work::Migrate { vm: v, .. } if *v == vm),
                        );
                    let target = node.unwrap_or("node-b");
                    let got = m
                        .__start_migration_for_tests(&vm, node, record(target), "api:u1")
                        .await;
                    match (cur.status.migrating(), busy) {
                        (Some(r), Some(o)) if node.is_none_or(|n| n == r.target) => {
                            let Ok(MigrationStart {
                                operation: Some((a, false)),
                                ..
                            }) = got
                            else {
                                panic!("seed {seed} round {round}: {got:?}")
                            };
                            assert_eq!(a.meta.id, o.meta.id);
                        }
                        (Some(_), _) | (None, Some(_)) => assert!(
                            matches!(got, Err(VmManagerError::Migrating { .. })),
                            "seed {seed} round {round}: {got:?}"
                        ),
                        (None, None) => {
                            let Ok(MigrationStart {
                                operation: Some((a, true)),
                                ..
                            }) = got
                            else {
                                panic!("seed {seed} round {round}: {got:?}")
                            };
                            run.known.insert(
                                a.meta.id.clone(),
                                Known {
                                    vm: vm.clone(),
                                    ..Default::default()
                                },
                            );
                            run.following.insert(a.meta.id);
                        }
                    }
                }
                15..=44 => {
                    let vm = rng.pick(&ids);
                    run.advance_record(&mut rng, &vm).await;
                }
                45..=52 if !run.known.is_empty() => {
                    let keys: Vec<String> = run.known.keys().cloned().collect();
                    let id = rng.pick(&keys);
                    let before = run.ops.get(&id).unwrap().unwrap();
                    let after = run.ops.cancel(&id, "api:u9", now).unwrap().unwrap();
                    if before.running() {
                        assert!(after.cancelling());
                    } else {
                        assert_eq!(after, before, "seed {seed}: an end is final");
                    }
                }
                // The old route: through the running operation of the
                // migration in progress, if any (D21), as the one who asked.
                53..=55 => {
                    let vm = rng.pick(&ids);
                    let cur = m.get_vm(&vm).await.unwrap();
                    let following = cur
                        .status
                        .migrating()
                        .and_then(|r| r.operation.clone())
                        .and_then(|id| run.ops.get(&id).unwrap())
                        .filter(|o| o.running());
                    match m.cancel_migration(&vm, "api:old").await {
                        Ok((_, got)) => {
                            assert_eq!(
                                got.as_ref().map(|o| &o.meta.id),
                                following.as_ref().map(|o| &o.meta.id),
                                "seed {seed} round {round}"
                            );
                            if let Some(o) = got {
                                let o = run.ops.get(&o.meta.id).unwrap().unwrap();
                                assert!(
                                    !o.running() || o.cancelling(),
                                    "seed {seed} round {round}: not asked: {o:?}"
                                );
                                let first = following.unwrap().spec.cancel;
                                assert_eq!(
                                    o.spec.cancel.map(|c| c.by),
                                    Some(first.map_or("api:old".into(), |c| c.by)),
                                    "seed {seed}: the first who asked"
                                );
                            }
                        }
                        Err(VmManagerError::NotMigrating(_)) => {
                            assert!(following.is_none(), "seed {seed} round {round}");
                        }
                        Err(e) => panic!("seed {seed}: {e}"),
                    }
                }
                // A leader change: the runner opened again over the store.
                56..=59 => {
                    run.ops = Operations::new(db.clone());
                    run.following = run
                        .ops
                        .running()
                        .unwrap()
                        .into_iter()
                        .map(|o| o.meta.id)
                        .collect();
                }
                _ if !run.following.is_empty() => {
                    let f: Vec<String> = run.following.iter().cloned().collect();
                    let id = rng.pick(&f);
                    run.step(&id, now).await;
                }
                _ => {}
            }
            run.check(&ids, round).await;
        }
        // Then every migration runs out, and every operation follows it to
        // its end.
        for _ in 0..400 {
            let mut busy = false;
            for vm in &ids {
                busy |= run.advance_record(&mut rng, vm).await;
            }
            let f: Vec<String> = run.following.iter().cloned().collect();
            for id in f {
                run.step(&id, now).await;
            }
            run.check(&ids, 0).await;
            if !busy && run.following.is_empty() {
                break;
            }
        }
        assert!(run.ops.running().unwrap().is_empty(), "seed {seed}");
        assert!(!run.known.is_empty(), "seed {seed}");
        let mut ends = BTreeMap::new();
        for (id, k) in &run.known {
            assert_eq!(k.ends, 1, "seed {seed}: {id} ended {} times", k.ends);
            *ends.entry(format!("{:?}", k.expect.unwrap())).or_insert(0) += 1;
        }
        eprintln!("seed {seed}: {} operations, ends {ends:?}", run.known.len());
    }
}
