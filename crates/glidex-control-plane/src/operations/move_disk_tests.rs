//! The `move-disk` kind against a model of a disk's `moving`
//! (spec/34-operations.md D24, D25, O9), on a manager of its own: starts as
//! the API writes them (repeated ones, other datastores), the mover's
//! writes (waiting for its image, its rounds again after a restart, the
//! move done or failed), deletes (refused while it moves) and a disk gone
//! with its VM, and leader changes (the runner opened again over the
//! store).

use super::runner::{Next, advance};
use super::{Operations, State, Work};
use crate::datastore::manage::MoveStart;
use crate::images::qemu_img::DiskFormat;
use crate::images::{Disk, DiskOrigin, MoveSpec};
use crate::state::{VmManager, VmManagerError};
use crate::store::{Event, EventKind};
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

/// A standalone manager (operations on): its controllers don't run, so
/// the test plays the mover.
async fn manager() -> (tempfile::TempDir, Arc<VmManager>) {
    let dir = tempfile::tempdir().unwrap();
    let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
    assert!(m.operations_supported());
    (dir, m)
}

/// A ready disk `id` on the local datastore.
fn new_disk(m: &VmManager, id: &str) {
    let mut d = Disk::new(
        id.into(),
        format!("disk-{id}"),
        "p".into(),
        DiskFormat::Qcow2,
        1 << 30,
        DiskOrigin::Blank,
    );
    d.node = Some("node-a".into());
    m.images.put_disk(&d).unwrap();
}

fn spec(datastore: &str) -> MoveSpec {
    MoveSpec {
        datastore: datastore.into(),
        node: None,
        mover: "node-a".into(),
        flatten: false,
        raw: false,
        operation: None,
    }
}

/// The disk as the store has it: what the step reads.
fn stored(m: &VmManager, id: &str) -> Option<Disk> {
    crate::store::stored_disk_and_failure(&m.database(), id, 0)
        .unwrap()
        .0
}

/// The mover's end, as its round writes it: the move done (the moved
/// record, event `Moved`) or failed (`moving` cleared, event `MoveFailed`).
fn mover_ends(m: &VmManager, id: &str, done: bool) -> Disk {
    let d = m.images.get_disk(id).unwrap();
    let s = d.moving.clone().unwrap();
    let (w, ev) = if done {
        (
            m.images.moved_record(&d, &s),
            Event::new("controller", EventKind::Normal, "Moved", "now on it"),
        )
    } else {
        let mut w = d.clone();
        w.end_move();
        (
            w,
            Event::new(
                "controller",
                EventKind::Warning,
                "MoveFailed",
                "it stays on datastore local: qemu-img failed",
            ),
        )
    };
    m.put_disk_with_event(&w, Some(ev)).unwrap();
    d
}

