//! Long operations (spec/34-operations.md): imperative actions that outlive
//! their request, as `{meta, spec, status}` records in the replicated
//! store's `operations` table (D2), on glidex-commons' `glidex-ops` (D11).
//!
//! The API writes `spec`: a start ([`Operations::begin`], which answers a
//! running operation doing the same work instead of starting a second one,
//! D6) and a cancel ([`Operations::cancel`], D5), as [`Origin::Api`]. The
//! leader's runner ([`runner`]) writes `status`: each kind is a small
//! controller over its record that steps it from what the record says, so
//! a new leader resumes it (D3); retries and the deadline are in the record
//! (D4). Those writes are [`Origin::Operations`].
//!
//! Nothing writes the table, and the API shows no operation, until every
//! server has [`OPERATIONS_FEATURE_LEVEL`] (D15): a member of the release
//! before can't read a write set naming the table or the runner's origin.
//!
//! How they go, for those who watch the cluster, is [`summary`] (D13).
//!
//! The kinds: `migrate` (OP2, [`migrate`]), which follows a live
//! migration's record on the VM (D19); `move-disk` (OP3, [`move_disk`]),
//! which follows a disk's `moving` (D24); and `sleep`, which only steps and
//! waits, when the `test-kinds` feature is on (D16), for tests.

pub mod migrate;
pub mod move_disk;
pub mod runner;
pub mod summary;

use crate::authz::{Ent, EntitySet};
use crate::store::{Db, Glidex, Origin, StoreError, TableId};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

pub use glidex_ops::State;

/// The feature level every server needs before operations are written
/// (spec/14-clustering.md §6.6, spec/34-operations.md D15).
pub const OPERATIONS_FEATURE_LEVEL: u32 = 3;

/// The feature level a migration's source and target need before its
/// record and its VM name an operation (spec/34-operations.md D20): a node
/// of a lower level doesn't know those fields, drops them when it writes
/// its steps, and the leader, which compares the record whole, refuses
/// them. Level 3 (the operations table) came out before them.
pub const MIGRATE_OPERATION_FEATURE_LEVEL: u32 = 4;

/// The feature level a disk move's mover needs before the move and its disk
/// name an operation (spec/34-operations.md D30): the mover writes the disk
/// while it moves it, and one of a lower level would drop `moving.operation`
/// and the disk's `operation`, which the leader would refuse.
pub const MOVE_OPERATION_FEATURE_LEVEL: u32 = 5;

/// Finished operations are kept a week, then pruned by the leader (D2).
pub const KEEP: Duration = Duration::from_secs(7 * 86_400);

/// What an operation's target belongs to, for visibility and Cedar (§3):
/// none for the cluster's own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
}

/// What an operation does, with what it needs to run again (`spec.request`
/// of §3): one variant per kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Work {
    /// No kind: never stored, and never read (a row of a kind this build
    /// doesn't know doesn't decode, and is left out). It keeps the type
    /// inhabited in a build with no kinds, which OP1's release is.
    #[serde(skip)]
    #[doc(hidden)]
    None,
    /// A live migration of VM `vm` (spec/32-live-migration.md), to `node`
    /// (an id) or where the scheduler finds room, with the longest pause
    /// at the switch: `POST /vms/{id}/migrate`'s request. Its step follows
    /// the VM's `status.migration` (D19).
    Migrate {
        vm: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        downtime_ms: Option<u32>,
    },
    /// A move of disk `disk` to datastore `datastore` (an id), by the node
    /// a node-local destination is on, `node`, flattened or not:
    /// `POST /disks/{id}/move`'s request (spec/24-storage.md §8.3). Its step
    /// follows the disk's `moving` (D24).
    MoveDisk {
        disk: String,
        datastore: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        flatten: bool,
    },
    /// Test only (D16): `steps` steps, `ms` apart. The first `fail` tries
    /// fail (retried with backoff, D4).
    #[cfg(feature = "test-kinds")]
    Sleep { ms: u64, steps: u32, fail: u32 },
}

/// How a kind takes a cancel (D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnCancel {
    /// The runner ends it `cancelled` at its next step, after undoing what
    /// the kind can.
    Undo,
    /// The runner asks the work it follows to stop, once, and follows it
    /// on to its own end, which says how it ended: a migration past its
    /// point of no return finishes, and its operation ends `done` (D21).
    Follow,
}

/// The target of an operation on VM `id`, as the API and the audit name it
/// (`vm:<id>`, the target of the VM's own requests' audit lines).
pub fn vm_target(id: &str) -> String {
    format!("vm:{id}")
}

/// The target of an operation on disk `id` (`disk:<id>`, the target of the
/// disk's own requests' audit lines).
pub fn disk_target(id: &str) -> String {
    format!("disk:{id}")
}

