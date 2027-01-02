//! The `move-disk` kind against a model of a disk's `moving`
//! (spec/34-operations.md D24–D27, O9, O10), on a manager of its own:
//! starts as the API writes them (repeated ones, other datastores), the
//! mover's writes (its progress, waiting for its image and failing after
//! the limit, its rounds again after a restart, the move done, failed or
//! cancelled), cancels, deletes (refused while it moves) and a disk gone
//! with its VM, and leader changes (the runner opened again over the
//! store); and moves between two hyperstor pools, hyperstor's own (D31,
//! spec/24-storage.md S41).

use super::runner::{Act, Next, acted, advance};
use super::{Operations, State, Work};
use crate::controller::disk::{MoveNext, after_copy, before_copy, hyperstor_next, with_progress};
use crate::datastore::hyperstor::{HsOperation, HsState};
use crate::datastore::manage::MoveStart;
use crate::images::ImageError;
use crate::images::qemu_img::DiskFormat;
use crate::images::{Disk, DiskOrigin, LeftBehind, MoveSpec};
use crate::state::{VmManager, VmManagerError};
use crate::store::{Event, EventKind};
use std::collections::{BTreeMap, BTreeSet, HashSet};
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

/// A ready disk `id` on the local datastore; one named `h…` on the
/// hyperstor datastore `hs-a` (spec/24-storage.md S41).
fn new_disk(m: &VmManager, id: &str) {
    let mut d = Disk::new(
        id.into(),
        format!("disk-{id}"),
        "p".into(),
        DiskFormat::Qcow2,
        1 << 30,
        DiskOrigin::Blank,
    );
    if is_hyperstor(id) {
        d.datastore = "hs-a".into();
        d.format = DiskFormat::Raw;
    } else {
        d.node = Some("node-a".into());
    }
    m.images.put_disk(&d).unwrap();
}

/// Whether the model's disk `id` is on hyperstor, moving only between its
/// pools `hs-a` and `hs-b` (moves onto and off it are refused at the
/// start, S41).
fn is_hyperstor(id: &str) -> bool {
    id.starts_with('h')
}