/// A start writes the move and its operation in one write, named on the
/// disk; a start to the same datastore answers it (D6), another datastore
/// and a delete are refused with it (D25, O9); the step follows the mover
/// to the end, and the disk names no operation after.
#[tokio::test]
async fn a_start_records_both_and_the_operation_follows_the_mover() {
    let (_d, m) = manager().await;
    new_disk(&m, "d1");
    let ops = m.operations().clone();
    let r = m
        .__start_move_for_tests("d1", spec("ds-b"), "api:u1")
        .await
        .unwrap();
    let (op, new) = r.operation.clone().unwrap();
    assert!(new);
    assert_eq!(op.spec.target, "disk:d1");
    assert_eq!(op.spec.work.kind(), "move-disk");
    assert_eq!(op.spec.work.unit(), "bytes");
    assert_eq!(op.spec.work.start_action(), "moveDisk");
    assert_eq!(op.meta.scope.project.as_deref(), Some("p"));
    assert_eq!(op.spec.deadline_ms, None, "no deadline yet (O10, task 3)");
    assert_eq!(r.disk.operation.as_deref(), Some(op.meta.id.as_str()));
    let d = stored(&m, "d1").unwrap();
    assert_eq!(d.operation.as_deref(), Some(op.meta.id.as_str()));
    assert_eq!(
        d.moving.unwrap().operation.as_deref(),
        Some(op.meta.id.as_str())
    );

    // The same destination: the running one. Another: refused, with it.
    let again = m
        .__start_move_for_tests("d1", spec("ds-b"), "api:u2")
        .await
        .unwrap();
    assert_eq!(again.operation, Some((op.clone(), false)));
    let refused = m.__start_move_for_tests("d1", spec("ds-c"), "api:u2").await;
    assert!(
        matches!(&refused, Err(VmManagerError::DiskMoving { operation: Some(o), .. }) if *o == op.meta.id),
        "{refused:?}"
    );
    // Deleting it while it moves (O9), resizing it, extending its root.
    for e in [
        m.delete_disk("d1").await.unwrap_err(),
        m.extend_root("d1", crate::images::ExtendMode::OnBoot)
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(&e, VmManagerError::DiskMoving { operation: Some(o), .. } if *o == op.meta.id),
            "{e:?}"
        );
    }
    assert!(stored(&m, "d1").unwrap().deletion_requested_at.is_none());
    assert_eq!(ops.running().unwrap().len(), 1);

    let step = |now| advance(&ops, &op.meta.id, now).unwrap();
    assert_eq!(step(1), Next::Now);
    let o = ops.get(&op.meta.id).unwrap().unwrap();
    assert_eq!(o.status.phase, "copying");
    assert_eq!(o.status.message, "copying to datastore ds-b on node node-a");
    assert!(matches!(step(2), Next::After(_)));

    mover_ends(&m, "d1", true);
    let d = stored(&m, "d1").unwrap();
    assert!(d.moving.is_none() && d.operation.is_none(), "{d:?}");
    assert_eq!(d.datastore, "ds-b");
    let Next::Ended(o) = step(3) else { panic!() };
    assert_eq!(o.status.state, State::Done);
    assert_eq!(o.status.message, "moved to datastore ds-b");
    assert_eq!(o.status.phase, "moved");
    assert_eq!(step(4), Next::Over);

    // Now another move starts; the mover fails it.
    let r = m
        .__start_move_for_tests("d1", spec("local"), "api:u1")
        .await
        .unwrap();
    let (op2, true) = r.operation.unwrap() else {
        panic!()
    };
    mover_ends(&m, "d1", false);
    let Next::Ended(o) = advance(&ops, &op2.meta.id, 5).unwrap() else {
        panic!()
    };
    assert_eq!(o.status.state, State::Failed);
    assert_eq!(
        o.status.message,
        "the move to datastore local failed: it stays on datastore local: qemu-img failed"
    );
    // And it can be deleted once nothing moves.
    let d = stored(&m, "d1").unwrap();
    assert!(d.moving.is_none() && d.operation.is_none());
}

/// While the operation of a move that has just ended hasn't ended yet, a
/// new start and a delete are refused with it: one operation per disk, so
/// the step sees how its move ended before another begins or the disk
/// goes.
#[tokio::test]
async fn a_new_move_waits_for_the_last_ones_operation() {
    let (_d, m) = manager().await;
    new_disk(&m, "d1");
    let r = m
        .__start_move_for_tests("d1", spec("ds-b"), "api:u1")
        .await
        .unwrap();
    let (op, _) = r.operation.unwrap();
    mover_ends(&m, "d1", true);
    for e in [
        m.__start_move_for_tests("d1", spec("local"), "api:u1")
            .await
            .unwrap_err(),
        m.delete_disk("d1").await.unwrap_err(),
    ] {
        assert!(
            matches!(&e, VmManagerError::DiskMoving { operation: Some(o), .. } if *o == op.meta.id),
            "{e:?}"
        );
    }
    assert!(matches!(
        advance(m.operations(), &op.meta.id, 1).unwrap(),
        Next::Ended(_)
    ));
    assert!(
        m.__start_move_for_tests("d1", spec("local"), "api:u1")
            .await
            .unwrap()
            .operation
            .is_some_and(|(_, new)| new)
    );
}