impl Work {
    /// The kind's name, as the API shows it.
    pub fn kind(&self) -> &'static str {
        match *self {
            Work::None => "none",
            Work::Migrate { .. } => "migrate",
            Work::MoveDisk { .. } => "move-disk",
            #[cfg(feature = "test-kinds")]
            Work::Sleep { .. } => "sleep",
        }
    }

    /// The unit of `status.done` and `status.total`.
    pub fn unit(&self) -> &'static str {
        match *self {
            Work::None => "",
            // The memory sent, against the VM's (O8).
            Work::Migrate { .. } => "bytes",
            // The bytes written to the destination, against the disk's
            // estimated size (D27).
            Work::MoveDisk { .. } => "bytes",
            #[cfg(feature = "test-kinds")]
            Work::Sleep { .. } => "steps",
        }
    }

    /// The controller that runs it: the audit's `system:<controller>` (D9).
    pub fn controller(&self) -> &'static str {
        match *self {
            Work::Migrate { .. } => "migration",
            Work::MoveDisk { .. } => "disk-move",
            _ => self.kind(),
        }
    }

    /// The Cedar action that starts it, which cancelling it needs too, and
    /// under which a cancel and the end are audited (§5, D17). The test
    /// kind's is a cluster administrator's (`snapshotCluster`).
    pub fn start_action(&self) -> &'static str {
        match *self {
            Work::None => "snapshotCluster",
            Work::Migrate { .. } => "migrateVm",
            Work::MoveDisk { .. } => "moveDisk",
            #[cfg(feature = "test-kinds")]
            Work::Sleep { .. } => "snapshotCluster",
        }
    }

    /// The action, entity and entities that reading its target, which
    /// belongs to `scope`, takes: seeing the operation takes the same (§5,
    /// D17).
    pub fn read_on(&self, scope: &Scope) -> (&'static str, Ent, EntitySet) {
        match self {
            Work::None => ("readCluster", Ent::Cluster, EntitySet::new()),
            Work::Migrate { vm, .. } => {
                let e = Ent::Vm(vm.clone());
                let mut es = EntitySet::new();
                if let Some(p) = &scope.project {
                    es.in_project(e.clone(), p);
                }
                ("readVm", e, es)
            }
            Work::MoveDisk { disk, .. } => {
                let e = Ent::Disk(disk.clone());
                let mut es = EntitySet::new();
                if let Some(p) = &scope.project {
                    es.in_project(e.clone(), p);
                }
                ("readDisk", e, es)
            }
            #[cfg(feature = "test-kinds")]
            Work::Sleep { .. } => ("readCluster", Ent::Cluster, EntitySet::new()),
        }
    }

    /// Where the start action is checked: the target's entity.
    pub fn target_entity(&self, scope: &Scope) -> (Ent, EntitySet) {
        let (_, e, es) = self.read_on(scope);
        (e, es)
    }

    /// How long it may run when its start names no deadline (D4). A
    /// migration has none of its own: its record's time limits end it
    /// (O7). Nor has a move: the mover's copy ends it, and a move waiting
    /// for its image (`MovePending`) gets its own limit (O10).
    pub fn default_deadline(&self) -> Option<Duration> {
        match *self {
            Work::None | Work::Migrate { .. } | Work::MoveDisk { .. } => None,
            #[cfg(feature = "test-kinds")]
            Work::Sleep { .. } => Some(Duration::from_secs(600)),
        }
    }

    /// How it takes a cancel (D5, D21).
    pub fn on_cancel(&self) -> OnCancel {
        match *self {
            Work::Migrate { .. } | Work::MoveDisk { .. } => OnCancel::Follow,
            _ => OnCancel::Undo,
        }
    }

    /// Whether `CancelOperation` takes it. A disk move can't be cancelled
    /// yet: the mover's undo (D26) isn't built, and a cancel that ended the
    /// operation while its copy went on would be a lie. So it is refused,
    /// and the move runs to its end.
    pub fn cancellable(&self) -> bool {
        !matches!(self, Work::MoveDisk { .. })
    }
}

impl glidex_ops::Work for Work {
    fn kind(&self) -> &'static str {
        Work::kind(self)
    }

    /// A migration of the same VM is the same work, wherever it goes (D6):
    /// one runs per VM. Whether a start answers it or `409` is the
    /// start's to say, from the node it names (D20).
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Work::Migrate { vm: a, .. }, Work::Migrate { vm: b, .. }) => a == b,
            // One move runs per disk; the start says whether another
            // answers it (the same destination) or `409` (D25).
            (Work::MoveDisk { disk: a, .. }, Work::MoveDisk { disk: b, .. }) => a == b,
            _ => self == other,
        }
    }
}

/// Operation `op`'s row, as `glidex-ops` writes it (glidex reads and writes
/// rows in its own shape only): for a start that records the operation in
/// the same write as its target ([`crate::store::Commit::begin_operation`]).
pub fn row(op: &Op) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(op)
}

/// One operation.
pub type Op = glidex_ops::Op<Work, Scope>;

/// A store error: `NotLeader` on a member that doesn't lead.
pub type Error = glidex_ops::Error;

/// Whether `e` says this member can't write (it doesn't lead).
pub fn not_leader(e: &Error) -> bool {
    matches!(e, Error::Store(StoreError::NotLeader { .. }))
}

