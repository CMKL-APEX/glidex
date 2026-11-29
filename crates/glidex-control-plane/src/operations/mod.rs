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
//! OP1 has no real kinds. The `sleep` kind, which only steps and waits,
//! exists when the `test-kinds` feature is on (D16), for tests.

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
    /// Test only (D16): `steps` steps, `ms` apart. The first `fail` tries
    /// fail (retried with backoff, D4).
    #[cfg(feature = "test-kinds")]
    Sleep { ms: u64, steps: u32, fail: u32 },
}

impl Work {
    /// The kind's name, as the API shows it.
    pub fn kind(&self) -> &'static str {
        match *self {
            Work::None => "none",
            #[cfg(feature = "test-kinds")]
            Work::Sleep { .. } => "sleep",
        }
    }

    /// The unit of `status.done` and `status.total`.
    pub fn unit(&self) -> &'static str {
        match *self {
            Work::None => "",
            #[cfg(feature = "test-kinds")]
            Work::Sleep { .. } => "steps",
        }
    }

    /// The controller that runs it: the audit's `system:<controller>` (D9).
    pub fn controller(&self) -> &'static str {
        self.kind()
    }

    /// The Cedar action that starts it, which cancelling it needs too, and
    /// under which a cancel and the end are audited (§5, D17). The test
    /// kind's is a cluster administrator's (`snapshotCluster`).
    pub fn start_action(&self) -> &'static str {
        match *self {
            Work::None => "snapshotCluster",
            #[cfg(feature = "test-kinds")]
            Work::Sleep { .. } => "snapshotCluster",
        }
    }

    /// The action, entity and entities that reading its target takes:
    /// seeing the operation takes the same (§5, D17).
    pub fn read_on(&self) -> (&'static str, Ent, EntitySet) {
        match *self {
            Work::None => ("readCluster", Ent::Cluster, EntitySet::new()),
            #[cfg(feature = "test-kinds")]
            Work::Sleep { .. } => ("readCluster", Ent::Cluster, EntitySet::new()),
        }
    }

    /// Where the start action is checked: the target's entity.
    pub fn target_entity(&self) -> (Ent, EntitySet) {
        let (_, e, es) = self.read_on();
        (e, es)
    }

    /// How long it may run when its start names no deadline (D4).
    pub fn default_deadline(&self) -> Option<Duration> {
        match *self {
            Work::None => None,
            #[cfg(feature = "test-kinds")]
            Work::Sleep { .. } => Some(Duration::from_secs(600)),
        }
    }
}

impl glidex_ops::Work for Work {
    fn kind(&self) -> &'static str {
        Work::kind(self)
    }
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

/// The operations table. The API's writes and the runner's go through the
/// same rows with their own origin each.
pub struct Operations {
    api: glidex_ops::Ops<Glidex, Work, Scope>,
    runner: glidex_ops::Ops<Glidex, Work, Scope>,
    /// Wakes the runner: a start or a cancel to act on now.
    wake: tokio::sync::Notify,
}

impl Operations {
    pub fn new(db: Arc<Db>) -> Operations {
        Operations {
            api: glidex_ops::Ops::replicated(db.clone(), TableId::Operations, Origin::Api),
            runner: glidex_ops::Ops::replicated(db, TableId::Operations, Origin::Operations),
            wake: tokio::sync::Notify::new(),
        }
    }

    pub fn get(&self, id: &str) -> Result<Option<Op>, Error> {
        self.api.get(id)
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