/// A move without an operation (one from before the upgrade, or whose
/// mover runs the release before, D30) is refused to another start as
/// before, and a delete too (O9).
#[tokio::test]
async fn a_move_without_an_operation_is_left_as_it_was() {
    let (_d, m) = manager().await;
    new_disk(&m, "d1");
    let mut d = m.images.get_disk("d1").unwrap();
    d.moving = Some(spec("ds-b"));
    m.images.put_disk(&d).unwrap();
    for e in [
        m.__start_move_for_tests("d1", spec("ds-b"), "api:u1")
            .await
            .unwrap_err(),
        m.delete_disk("d1").await.unwrap_err(),
    ] {
        assert!(
            matches!(
                e,
                VmManagerError::DiskMoving {
                    operation: None,
                    ..
                }
            ),
            "{e:?}"
        );
    }
    assert!(m.operations().list().unwrap().is_empty());
}

/// What the model knows of an operation.
#[derive(Debug, Default)]
struct Known {
    disk: String,
    /// How its move ended, as the disk said: what it must end as.
    expect: Option<State>,
    ends: u32,
    end: Option<super::Op>,
}

struct Run {
    m: Arc<VmManager>,
    ops: Operations,
    known: BTreeMap<String, Known>,
    following: HashSet<String>,
    seed: u64,
}

impl Run {
    fn ended(&mut self, op: Option<&str>, state: State) {
        let Some(id) = op else { return };
        let k = self.known.get_mut(id).expect("an operation we started");
        assert!(
            k.expect.is_none(),
            "seed {}: the move ended twice",
            self.seed
        );
        k.expect = Some(state);
    }

    /// One of the mover's writes, among those a move in progress allows;
    /// `false` when the disk doesn't move.
    fn mover(&mut self, rng: &mut Rng, id: &str) -> bool {
        let Ok(d) = self.m.images.get_disk(id) else {
            return false;
        };
        let Some(s) = d.moving.clone() else {
            return false;
        };
        match rng.below(6) {
            // Waiting for its image on the destination.
            0 => {
                let mut w = d.clone();
                crate::controller::vm::set_cond(
                    &mut w.conditions,
                    "Ready",
                    crate::models::Tristate::False,
                    "MovePending",
                    format!("the image isn't on {} yet", s.datastore),
                );
                self.m.images.put_disk(&w).unwrap();
            }
            // The mover restarted: its round writes the disk as it is.
            1 => self.m.images.put_disk(&d).unwrap(),
            2 | 3 => {
                mover_ends(&self.m, id, true);
                self.ended(s.operation.as_deref(), State::Done);
            }
            _ => {
                mover_ends(&self.m, id, false);
                self.ended(s.operation.as_deref(), State::Failed);
            }
        }
        true
    }

    /// A step of a followed operation, as the runner's task makes it: the
    /// step never writes the disk.
    fn step(&mut self, id: &str, now: u64) {
        let disk = self.known[id].disk.clone();
        let before = stored(&self.m, &disk);
        let next = advance(&self.ops, id, now).unwrap();
        assert_eq!(
            stored(&self.m, &disk),
            before,
            "seed {}: the step wrote the disk",
            self.seed
        );
        let k = self.known.get_mut(id).unwrap();
        match next {
            Next::Ended(o) => {
                k.ends += 1;
                assert_eq!(
                    Some(o.status.state),
                    k.expect,
                    "seed {}: it ended before, or other than, its move: {o:?}",
                    self.seed
                );
                k.end = Some(*o);
                self.following.remove(id);
            }
            Next::Over => {
                assert!(k.end.is_some(), "seed {}: {id} over, not ended", self.seed);
                self.following.remove(id);
            }
            Next::Act(a) => panic!("seed {}: a move asks nothing: {a:?}", self.seed),
            Next::Now | Next::After(_) => {}
        }
    }