/// A new operation id: 16 hex digits (§3).
pub fn new_id() -> String {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("system randomness");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A new running operation of `work` on `target`, started by `created_by`
/// at Unix ms `now`, with `deadline` (else its kind's, D4): the start path
/// of every kind (§4), recorded by [`Operations::begin`] or in the same
/// write as its target's link ([`crate::store::Commit::begin_operation`]).
pub fn new_op(
    work: Work,
    target: String,
    created_by: String,
    scope: Scope,
    deadline: Option<Duration>,
    now: u64,
) -> Op {
    let deadline = deadline.or_else(|| work.default_deadline());
    let mut op = Op::new(new_id(), work, target, created_by, scope, now);
    op.spec.deadline_ms = deadline.map(|d| now.saturating_add(d.as_millis() as u64));
    op
}

/// The operations table. The API's writes and the runner's go through the
/// same rows with their own origin each.
pub struct Operations {
    db: Arc<Db>,
    api: glidex_ops::Ops<Glidex, Work, Scope>,
    runner: glidex_ops::Ops<Glidex, Work, Scope>,
    /// Wakes the runner: a start or a cancel to act on now.
    wake: tokio::sync::Notify,
}

impl Operations {
    pub fn new(db: Arc<Db>) -> Operations {
        Operations {
            db: db.clone(),
            api: glidex_ops::Ops::replicated(db.clone(), TableId::Operations, Origin::Api),
            runner: glidex_ops::Ops::replicated(db, TableId::Operations, Origin::Operations),
            wake: tokio::sync::Notify::new(),
        }
    }

    pub fn get(&self, id: &str) -> Result<Option<Op>, Error> {
        self.api.get(id)
    }

    /// VM `id` as the store has it now: what a `migrate` step follows,
    /// read after the operation's record, so never older than it.
    pub fn vm(&self, id: &str) -> Result<Option<crate::models::Vm>, Error> {
        Ok(crate::store::stored_vm(&self.db, id)?)
    }

    /// Disk `id` as the store has it now (`None`: deleted), with the message
    /// of the last `MoveFailed` event at or after Unix ms `since`, read in
    /// one transaction after the operation's record: what a `move-disk`
    /// step follows (the mover clears `moving` and adds the event in one
    /// write).
    pub fn disk_and_failure(
        &self,
        id: &str,
        since_ms: u64,
    ) -> Result<(Option<crate::images::Disk>, Option<String>), Error> {
        Ok(crate::store::stored_disk_and_failure(
            &self.db, id, since_ms,
        )?)
    }

    /// Datastore `id`'s name, for an operation's messages; `None` if it
    /// isn't known.
    pub fn datastore_name(&self, id: &str) -> Option<String> {
        crate::datastore::record::find(&self.db, id)
            .ok()
            .flatten()
            .map(|d| d.name)
            .filter(|n| !n.is_empty())
    }

    /// Node `id`'s name, for an operation's messages; `None` if it isn't
    /// known (or can't be read: the message then names the id).
    pub fn node_name(&self, id: &str) -> Option<String> {
        crate::node::NodeStore::new(self.db.clone())
            .get(id)
            .ok()
            .flatten()
            .map(|n| n.spec.name)
            .filter(|n| !n.is_empty())
    }

    /// Every operation kept, newest first.
    pub fn list(&self) -> Result<Vec<Op>, Error> {
        self.api.list()
    }

    /// The running ones: what the leader follows.
    pub fn running(&self) -> Result<Vec<Op>, Error> {
        self.api.running()
    }

    /// The running operation on `target`, if any: what an action that
    /// conflicts with it answers `409` with (D7).
    pub fn running_on(&self, target: &str) -> Result<Option<Op>, Error> {
        Ok(self
            .running()?
            .into_iter()
            .find(|o| o.spec.target == target))
    }

    /// Records `op`, unless a running operation does the same work: that
    /// one, and `false` (D6). One transaction. The API's.
    pub fn begin(&self, op: &Op) -> Result<(Op, bool), Error> {
        let r = self.api.begin(op)?;
        if r.1 {
            self.wake.notify_one();
        }
        Ok(r)
    }

    /// Asks running operation `id` to stop (D5); its runner ends it. Its
    /// new self; `None` if there is none. The API's.
    pub fn cancel(&self, id: &str, by: &str, now_ms: u64) -> Result<Option<Op>, Error> {
        let r = self.api.cancel(id, by, now_ms)?;
        self.wake.notify_one();
        Ok(r)
    }

    /// Changes `id` with `f` in one transaction. The runner's.
    pub fn update(&self, id: &str, f: impl FnOnce(&mut Op)) -> Result<Option<Op>, Error> {
        self.runner.update(id, f)
    }

    /// Removes operations finished more than [`KEEP`] ago. The leader's.
    pub fn prune(&self, now_ms: u64) -> Result<usize, Error> {
        self.runner.prune(KEEP, now_ms)
    }

    /// Wakes the runner now.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    pub(crate) async fn woken(&self) {
        self.wake.notified().await
    }
}

#[cfg(all(test, feature = "test-kinds"))]
mod tests;

#[cfg(test)]
mod migrate_tests;

#[cfg(test)]
mod move_disk_tests;
