//! The `Checkpoint` record (spec/33-agent-sandboxes.md §5.1, SB1 task 4),
//! in the replicated store.
//!
//! A checkpoint is asked for through the API (`pending`, on the VM's
//! node). That node takes it: pause, Cloud Hypervisor snapshot into its own
//! directory, hyperstor snapshot group of the VM's volumes, resume
//! (`taking`, then `ready` or `failed`). Deleting asks for it
//! (`deletion_requested_at`); the node removes the directory and the
//! group, then the record. A checkpoint is authorized on its VM (D20).

use crate::store::{Db, Origin, StoreError, TableId};
use redb::ReadableTable;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The feature level a node needs to keep checkpoints (spec/14-clustering.md
/// §6.6): the cluster's level must reach it before any is made, and an
/// agent below it is sent none.
pub const CHECKPOINT_FEATURE_LEVEL: u32 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointPhase {
    /// Asked for; its node hasn't started.
    Pending,
    /// Its node is pausing, snapshotting or resuming the VM.
    Taking,
    Ready,
    /// Not taken: `message` says why. The VM was resumed.
    Failed,
}

/// How far a checkpoint's disks agree with its memory
/// (spec/33-agent-sandboxes.md D2, D29).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Consistency {
    /// As after a power cut: the guest's agent didn't freeze its
    /// filesystems (none, or no answer within 5 s).
    Crash,
    /// The guest's agent flushed and froze its filesystems first.
    Filesystem,
}

impl Consistency {
    pub fn as_str(self) -> &'static str {
        match self {
            Consistency::Crash => "crash",
            Consistency::Filesystem => "filesystem",
        }
    }
}

/// One of the VM's disks as the checkpoint holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointDisk {
    pub disk: String,
    /// Its hyperstor volume, and the epoch of its snapshot in the group.
    pub volume: String,
    pub epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: String,
    pub vm: String,
    /// The VM's project, for listing and authorizing (D20).
    pub project: String,
    /// The node that runs the VM and holds the memory file (D15).
    pub node: String,
    pub phase: CheckpointPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The hyperstor snapshot group, once taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disks: Vec<CheckpointDisk>,
    /// How long the VM was paused for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_ms: Option<u64>,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletion_requested_at: Option<u64>,
    /// The disks its forks were made with, clones of its snapshots
    /// (spec/33-agent-sandboxes.md D24): deleted with their forks, they
    /// wait in hyperstor's trash, and are purged from it when the
    /// checkpoint goes, whose snapshots they hold.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fork_disks: Vec<String>,
    /// Its VM's guest agent was asking when it was taken
    /// (spec/33-agent-sandboxes.md D27, D28): its forks run the post-fork
    /// hook. Written by its node.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guest_agent: bool,
    /// Whether its VM's filesystems were frozen for it (D29). Written by
    /// its node as it takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consistency: Option<Consistency>,
    /// The longest its forks' tokens from `glidex-metad` live, in seconds
    /// (D30), as asked for when it was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_ttl: Option<u64>,
}

impl Checkpoint {
    pub fn new(id: String, vm: String, project: String, node: String, now: u64) -> Self {
        Checkpoint {
            id,
            vm,
            project,
            node,
            phase: CheckpointPhase::Pending,
            message: None,
            group: None,
            disks: Vec::new(),
            stall_ms: None,
            created_at: now,
            taken_at: None,
            deletion_requested_at: None,
            fork_disks: Vec::new(),
            guest_agent: false,
            consistency: None,
            token_ttl: None,
        }
    }

    /// What only its node writes: everything but the request's own fields
    /// (`id`, `vm`, `project`, `node`, `created_at`,
    /// `deletion_requested_at`, `fork_disks`, `token_ttl`).
    pub fn same_request(&self, other: &Checkpoint) -> bool {
        self.id == other.id
            && self.vm == other.vm
            && self.project == other.project
            && self.node == other.node
            && self.created_at == other.created_at
            && self.deletion_requested_at == other.deletion_requested_at
            && self.fork_disks == other.fork_disks
            && self.token_ttl == other.token_ttl
    }
}