    fn check(&mut self, disks: &[String], round: u32) {
        let seed = self.seed;
        let mut running = HashSet::new();
        for o in &self.ops.list().unwrap() {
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
        }
        // The disk names the operation of its move in progress, which runs
        // until the move has ended; none otherwise.
        for id in disks {
            let Some(d) = stored(&self.m, id) else {
                continue;
            };
            match &d.moving {
                Some(s) => {
                    assert_eq!(d.operation, s.operation, "seed {seed} round {round}");
                    let op = s.operation.as_ref().unwrap();
                    assert!(self.known[op].end.is_none(), "seed {seed} round {round}");
                }
                None => assert_eq!(d.operation, None, "seed {seed} round {round}"),
            }
        }
    }
}

/// Random starts (repeated ones, other datastores), the mover's writes
/// (waiting, restarts, done, failed), deletes (refused while it moves),
/// disks gone with their VM while they move, and leader changes, against a
/// model: one running operation per disk; a repeated start answers it and
/// one elsewhere is refused with it; each operation ends exactly once,
/// after its move, as the move ended (done on the destination, failed
/// otherwise or when the disk went); the disk names the running one; the
/// step never writes the disk.
#[tokio::test]
async fn random_moves_against_a_model() {
    const DATASTORES: [&str; 3] = ["local", "ds-b", "ds-c"];
    for seed in 1..=8u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15) | 1);
        let (_d, m) = manager().await;
        let db = m.database();
        let mut disks: Vec<String> = (0..3).map(|i| format!("d{i}")).collect();
        for d in &disks {
            new_disk(&m, d);
        }
        let mut next_disk = disks.len();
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
                // A start, to anywhere but where the disk is (the API
                // refuses that one first).
                0..=19 => {
                    let id = rng.pick(&disks);
                    let Ok(cur) = m.images.get_disk(&id) else {
                        continue;
                    };
                    let to: Vec<&str> = DATASTORES
                        .iter()
                        .copied()
                        .filter(|d| *d != cur.datastore)
                        .collect();
                    let to = rng.pick(&to);
                    let busy = run
                        .ops
                        .running()
                        .unwrap()
                        .into_iter()
                        .find(|o| o.spec.target == format!("disk:{id}"));
                    let got = m.__start_move_for_tests(&id, spec(to), "api:u1").await;
                    match (&cur.moving, busy) {
                        (Some(s), Some(o)) if s.datastore == to => {
                            let Ok(MoveStart {
                                operation: Some((a, false)),
                                ..
                            }) = &got
                            else {
                                panic!("seed {seed} round {round}: {got:?}")
                            };
                            assert_eq!(a.meta.id, o.meta.id);
                        }
                        (Some(_), o) | (None, o @ Some(_)) => assert!(
                            matches!(&got, Err(VmManagerError::DiskMoving { operation, .. })
                                if *operation == o.as_ref().map(|o| o.meta.id.clone())),
                            "seed {seed} round {round}: {got:?}"
                        ),
                        (None, None) => {
                            let Ok(MoveStart {
                                operation: Some((a, true)),
                                ..
                            }) = got
                            else {
                                panic!("seed {seed} round {round}: {got:?}")
                            };
                            run.known.insert(
                                a.meta.id.clone(),
                                Known {
                                    disk: id.clone(),
                                    ..Default::default()
                                },
                            );
                            run.following.insert(a.meta.id);
                        }
                    }
                }
                20..=49 => {
                    let id = rng.pick(&disks);
                    run.mover(&mut rng, &id);
                }
                // A delete: refused while it moves (O9); else the disk goes
                // (as its controller then removes it), and a new one comes.
                50..=54 => {
                    let id = rng.pick(&disks);
                    let Ok(cur) = m.images.get_disk(&id) else {
                        continue;
                    };
                    let busy = run
                        .ops
                        .running()
                        .unwrap()
                        .into_iter()
                        .find(|o| o.spec.target == format!("disk:{id}"));
                    if cur.moving.is_some() || busy.is_some() {
                        let e = m.delete_disk(&id).await.unwrap_err();
                        let want = cur.operation.clone().or(busy.map(|o| o.meta.id));
                        assert!(
                            matches!(&e, VmManagerError::DiskMoving { operation, .. }
                                if *operation == want),
                            "seed {seed}: {e:?}"
                        );
                        assert_eq!(
                            stored(&m, &id),
                            Some(cur),
                            "seed {seed}: refused, unchanged"
                        );
                    } else {
                        run.remove(&id);
                        disks.retain(|d| *d != id);
                        let n = format!("d{next_disk}");
                        next_disk += 1;
                        new_disk(&m, &n);
                        disks.push(n);
                    }
                }
                // A disk gone while it moves: its VM's own, deleted with
                // the VM (which doesn't ask the disk).
                55..=56 => {
                    let id = rng.pick(&disks);
                    let Ok(cur) = m.images.get_disk(&id) else {
                        continue;
                    };
                    if let Some(s) = &cur.moving {
                        run.ended(s.operation.as_deref(), State::Failed);
                        run.remove(&id);
                        disks.retain(|d| *d != id);
                        let n = format!("d{next_disk}");
                        next_disk += 1;
                        new_disk(&m, &n);
                        disks.push(n);
                    }
                }
                // A leader change: the runner opened again over the store.
                57..=60 => {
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
                    run.step(&id, now);
                }
                _ => {}
            }
            run.check(&disks, round);
        }
        // Then every move runs out, and every operation follows it to its
        // end.
        for _ in 0..400 {
            let mut busy = false;
            for d in disks.clone() {
                busy |= run.mover(&mut rng, &d);
            }
            let f: Vec<String> = run.following.iter().cloned().collect();
            for id in f {
                run.step(&id, now);
            }
            run.check(&disks, 0);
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
        assert!(ends.len() >= 2, "seed {seed}: both ends seen: {ends:?}");
    }
}