fn spec(datastore: &str) -> MoveSpec {
    MoveSpec {
        datastore: datastore.into(),
        node: None,
        mover: "node-a".into(),
        flatten: false,
        raw: false,
        operation: None,
        cancel_asked: false,
        bytes: 0,
        records_source: !is_hyperstor(datastore),
        volume_made: None,
        stopped: None,
        checking: false,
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
    assert_eq!(
        op.spec.deadline_ms, None,
        "no deadline: O10's limit is the mover's"
    );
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

/// A cancel through the runner, as its task makes it (D26): `CancelOperation`
/// writes `spec.cancel`; the step asks the move's cancel, once; the leader
/// sets `moving.cancel_asked`; the ask is recorded, and not made again.
async fn cancel(m: &VmManager, op: &str, now: u64) {
    let ops = m.operations();
    ops.cancel(op, "api:u2", now).unwrap().unwrap();
    let Next::Act(Act::CancelMove {
        disk,
        by,
        operation,
    }) = advance(ops, op, now).unwrap()
    else {
        panic!("a move's cancel is asked of the leader");
    };
    assert_eq!((by.as_str(), operation.as_str()), ("api:u2", op));
    assert!(m.cancel_move_of(&disk, &operation).await.unwrap());
    assert!(!m.cancel_move_of(&disk, &operation).await.unwrap(), "once");
    assert!(acted(ops, op).unwrap().is_some());
    let d = stored(m, &disk).unwrap();
    assert!(d.moving.unwrap().cancel_asked, "the leader's write");
    // Then it follows the move: cancelling until the mover ends it.
    assert_eq!(advance(ops, op, now).unwrap(), Next::Now);
    let o = ops.get(op).unwrap().unwrap();
    assert_eq!(o.status.phase, "cancelling");
    assert!(matches!(advance(ops, op, now).unwrap(), Next::After(_)));
}

/// A started move, followed to its first phase.
async fn started(m: &VmManager, id: &str) -> String {
    new_disk(m, id);
    let r = m
        .__start_move_for_tests(id, spec("ds-b"), "api:u1")
        .await
        .unwrap();
    let op = r.operation.unwrap().0.meta.id;
    assert_eq!(advance(m.operations(), &op, 1).unwrap(), Next::Now);
    op
}

/// The disk's events' reasons, oldest first.
fn reasons(m: &VmManager, id: &str) -> Vec<String> {
    m.store
        .events(&crate::store::event_key("disk", id))
        .unwrap()
        .into_iter()
        .map(|e| e.reason)
        .collect()
}

/// A cancel while the move waits for its image on the destination
/// (`MovePending`): the mover's next round ends it without copying; the
/// disk stays where it was, names no operation, and the operation ends
/// cancelled.
#[tokio::test]
async fn a_cancel_while_pending_ends_the_move_where_it_was() {
    let (_d, m) = manager().await;
    let op = started(&m, "d1").await;
    let mut d = m.images.get_disk("d1").unwrap();
    crate::controller::vm::set_cond(
        &mut d.conditions,
        "Ready",
        crate::models::Tristate::False,
        "MovePending",
        "the image isn't on ds-b yet",
    );
    m.images.put_disk(&d).unwrap();
    cancel(&m, &op, 2).await;

    let d = m.images.get_disk("d1").unwrap();
    let s = d.moving.clone().unwrap();
    assert_eq!(before_copy(&s, || Ok(false)), MoveNext::Cancelled);
    let w = m.end_cancelled_move(d).unwrap();
    assert!(w.moving.is_none() && w.operation.is_none(), "{w:?}");
    assert!(w.conditions.iter().all(|c| c.reason != "MovePending"));
    assert_eq!(w.datastore, "local");
    assert_eq!(reasons(&m, "d1").last().unwrap(), "MoveCancelled");

    let Next::Ended(o) = advance(m.operations(), &op, 3).unwrap() else {
        panic!()
    };
    assert_eq!(o.status.state, State::Cancelled);
    assert_eq!(o.status.message, "cancelled; it stays on datastore local");
    assert_eq!(o.status.phase, "cancelled");
    assert_eq!(o.spec.cancel.unwrap().by, "api:u2");
    // The disk is free again.
    assert!(
        m.__start_move_for_tests("d1", spec("ds-b"), "api:u1")
            .await
            .unwrap()
            .operation
            .is_some_and(|(_, new)| new)
    );
}

/// A cancel while the mover copies: the round that copies sees it, stops
/// the copy, and the stopped copy ends the move cancelled, not failed.
#[tokio::test]
async fn a_cancel_while_copying_stops_the_copy_and_ends_cancelled() {
    let (_d, m) = manager().await;
    let op = started(&m, "d1").await;
    // The round began before the cancel.
    let began = m.images.get_disk("d1").unwrap().moving.unwrap();
    cancel(&m, &op, 2).await;
    let latest = m.images.get_disk("d1").unwrap();
    let stopped = Err(ImageError::Stopped("qemu-img was stopped".into()));
    assert_eq!(after_copy(&latest, &began, &stopped), MoveNext::Cancelled);
    m.end_cancelled_move(latest).unwrap();
    let Next::Ended(o) = advance(m.operations(), &op, 3).unwrap() else {
        panic!()
    };
    assert_eq!(o.status.state, State::Cancelled);
    assert!(!reasons(&m, "d1").contains(&"MoveFailed".to_string()));
    let d = stored(&m, "d1").unwrap();
    assert!(d.moving.is_none() && d.operation.is_none());
    assert_eq!(d.datastore, "local");
}

/// A cancel after the copy was renamed into place: past the point of no
/// return, the move finishes, and the operation ends done, whether the
/// round sees the cancel after its copy or (restarted) before it.
#[tokio::test]
async fn a_cancel_after_the_rename_is_ignored_and_ends_done() {
    let (_d, m) = manager().await;
    for (id, restarted) in [("d1", false), ("d2", true)] {
        let op = started(&m, id).await;
        let began = m.images.get_disk(id).unwrap().moving.unwrap();
        cancel(&m, &op, 2).await;
        let latest = m.images.get_disk(id).unwrap();
        let next = if restarted {
            before_copy(latest.moving.as_ref().unwrap(), || Ok(true))
        } else {
            after_copy(&latest, &began, &Ok(()))
        };
        assert_eq!(
            next,
            if restarted {
                MoveNext::Copy
            } else {
                MoveNext::Moved
            }
        );
        mover_ends(&m, id, true);
        let Next::Ended(o) = advance(m.operations(), &op, 3).unwrap() else {
            panic!()
        };
        assert_eq!(o.status.state, State::Done, "{o:?}");
        assert_eq!(o.status.message, "moved to datastore ds-b");
        assert!(o.spec.cancel.is_some(), "asked, and ignored");
        assert_eq!(stored(&m, id).unwrap().datastore, "ds-b");
    }
}

/// Progress (D27): the mover's writes of `moving.bytes` reach the
/// operation as `done` of the disk's size, in bytes; one that wouldn't go
/// forwards, or comes after a cancel, isn't written; the operation's `done`
/// never goes back, and stays at its end.
#[tokio::test]
async fn the_movers_progress_reaches_the_operation() {
    let (_d, m) = manager().await;
    let op = started(&m, "d1").await;
    let ops = m.operations();
    let began = m.images.get_disk("d1").unwrap().moving.unwrap();
    let shown = |ops: &Operations| {
        let o = ops.get(&op).unwrap().unwrap();
        (o.status.done, o.status.total, o.status.phase)
    };
    assert_eq!(
        shown(ops),
        (0, 1 << 30, "copying".into()),
        "the total from the start"
    );
    assert!(
        m.record_move_progress("d1", &began, 256 << 20)
            .await
            .unwrap()
    );
    assert_eq!(stored(&m, "d1").unwrap().moving.unwrap().bytes, 256 << 20);
    assert_eq!(advance(ops, &op, 2).unwrap(), Next::Now);
    assert_eq!(shown(ops), (256 << 20, 1 << 30, "copying".into()));
    assert_eq!(ops.get(&op).unwrap().unwrap().spec.work.unit(), "bytes");
    // Not forwards: nothing written, nothing changes.
    assert!(
        !m.record_move_progress("d1", &began, 100 << 20)
            .await
            .unwrap()
    );
    assert!(
        !m.record_move_progress("d1", &began, 256 << 20)
            .await
            .unwrap()
    );
    assert!(matches!(advance(ops, &op, 3).unwrap(), Next::After(_)));
    // More than the disk (a copy's metadata): capped.
    assert!(m.record_move_progress("d1", &began, 2 << 30).await.unwrap());
    assert_eq!(advance(ops, &op, 4).unwrap(), Next::Now);
    assert_eq!(shown(ops).0, 1 << 30);

    // After a cancel: no more progress; the cancel is kept.
    let op2 = started(&m, "d2").await;
    let began2 = m.images.get_disk("d2").unwrap().moving.unwrap();
    assert!(
        m.record_move_progress("d2", &began2, 1 << 20)
            .await
            .unwrap()
    );
    cancel(&m, &op2, 5).await;
    assert!(
        !m.record_move_progress("d2", &began2, 2 << 20)
            .await
            .unwrap()
    );
    let s = stored(&m, "d2").unwrap().moving.unwrap();
    assert!(s.cancel_asked && s.bytes == 1 << 20, "{s:?}");

    // The end keeps the last `done`.
    mover_ends(&m, "d1", true);
    let Next::Ended(o) = advance(ops, &op, 6).unwrap() else {
        panic!()
    };
    assert_eq!(o.status.state, State::Done);
    assert_eq!((o.status.done, o.status.total), (1 << 30, 1 << 30));
}

/// A move that waits for its image on the destination (`MovePending`) for
/// more than the limit (O10, an hour) is ended failed by its mover, with
/// the event `MoveFailed` naming the datastore, and the operation ends
/// failed with that reason; up to the limit it waits on.
#[tokio::test]
async fn a_pending_move_fails_after_the_limit() {
    const T: u64 = 1_800_000_000;
    const LIMIT: u64 = crate::controller::disk::MOVE_PENDING_LIMIT_SECS;
    let (_d, m) = manager().await;
    let op = started(&m, "d1").await;
    let ops = m.operations();
    let why = "the image isn't on datastore ds-b yet";
    let wait = |now: u64| m.move_waits(m.images.get_disk("d1").unwrap(), why.into(), now, LIMIT);
    assert!(!wait(T).unwrap());
    assert_eq!(advance(ops, &op, 2).unwrap(), Next::Now);
    assert_eq!(ops.get(&op).unwrap().unwrap().status.phase, "pending");
    assert!(!wait(T + LIMIT).unwrap(), "at the limit, not past it");
    assert!(matches!(advance(ops, &op, 3).unwrap(), Next::After(_)));
    assert!(wait(T + LIMIT + 1).unwrap());

    let d = stored(&m, "d1").unwrap();
    assert!(d.moving.is_none() && d.operation.is_none(), "{d:?}");
    assert!(d.conditions.iter().all(|c| c.reason != "MovePending"));
    assert_eq!(d.datastore, "local");
    let ev = m
        .store
        .events(&crate::store::event_key("disk", "d1"))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(ev.reason, "MoveFailed");
    assert_eq!(
        ev.message,
        format!(
            "it stays on datastore local: it waited more than 1 hour to copy to datastore ds-b: {why}"
        )
    );
    let Next::Ended(o) = advance(ops, &op, 4).unwrap() else {
        panic!()
    };
    assert_eq!(o.status.state, State::Failed);
    assert_eq!(o.status.phase, "failed");
    assert_eq!(
        o.status.message,
        format!("the move to datastore ds-b failed: {}", ev.message)
    );
}

/// What the model knows of an operation.
#[derive(Debug, Default)]
struct Known {
    disk: String,
    /// Its place in the order the run started operations. Operation ids
    /// are random, so the run picks among operations in this order, not by
    /// id or a set's: else the same seed takes a different path each time
    /// (#751).
    n: usize,
    /// How its move ended, as the disk said: done on the destination;
    /// cancelled by its mover; failed, or gone (and then it ends cancelled
    /// if a cancel was asked by its end, D24).
    expect: Option<State>,
    ends: u32,
    end: Option<super::Op>,
    /// The highest `done` it has shown (D27: never going back).
    done: u64,
}

/// The mover's copy of a disk on its destination, as the model has it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Made {
    /// The temporary copy, part made.
    Temp,
    /// Renamed into place: the point of no return.
    Placed,
}

/// Hyperstor's move of a disk's volume (S41), as the model's hyperstor
/// runs it: what `GetOperation` and `ListOperations` would say.
#[derive(Debug, Clone)]
struct HsMove {
    op: HsOperation,
    /// The datastore (pool) it moves the volume to.
    to: String,
    /// Past its switch: the volume is there.
    switched: bool,
}

struct Run {
    m: Arc<VmManager>,
    ops: Operations,
    known: BTreeMap<String, Known>,
    following: HashSet<String>,
    /// Copies on destinations, by disk.
    copies: BTreeMap<String, Made>,
    /// Hyperstor's last move of each hyperstor disk's volume.
    hs: BTreeMap<String, HsMove>,
    /// Where hyperstor has each hyperstor disk's volume: the truth the
    /// disk's record must come back to.
    hs_at: BTreeMap<String, String>,
    /// The hyperstor disks whose mover follows hyperstor's move by its id
    /// (forgotten when the mover restarts).
    hs_following: HashSet<String>,
    hs_ops: u32,
    /// Where each other disk's files are, as the datastores have them: the
    /// disk's own, and what its moves left (S54).
    files: BTreeMap<String, BTreeSet<String>>,
    seed: u64,
}

impl Run {
    /// `ids` in the order the run started them.
    fn in_start_order(&self, ids: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut v: Vec<String> = ids.into_iter().collect();
        v.sort_by_key(|id| self.known[id].n);
        v
    }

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

    /// What the mover does after its round decided `next`, as its round
    /// writes it.
    fn mover_does(&mut self, id: &str, d: &Disk, next: MoveNext) {
        let op = d.moving.as_ref().and_then(|s| s.operation.clone());
        match next {
            MoveNext::Moved => {
                assert_eq!(self.copies.remove(id), Some(Made::Placed));
                let to = d.moving.as_ref().unwrap().datastore.clone();
                assert!(
                    self.files.get_mut(id).unwrap().insert(to),
                    "seed {}: an old copy was where the disk went",
                    self.seed
                );
                mover_ends(&self.m, id, true);
                self.ended(op.as_deref(), State::Done);
            }
            MoveNext::Cancelled => {
                // Only the leader asks it, of a cancelled operation.
                let o = self.ops.get(op.as_deref().unwrap()).unwrap().unwrap();
                assert!(o.spec.cancel.is_some(), "seed {}", self.seed);
                // The round removes the copy (the stopped copy's, or one a
                // restart left), then ends the move.
                assert_ne!(self.copies.remove(id), Some(Made::Placed));
                self.m.end_cancelled_move(d.clone()).unwrap();
                self.ended(op.as_deref(), State::Cancelled);
            }
            MoveNext::Failed(_) => {
                // A failed copy's temporary file goes with it.
                assert_ne!(self.copies.remove(id), Some(Made::Placed));
                mover_ends(&self.m, id, false);
                self.ended(op.as_deref(), State::Failed);
            }
            MoveNext::Pending(why) => {
                let mut w = d.clone();
                crate::controller::vm::set_cond(
                    &mut w.conditions,
                    "Ready",
                    crate::models::Tristate::False,
                    "MovePending",
                    why,
                );
                self.m.images.put_disk(&w).unwrap();
            }
            MoveNext::Copy => {
                self.copies.entry(id.to_string()).or_insert(Made::Temp);
            }
            MoveNext::LookAgain => {}
        }
    }

    /// A try at removing one of disk `id`'s old copies (S54), at any time:
    /// also while the disk moves on, and long after the move that left it,
    /// as after a crash between the two. It works, or says why not.
    async fn clean(&mut self, rng: &mut Rng, id: &str) -> bool {
        let Ok(d) = self.m.images.get_disk(id) else {
            return false;
        };
        if d.left_behind.is_empty() {
            return false;
        }
        let l = d.left_behind[rng.below(d.left_behind.len() as u64) as usize].clone();
        assert!(!d.lives_at(&l), "seed {}: {d:?}", self.seed);
        let gone = rng.below(3) > 0;
        if gone {
            assert!(
                self.files.get_mut(id).unwrap().remove(&l.datastore),
                "seed {}",
                self.seed
            );
        }
        let to = |l: &LeftBehind| {
            (!gone).then(|| LeftBehind {
                failed: Some("it is away".into()),
                ..l.clone()
            })
        };
        assert!(self.m.change_left_behind(id, &l, to, None).await.unwrap());
        true
    }

    /// Every file of a disk is named by its record: no move leaves one that
    /// nothing names, and none is named that isn't there (S54).
    fn check_files(&self, disks: &[String]) {
        for id in disks.iter().filter(|d| !is_hyperstor(d)) {
            let d = self.m.images.get_disk(id).unwrap();
            let mut named: BTreeSet<String> =
                d.left_behind.iter().map(|l| l.datastore.clone()).collect();
            assert_eq!(named.len(), d.left_behind.len(), "seed {}", self.seed);
            assert!(named.insert(d.datastore.clone()), "seed {}", self.seed);
            assert_eq!(Some(&named), self.files.get(id), "seed {}: {id}", self.seed);
        }
    }

    /// A step of a hyperstor move (S41, D31): hyperstor's own (its
    /// progress, its switch, its end), or the mover's round, which decides
    /// from hyperstor's operation as [`hyperstor_next`] does: it follows the
    /// running one (found by the volume after a restart), starts one when
    /// none runs, forwards its progress, asks its cancel once, and records
    /// its end in one write.
    fn hyperstor_mover(&mut self, rng: &mut Rng, id: &str, d: &Disk, s: &MoveSpec) {
        let seed = self.seed;
        let running = |h: &HsMove| h.op.state == HsState::Running;
        match rng.below(8) {
            // Hyperstor goes on: its progress (MiB), its switch, its end
            // (done, which switches; failed only before the switch).
            0 => {
                if let Some(h) = self.hs.get_mut(id).filter(|h| running(h)) {
                    h.op.done = (h.op.done + rng.below(400) as u32).min(h.op.total);
                }
            }
            1 => {
                if let Some(h) = self.hs.get_mut(id).filter(|h| running(h)) {
                    h.switched = true;
                    self.hs_at.insert(id.to_string(), h.to.clone());
                }
            }
            2 => {
                if let Some(h) = self.hs.get_mut(id).filter(|h| running(h)) {
                    if h.switched || rng.below(2) == 0 {
                        h.switched = true;
                        h.op.state = HsState::Done;
                        self.hs_at.insert(id.to_string(), h.to.clone());
                    } else {
                        h.op.state = HsState::Failed;
                        h.op.message = "pool full".into();
                    }
                }
            }
            // The mover restarts: it knows hyperstor's move no more.
            3 => {
                self.hs_following.remove(id);
            }
            // Its round.
            _ => {
                let following = self.hs_following.contains(id);
                // What it sees: the move it follows, by its id; else the
                // running one of the volume to the destination.
                let seen = self
                    .hs
                    .get(id)
                    .filter(|h| h.to == s.datastore && (following || running(h)))
                    .cloned();
                let in_dest = self.hs_at.get(id) == Some(&s.datastore);
                let op = d.moving.as_ref().and_then(|m| m.operation.clone());
                match hyperstor_next(s, seen.as_ref().map(|h| &h.op), in_dest) {
                    MoveNext::Copy => match seen {
                        Some(h) => {
                            self.hs_following.insert(id.to_string());
                            // The cancel, asked of hyperstor: it stops
                            // before its switch.
                            if s.cancel_asked {
                                let h = self.hs.get_mut(id).unwrap();
                                if !h.switched {
                                    h.op.state = HsState::Cancelled;
                                }
                            } else {
                                let bytes = h.op.bytes(d.size_bytes);
                                if let Some(w) = with_progress(d, s, bytes) {
                                    self.m.images.put_disk(&w).unwrap();
                                }
                            }
                        }
                        None => {
                            // MoveVolume: never a second one running.
                            assert!(
                                !self.hs.get(id).is_some_and(running),
                                "seed {seed}: two hyperstor moves of {id}"
                            );
                            assert!(!s.cancel_asked, "seed {seed}");
                            self.hs_ops += 1;
                            self.hs.insert(
                                id.to_string(),
                                HsMove {
                                    op: HsOperation {
                                        id: format!("hs-{}", self.hs_ops),
                                        state: HsState::Running,
                                        done: 0,
                                        total: 1024,
                                        message: String::new(),
                                    },
                                    to: s.datastore.clone(),
                                    switched: false,
                                },
                            );
                            self.hs_following.insert(id.to_string());
                        }
                    },
                    MoveNext::Moved => {
                        assert_eq!(self.hs_at.get(id), Some(&s.datastore), "seed {seed}");
                        mover_ends(&self.m, id, true);
                        self.hs_following.remove(id);
                        self.ended(op.as_deref(), State::Done);
                    }
                    MoveNext::Cancelled => {
                        let o = self.ops.get(op.as_deref().unwrap()).unwrap().unwrap();
                        assert!(o.spec.cancel.is_some(), "seed {seed}");
                        self.m.end_cancelled_move(d.clone()).unwrap();
                        self.hs_following.remove(id);
                        self.ended(op.as_deref(), State::Cancelled);
                    }
                    MoveNext::Failed(_) => {
                        mover_ends(&self.m, id, false);
                        self.hs_following.remove(id);
                        self.ended(op.as_deref(), State::Failed);
                    }
                    n => panic!("seed {seed}: not a hyperstor move's: {n:?}"),
                }
            }
        }
    }

    /// One of the mover's rounds or writes, among those a move in progress
    /// allows, from its round's own decisions (D26's included); `false`
    /// when the disk doesn't move.
    fn mover(&mut self, rng: &mut Rng, id: &str) -> bool {
        let Ok(d) = self.m.images.get_disk(id) else {
            return false;
        };
        let Some(s) = d.moving.clone() else {
            return false;
        };
        if is_hyperstor(id) {
            self.hyperstor_mover(rng, id, &d, &s);
            return true;
        }
        let copy = self.copies.get(id).copied();
        match rng.below(8) {
            // While it copies, its progress (D27): forwards, or a count
            // that isn't (refused before it is written).
            7 => {
                if copy == Some(Made::Temp) {
                    let written = rng.below(s.bytes + (512 << 20));
                    match crate::controller::disk::with_progress(&d, &s, written) {
                        Some(w) => {
                            assert!(written > s.bytes, "seed {}", self.seed);
                            self.m.images.put_disk(&w).unwrap();
                        }
                        None => assert!(
                            written <= s.bytes || s.cancel_asked || s.operation.is_none(),
                            "seed {}",
                            self.seed
                        ),
                    }
                }
            }
            // A round begins: a cancel asked ends it before it copies,
            // unless the copy is in place; otherwise it copies.
            0 | 1 => {
                let next = before_copy(&s, || Ok(copy == Some(Made::Placed)));
                match next {
                    MoveNext::Copy if copy == Some(Made::Placed) => {
                        self.mover_does(id, &d, MoveNext::Moved)
                    }
                    n => self.mover_does(id, &d, n),
                }
            }
            // The mover restarted: its round writes the disk as it is (a
            // part-made copy stays where it was).
            2 => self.m.images.put_disk(&d).unwrap(),
            // The copy renamed into place.
            3 => {
                if copy == Some(Made::Temp) {
                    self.copies.insert(id.to_string(), Made::Placed);
                }
            }
            // A round's copy returns: in place, or not (waiting for its
            // image, failed, or stopped by a cancel).
            _ => {
                let result = match copy {
                    Some(Made::Placed) => Ok(()),
                    _ if s.cancel_asked => Err(ImageError::Stopped("stopped".into())),
                    _ if rng.below(2) == 0 => Err(ImageError::NotReady(format!(
                        "the image isn't on {} yet",
                        s.datastore
                    ))),
                    _ => Err(ImageError::Io("qemu-img failed".into())),
                };
                let next = after_copy(&d, &s, &result);
                self.mover_does(id, &d, next);
            }
        }
        true
    }

    /// A step of a followed operation, as the runner's task makes it: the
    /// step never writes the disk. A cancel's ask is done, or lost to a
    /// leader change before or after the leader's write.
    async fn step(&mut self, rng: &mut Rng, id: &str, now: u64) {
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
        // Progress never goes back, and never past the total (D27).
        if let Some(o) = self.ops.get(id).unwrap() {
            assert!(
                o.status.done >= k.done && o.status.done <= o.status.total.max(k.done),
                "seed {}: done went back or past the total: {} after {}: {o:?}",
                self.seed,
                o.status.done,
                k.done
            );
            k.done = o.status.done;
        }
        match next {
            Next::Ended(o) => {
                k.ends += 1;
                // A move that failed, or a disk gone, after a cancel was
                // asked ends cancelled (D24); a move that reached its
                // destination never does.
                let want = match k.expect {
                    Some(State::Failed) if o.spec.cancel.is_some() => Some(State::Cancelled),
                    e => e,
                };
                assert_eq!(
                    Some(o.status.state),
                    want,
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
            Next::Act(Act::CancelMove {
                disk: d, operation, ..
            }) => {
                assert_eq!((d.as_str(), operation.as_str()), (disk.as_str(), id));
                match rng.below(4) {
                    // The leader changed before it asked.
                    0 => {}
                    n => {
                        self.m.cancel_move_of(&d, &operation).await.unwrap();
                        // Or after, before it recorded the ask.
                        if n != 1 {
                            acted(&self.ops, id).unwrap();
                        }
                    }
                }
            }
            Next::Act(a) => panic!("seed {}: not a move's: {a:?}", self.seed),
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
                    // Only the leader asks a cancel, of a cancelled one.
                    if s.cancel_asked {
                        let o = self.ops.get(op).unwrap().unwrap();
                        assert!(o.spec.cancel.is_some(), "seed {seed} round {round}");
                    }
                }
                None => {
                    assert_eq!(d.operation, None, "seed {seed} round {round}");
                    // A move that ended left no copy behind.
                    assert_eq!(self.copies.get(id), None, "seed {seed} round {round}");
                    // A hyperstor disk is recorded where hyperstor has its
                    // volume, however its move ended, and hyperstor runs no
                    // move of it.
                    if is_hyperstor(id) {
                        assert_eq!(
                            self.hs_at.get(id),
                            Some(&d.datastore),
                            "seed {seed} round {round}: {id}"
                        );
                        assert!(
                            self.hs
                                .get(id)
                                .is_none_or(|h| h.op.state != HsState::Running),
                            "seed {seed} round {round}: {id}"
                        );
                    }
                }
            }
        }
    }
}

/// Random starts (repeated ones, other datastores), the mover's rounds
/// (copies made and renamed into place, their progress, waiting, restarts,
/// done, failed, cancelled), cancels (asked through the runner, the ask lost to a leader
/// change before or after the leader's write), deletes (refused while it
/// moves), disks gone with their VM while they move, and leader changes,
/// against a model: one running operation per disk; a repeated start
/// answers it and one elsewhere is refused with it; each operation ends
/// exactly once, after its move, as the move ended (done on the
/// destination, also after a cancel; cancelled when its mover cancelled
/// it, and only with the disk where it was; failed otherwise or when the
/// disk went, or cancelled then if a cancel was asked); only the leader
/// asks a move's cancel, and only of a cancelled operation; a move that
/// ended leaves no copy behind; the disk names the running one; the step
/// never writes the disk; an operation's `done` never goes back, nor past
/// its total (D27). Disks `h…` are on hyperstor and move between two of
/// its pools (S41, D31): the model's hyperstor runs each move (progress,
/// switch, end) and the mover decides as its round does
/// ([`hyperstor_next`]), restarts included; such a disk is always
/// recorded where hyperstor has its volume once its move ends, and
/// hyperstor never runs two moves of one volume.
#[tokio::test]
async fn random_moves_against_a_model() {
    const DATASTORES: [&str; 3] = ["local", "ds-b", "ds-c"];
    const HYPERSTOR: [&str; 2] = ["hs-a", "hs-b"];
    let mut seen = BTreeMap::new();
    for seed in 1..=8u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15) | 1);
        let (_d, m) = manager().await;
        let db = m.database();
        let mut disks: Vec<String> = ["d0", "d1", "d2", "h3", "h4"]
            .into_iter()
            .map(String::from)
            .collect();
        let mut next_disk = disks.len();
        let mut run = Run {
            ops: Operations::new(db.clone()),
            m: m.clone(),
            known: BTreeMap::new(),
            following: HashSet::new(),
            copies: BTreeMap::new(),
            hs: BTreeMap::new(),
            hs_at: BTreeMap::new(),
            hs_following: HashSet::new(),
            hs_ops: 0,
            files: BTreeMap::new(),
            seed,
        };
        for d in &disks {
            run.add(d);
        }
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
                    let to: Vec<&str> = if is_hyperstor(&id) {
                        &HYPERSTOR[..]
                    } else {
                        &DATASTORES[..]
                    }
                    .iter()
                    .copied()
                    .filter(|d| *d != cur.datastore)
                    // Where an old copy is still to go, the API refuses.
                    .filter(|d| !cur.left_behind.iter().any(|l| l.datastore == *d))
                    .collect();
                    if to.is_empty() {
                        continue;
                    }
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
                            let n = run.known.len();
                            run.known.insert(
                                a.meta.id.clone(),
                                Known {
                                    disk: id.clone(),
                                    n,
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
                67..=72 => {
                    let id = rng.pick(&disks);
                    if run.clean(&mut rng, &id).await {
                        *seen.entry("an old copy tried".to_string()).or_insert(0) += 1;
                    }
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
                        let n = if is_hyperstor(&id) {
                            format!("h{next_disk}")
                        } else {
                            format!("d{next_disk}")
                        };
                        next_disk += 1;
                        run.add(&n);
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
                        let n = if is_hyperstor(&id) {
                            format!("h{next_disk}")
                        } else {
                            format!("d{next_disk}")
                        };
                        next_disk += 1;
                        run.add(&n);
                        disks.push(n);
                    }
                }
                // A cancel, through `CancelOperation`.
                61..=66 => {
                    let running = run.in_start_order(
                        run.known
                            .iter()
                            .filter(|(_, k)| k.end.is_none())
                            .map(|(id, _)| id.clone()),
                    );
                    if !running.is_empty() {
                        let id = rng.pick(&running);
                        let o = run.ops.cancel(&id, "api:u2", now).unwrap();
                        assert!(o.is_some(), "seed {seed}");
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
                    let f = run.in_start_order(run.following.iter().cloned());
                    let id = rng.pick(&f);
                    run.step(&mut rng, &id, now).await;
                }
                _ => {}
            }
            run.check(&disks, round);
            run.check_files(&disks);
        }
        // Then every move runs out, and every operation follows it to its
        // end.
        for _ in 0..400 {
            let mut busy = false;
            for d in disks.clone() {
                busy |= run.mover(&mut rng, &d);
                busy |= run.clean(&mut rng, &d).await;
            }
            run.check_files(&disks);
            let f = run.in_start_order(run.following.iter().cloned());
            for id in f {
                run.step(&mut rng, &id, now).await;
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
            let o = k.end.as_ref().unwrap();
            let how = match (o.status.state, k.expect.unwrap(), o.spec.cancel.is_some()) {
                (State::Cancelled, State::Cancelled, _) => "cancelled by its mover",
                (State::Done, _, true) => "done after a cancel",
                (s, _, _) => match s {
                    State::Done => "done",
                    State::Failed => "failed",
                    _ => "cancelled after it failed",
                },
            };
            *ends.entry(how).or_insert(0) += 1;
            let kind = if is_hyperstor(&k.disk) {
                "hyperstor "
            } else {
                ""
            };
            *seen.entry(format!("{kind}{how}")).or_insert(0) += 1;
            if k.done > 0 {
                *seen.entry(format!("{kind}with progress")).or_insert(0) += 1;
            }
        }
        eprintln!("seed {seed}: {} operations, ends {ends:?}", run.known.len());
        assert!(ends.len() >= 2, "seed {seed}: two ends seen: {ends:?}");
    }
    for how in [
        "done",
        "failed",
        "cancelled by its mover",
        "done after a cancel",
        "with progress",
        "an old copy tried",
        // A move between hyperstor pools (S41): each of hyperstor's ends.
        "hyperstor done",
        "hyperstor failed",
        "hyperstor cancelled by its mover",
        "hyperstor done after a cancel",
        "hyperstor with progress",
    ] {
        assert!(seen.contains_key(how), "{how} never seen: {seen:?}");
    }
}

impl Run {
    /// A new disk `id`; a hyperstor one's volume in `hs-a`.
    fn add(&mut self, id: &str) {
        new_disk(&self.m, id);
        if is_hyperstor(id) {
            self.hs_at.insert(id.to_string(), "hs-a".into());
        } else {
            self.files
                .insert(id.to_string(), BTreeSet::from(["local".to_string()]));
        }
    }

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
        // Its copies go with the datastore's files of a deleted disk.
        self.copies.remove(id);
        self.files.remove(id);
        // A hyperstor disk's volume goes too (its move, if one ran, with it).
        self.hs.remove(id);
        self.hs_at.remove(id);
        self.hs_following.remove(id);
    }
}

/// The kind as the operations table and the API show it.
#[test]
fn the_kind_reads_as_the_disk() {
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