/// A failed read or write of the checkpoints table.
#[derive(Debug, thiserror::Error)]
#[error("checkpoints: {0}")]
pub struct CheckpointError(pub String);

macro_rules! storage_from {
    ($($t:ty),*) => {$(impl From<$t> for CheckpointError {
        fn from(e: $t) -> Self { CheckpointError(e.to_string()) }
    })*};
}
storage_from!(
    StoreError,
    serde_json::Error,
    redb::TableError,
    redb::StorageError,
    redb::TransactionError,
    redb::CommitError
);

/// Where a node keeps its checkpoints' files: beside its database, which
/// glidex's VM units may write (§0, finding 10).
pub fn dir_of(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("checkpoints").join(id)
}

/// Where a fork's restore directory is written (D18): beside the
/// checkpoints, on the same filesystem, so the memory file is linked.
pub fn fork_dir_of(data_dir: &Path, fork_vm: &str) -> PathBuf {
    data_dir.join("checkpoints").join("forks").join(fork_vm)
}

pub fn list(db: &Db) -> Result<Vec<Checkpoint>, CheckpointError> {
    let tx = db.begin_read()?;
    let t = tx.open_table(TableId::Checkpoints.definition())?;
    let mut out = Vec::new();
    for r in t.iter()? {
        let (_, v) = r?;
        out.push(serde_json::from_slice(v.value())?);
    }
    Ok(out)
}

pub fn find(db: &Db, id: &str) -> Result<Option<Checkpoint>, CheckpointError> {
    Ok(list(db)?.into_iter().find(|c| c.id == id))
}

pub fn of_vm(db: &Db, vm: &str) -> Result<Vec<Checkpoint>, CheckpointError> {
    let mut v: Vec<Checkpoint> = list(db)?.into_iter().filter(|c| c.vm == vm).collect();
    v.sort_by_key(|c| c.created_at);
    Ok(v)
}

/// A new checkpoint, asked for through the API.
pub fn create(db: &Db, c: &Checkpoint) -> Result<(), CheckpointError> {
    db.write(Origin::Api, |tx| -> Result<(), CheckpointError> {
        tx.open_table(TableId::Checkpoints.definition())?
            .insert(c.id.as_str(), serde_json::to_vec(c)?.as_slice())?;
        Ok(())
    })
}

/// Its node's progress: the request's fields are kept as stored, so a
/// deletion asked for meanwhile stands.
pub fn put_status(db: &Db, c: &Checkpoint) -> Result<(), CheckpointError> {
    db.write(Origin::Controller, |tx| -> Result<(), CheckpointError> {
        let mut t = tx.open_table(TableId::Checkpoints.definition())?;
        let stored: Option<Checkpoint> = match t.get(c.id.as_str())? {
            Some(v) => Some(serde_json::from_slice(v.value())?),
            None => None,
        };
        // Gone meanwhile: nothing to report on.
        let Some(stored) = stored else { return Ok(()) };
        let mut next = c.clone();
        next.deletion_requested_at = stored.deletion_requested_at;
        next.fork_disks = stored.fork_disks;
        t.insert(c.id.as_str(), serde_json::to_vec(&next)?.as_slice())?;
        Ok(())
    })
}

/// Ask for `id`'s deletion; its node finishes it.
pub fn request_delete(db: &Db, id: &str, now: u64) -> Result<Option<Checkpoint>, CheckpointError> {
    db.write(
        Origin::Api,
        |tx| -> Result<Option<Checkpoint>, CheckpointError> {
            let mut t = tx.open_table(TableId::Checkpoints.definition())?;
            let stored: Option<Checkpoint> = match t.get(id)? {
                Some(v) => Some(serde_json::from_slice(v.value())?),
                None => None,
            };
            let Some(mut c) = stored else { return Ok(None) };
            if c.deletion_requested_at.is_none() {
                c.deletion_requested_at = Some(now);
                t.insert(id, serde_json::to_vec(&c)?.as_slice())?;
            }
            Ok(Some(c))
        },
    )
}