impl Run {
    /// The disk's record removed, as its controller does once it is
    /// deleted, with its events.
    fn remove(&mut self, id: &str) {
        self.m
            .store
            .commit(crate::store::Commit {
                delete_disks: vec![id],
                ..Default::default()
            })
            .unwrap();
        let _ = self
            .m
            .store
            .delete_events(&crate::store::event_key("disk", id));
        self.m.images.uncache_disk(id);
    }
}

/// The kind as the operations table and the API show it.
#[test]
fn the_kind_reads_as_the_disk_and_isnt_cancelled_yet() {
    let w = Work::MoveDisk {
        disk: "d1".into(),
        datastore: "ds".into(),
        node: None,
        flatten: false,
    };
    let scope = super::Scope {
        project: Some("p".into()),
        tenant: None,
    };
    let (action, ent, _) = w.read_on(&scope);
    assert_eq!(action, "readDisk");
    assert_eq!(ent, crate::authz::Ent::Disk("d1".into()));
    assert_eq!(w.controller(), "disk-move");
    assert_eq!(w.on_cancel(), super::OnCancel::Follow);
    assert!(!w.cancellable());
    // Stored as its request, and read back.
    let v = serde_json::to_value(&w).unwrap();
    assert_eq!(
        v,
        serde_json::json!({ "kind": "move-disk", "disk": "d1", "datastore": "ds" })
    );
    assert_eq!(serde_json::from_value::<Work>(v).unwrap(), w);
    // One per disk, whatever its destination.
    use glidex_ops::Work as _;
    assert!(w.same(&Work::MoveDisk {
        disk: "d1".into(),
        datastore: "other".into(),
        node: None,
        flatten: true,
    }));
}

/// Records of the release before (no `operation`) still read, and a disk
/// without one is written as before (D30: nothing new below level 5).
#[test]
fn records_without_the_new_fields_read_and_are_written_as_before() {
    let old = serde_json::json!({
        "id": "d1", "name": "d", "format": "qcow2", "size_bytes": 1, "origin": {"kind": "blank"},
        "created_at": 1, "node": "n1",
        "moving": {"datastore": "nfs", "mover": "n1"},
    });
    let d: Disk = serde_json::from_value(old.clone()).unwrap();
    assert!(d.operation.is_none() && d.moving.as_ref().unwrap().operation.is_none());
    let back = serde_json::to_value(&d).unwrap();
    assert!(back.get("operation").is_none(), "{back}");
    assert!(back["moving"].get("operation").is_none(), "{back}");
}