/// Record `disks`, a fork's clones of `id`'s snapshots (D24).
pub fn add_fork_disks(db: &Db, id: &str, disks: &[String]) -> Result<(), CheckpointError> {
    db.write(Origin::Api, |tx| -> Result<(), CheckpointError> {
        let mut t = tx.open_table(TableId::Checkpoints.definition())?;
        let stored: Option<Checkpoint> = match t.get(id)? {
            Some(v) => Some(serde_json::from_slice(v.value())?),
            None => None,
        };
        let Some(mut c) = stored else { return Ok(()) };
        let before = c.fork_disks.len();
        for d in disks {
            if !c.fork_disks.contains(d) {
                c.fork_disks.push(d.clone());
            }
        }
        if c.fork_disks.len() != before {
            t.insert(id, serde_json::to_vec(&c)?.as_slice())?;
        }
        Ok(())
    })
}

/// Remove `id`'s record, once its node has removed its files and group.
pub fn remove(db: &Db, id: &str) -> Result<(), CheckpointError> {
    db.write(Origin::Controller, |tx| -> Result<(), CheckpointError> {
        tx.open_table(TableId::Checkpoints.definition())?
            .remove(id)?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("glidex.db")).unwrap();
        (dir, db)
    }

    /// Asked for through the API, taken by its node; a deletion asked for
    /// while the node was writing its progress isn't lost; removed at the
    /// end.
    #[test]
    fn a_checkpoints_progress_keeps_its_fork_disks() {
        let (_d, db) = db();
        let c = Checkpoint::new("c1".into(), "v1".into(), "p1".into(), "n1".into(), 10);
        create(&db, &c).unwrap();
        add_fork_disks(&db, "c1", &["d1".into(), "d2".into()]).unwrap();
        add_fork_disks(&db, "c1", &["d2".into(), "d3".into()]).unwrap();
        // The node's progress, from its copy before the forks.
        let mut progress = c.clone();
        progress.phase = CheckpointPhase::Ready;
        put_status(&db, &progress).unwrap();
        let now = find(&db, "c1").unwrap().unwrap();
        assert_eq!(now.phase, CheckpointPhase::Ready);
        assert_eq!(now.fork_disks, ["d1", "d2", "d3"]);
        assert!(!now.same_request(&progress), "a node can't drop them");
    }

    #[test]
    fn a_checkpoints_progress_keeps_a_deletion_asked_for_meanwhile() {
        let (_d, db) = db();
        assert!(list(&db).unwrap().is_empty());
        let c = Checkpoint::new("c1".into(), "vm1".into(), "p1".into(), "n1".into(), 10);
        create(&db, &c).unwrap();
        assert_eq!(of_vm(&db, "vm1").unwrap(), vec![c.clone()]);
        assert!(of_vm(&db, "vm2").unwrap().is_empty());

        let asked = request_delete(&db, "c1", 20).unwrap().unwrap();
        assert_eq!(asked.deletion_requested_at, Some(20));
        // The node's progress, written from what it read before.
        let mut taken = c.clone();
        taken.phase = CheckpointPhase::Ready;
        taken.group = Some("g1".into());
        put_status(&db, &taken).unwrap();
        let now = find(&db, "c1").unwrap().unwrap();
        assert_eq!(now.phase, CheckpointPhase::Ready);
        assert_eq!(now.deletion_requested_at, Some(20));
        assert!(now.same_request(&asked));
        // Asking twice keeps the first time.
        assert_eq!(
            request_delete(&db, "c1", 30)
                .unwrap()
                .unwrap()
                .deletion_requested_at,
            Some(20)
        );
        remove(&db, "c1").unwrap();
        assert!(find(&db, "c1").unwrap().is_none());
        assert!(request_delete(&db, "c1", 40).unwrap().is_none());
        // Progress on a removed checkpoint writes nothing.
        put_status(&db, &taken).unwrap();
        assert!(find(&db, "c1").unwrap().is_none());
    }

    #[test]
    fn a_checkpoints_files_are_beside_the_database() {
        assert_eq!(
            dir_of(Path::new("/var/lib/glidex-control-plane/.glidex"), "c1"),
            Path::new("/var/lib/glidex-control-plane/.glidex/checkpoints/c1")
        );
    }
}
