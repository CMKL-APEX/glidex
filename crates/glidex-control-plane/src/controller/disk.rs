//! The disk controller (spec/12-reconciliation.md §10.1): makes pending
//! disks once their image is ready, applies resizes and extend-root
//! requests while no instance has the disk open, notices missing files,
//! clears an on-boot root grow once the guest ran it, and finishes
//! deletions.

use crate::controller::queue::Key;
use crate::controller::vm::set_cond;
use crate::images::{Disk, DiskOrigin, DiskPhase, ImageError, ImageStatus, LeftBehind};
use crate::models::Tristate;
use crate::state::{VmManager, VmManagerError};
use crate::store::{Commit, Event, EventKind, event_key};
use std::time::Duration;

pub(super) type Next = Result<Option<Duration>, VmManagerError>;

/// A disk that can't be made yet is tried again after this, then twice as
/// long each time, up to [`NOT_READY_MAX`].
const NOT_READY_FIRST: Duration = Duration::from_secs(3);
const NOT_READY_MAX: Duration = Duration::from_secs(60);

/// A deleted disk whose storage can't be removed is tried again after
/// this, then twice as long each time, up to [`DELETE_RETRY_MAX`]
/// (spec/24-storage.md S42).
const DELETE_RETRY_FIRST: Duration = Duration::from_secs(5);
const DELETE_RETRY_MAX: Duration = Duration::from_secs(300);

/// How long a deleted disk waits for its moves' old copies to be removed
/// (spec/24-storage.md S54) before it says so, in seconds.
const LEFT_BEHIND_GRACE_SECS: u64 = 10;

/// How often the leader looks at who removes an old copy (S54).
const LEFT_BEHIND_LOOK: Duration = Duration::from_secs(30);

/// The `Ready` condition's reason on a deleted disk whose storage couldn't
/// be removed (spec/24-storage.md S42).
pub(crate) const DELETE_FAILED: &str = "DeleteFailed";

/// Whether `d`'s storage couldn't be removed when it was last tried.
pub(crate) fn delete_failed(d: &Disk) -> bool {
    d.deletion_requested_at.is_some()
        && d.conditions
            .iter()
            .any(|c| c.kind == "Ready" && c.reason == DELETE_FAILED)
}

/// How often a mover looks for a cancel of the move it copies, and at its
/// copy's progress.
const CANCEL_LOOK: Duration = Duration::from_millis(500);

/// How often, at most, a mover records its copy's progress in
/// `moving.bytes` (spec/34-operations.md D27).
pub(crate) const PROGRESS_EVERY: Duration = Duration::from_secs(2);

/// How long a move may wait (`MovePending`: its image isn't on the
/// destination yet, or the volume is held) before it fails
/// (spec/34-operations.md O10), in seconds, counted from when it began to
/// wait (the condition's `last_transition_at`).
pub(crate) const MOVE_PENDING_LIMIT_SECS: u64 = 3600;

/// What a mover's round does next with its move (spec/24-storage.md §8.3;
/// a cancel, spec/34-operations.md D26).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MoveNext {
    /// Copy (or find the copy in place, and record it).
    Copy,
    /// Record the disk on its destination: the copy is in place, which is
    /// the point of no return, cancelled or not.
    Moved,
    /// End the move, the disk where it was: cancelled before the copy was
    /// in place.
    Cancelled,
    /// Wait (its image isn't on the destination yet, or the volume is
    /// held), with why: `MovePending`.
    Pending(String),
    /// End the move, the disk where it was: the copy failed for good.
    Failed(String),
    /// Look again soon: the move changed meanwhile, or where the copy is
    /// can't be told now.
    LookAgain,
}

/// Before a round copies: a cancel asked ends the move, unless the copy is
/// in place on the destination already (`placed`; a mover that restarted
/// after the rename), and then the move finishes.
pub(crate) fn before_copy(
    spec: &crate::images::MoveSpec,
    placed: impl FnOnce() -> Result<bool, ImageError>,
) -> MoveNext {
    if !spec.cancel_asked {
        return MoveNext::Copy;
    }
    match placed() {
        Ok(true) => MoveNext::Copy,
        Ok(false) => MoveNext::Cancelled,
        Err(_) => MoveNext::LookAgain,
    }
}

/// After a round's copy, from the disk as it is now (`latest`), the move
/// the round began with, and the copy's result (an error when a cancel
/// stopped it): a copy in place is recorded, cancelled or not; a cancel
/// asked meanwhile ends the move otherwise.
pub(crate) fn after_copy(
    latest: &Disk,
    began: &crate::images::MoveSpec,
    copy: &Result<(), ImageError>,
) -> MoveNext {
    let Some(now) = latest.moving.as_ref().filter(|m| m.same_move(began)) else {
        return MoveNext::LookAgain;
    };
    match copy {
        Ok(()) => MoveNext::Moved,
        Err(_) if now.cancel_asked => MoveNext::Cancelled,
        Err(e @ (ImageError::NotReady(_) | ImageError::Busy(_))) => {
            MoveNext::Pending(e.to_string())
        }
        Err(e) => MoveNext::Failed(e.to_string()),
    }
}

/// The disk to write for the progress of a copy that has written `written`
/// bytes (spec/34-operations.md D27), from the disk as it is now
/// (`latest`) and the move the round began with: `moving.bytes` set, and
/// `MovePending` dropped (the copy is under way). `None` when there is
/// nothing to write: the move ended or changed, it has no operation (a
/// mover below feature level 5 never writes it, D30), a cancel was asked
/// (the copy stops), or it would not go forwards.
pub(crate) fn with_progress(
    latest: &Disk,
    began: &crate::images::MoveSpec,
    written: u64,
) -> Option<Disk> {
    let m = latest.moving.as_ref().filter(|m| m.same_move(began))?;
    if m.operation.is_none() || m.cancel_asked || written <= m.bytes {
        return None;
    }
    let mut w = latest.clone();
    if let Some(m) = w.moving.as_mut() {
        m.bytes = written;
    }
    w.conditions
        .retain(|c| !(c.kind == "Ready" && c.reason == "MovePending"));
    Some(w)
}

/// How often the mover of a move between two hyperstor pools looks at
/// hyperstor's operation (spec/24-storage.md S41).
const HYPERSTOR_LOOK: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(2)
};

/// What the mover of a move between two pools of one hyperstor cluster
/// does next (spec/24-storage.md S41, spec/34-operations.md D31), from the
/// move as the disk has it, hyperstor's operation (`None`: hyperstor runs
/// none for it), and whether the volume is in the destination pool now:
/// - running: follow it (`Copy`);
/// - done, or the volume in the destination however hyperstor's operation
///   ended (a cancel or a failure after the switch): `Moved`;
/// - cancelled, as asked: `Cancelled`; cancelled in hyperstor without a
///   cancel asked here, or failed: `Failed`, with hyperstor's message;
/// - none: `Cancelled` once a cancel is asked (nothing runs), else `Copy`,
///   which starts it. A mover that restarted after hyperstor's operation
///   ended this way starts it again: hyperstor refuses it again, or moves
///   it (the round keeps no id, D31).
pub(crate) fn hyperstor_next(
    spec: &crate::images::MoveSpec,
    op: Option<&crate::datastore::hyperstor::HsOperation>,
    in_dest: bool,
) -> MoveNext {
    use crate::datastore::hyperstor::HsState;
    match op {
        Some(o) if o.state == HsState::Running => MoveNext::Copy,
        Some(o) if o.state == HsState::Done => MoveNext::Moved,
        _ if in_dest => MoveNext::Moved,
        Some(o) if o.state == HsState::Cancelled && spec.cancel_asked => MoveNext::Cancelled,
        Some(o) if o.state == HsState::Cancelled => MoveNext::Failed(format!(
            "hyperstor's operation {} was cancelled there: {}",
            o.id, o.message
        )),
        Some(o) => MoveNext::Failed(format!("hyperstor: {}", o.message)),
        None if spec.cancel_asked => MoveNext::Cancelled,
        None => MoveNext::Copy,
    }
}

/// A move that waits, `why`, at Unix second `now` (spec/34-operations.md
/// O10): the disk with its `MovePending` condition, whose
/// `last_transition_at` is when it began to wait (kept while it waits on),
/// and whether it has waited more than `limit` seconds, when it fails.
pub(crate) fn waiting(latest: &Disk, why: String, now: u64, limit: u64) -> (Disk, bool) {
    let mut w = latest.clone();
    let since = latest
        .conditions
        .iter()
        .find(|c| c.kind == "Ready" && c.reason == "MovePending")
        .map(|c| c.last_transition_at);
    set_cond(
        &mut w.conditions,
        "Ready",
        Tristate::False,
        "MovePending",
        why,
    );
    if let Some(c) = w.conditions.iter_mut().find(|c| c.kind == "Ready") {
        c.last_transition_at = since.unwrap_or(now);
    }
    let expired = since.is_some_and(|t| now.saturating_sub(t) > limit);
    (w, expired)
}

/// `1 hour`, `90 minutes` or `30 seconds`: a wait in words.
pub(super) fn duration_words(secs: u64) -> String {
    match secs {
        3600 => "1 hour".into(),
        s if s % 3600 == 0 => format!("{} hours", s / 3600),
        s if s % 60 == 0 => format!("{} minutes", s / 60),
        s => format!("{s} seconds"),
    }
}

/// Names old copy `l` of disk `id` among this node's retries and busy
/// disks.
fn left_behind_key(id: &str, l: &LeftBehind) -> String {
    format!(
        "{id}/{}/{}",
        l.datastore,
        l.node.as_deref().unwrap_or_default()
    )
}

impl VmManager {
    pub(crate) fn put_disk_with_event(
        &self,
        d: &crate::images::Disk,
        event: Option<Event>,
    ) -> Result<(), VmManagerError> {
        self.store.commit(Commit {
            put_disks: vec![d],
            events: event
                .into_iter()
                .map(|e| (event_key("disk", &d.id), e))
                .collect(),
            ..Default::default()
        })?;
        self.images.cache_disk(d);
        Ok(())
    }

    /// Who should act on shared disk `d` (spec/24-storage.md S6, §8.1): its VM's
    /// node while placed; else its worker while that node is ready and
    /// reaches the datastore; else a ready node that does, this one first.
    /// `None`: no node reaches it now.
    async fn pick_worker(&self, d: &Disk) -> Option<String> {
        use crate::datastore::record;
        let db = self.store.database();
        let ds = record::find(&db, &d.datastore).ok().flatten()?;
        // A hyperstor disk's operations call hyperstor's API as glidex's
        // identity, which only servers can open (S22): a server acts on
        // it, wherever its VM runs.
        let hyperstor = ds.driver.is_hyperstor();
        if let Some(vm) = d.attached_to.as_ref().filter(|_| !hyperstor) {
            let placed = self
                .vms
                .read()
                .await
                .get(vm)
                .and_then(|v| v.status.placement.as_ref().map(|p| p.node.clone()));
            if placed.is_some() {
                return placed;
            }
        }
        let rows = record::rows(&db, &ds.id).unwrap_or_default();
        let nodes = self.nodes().list().unwrap_or_default();
        let fit = |n: &str| {
            ds.on_node(n)
                && rows.get(n).is_some_and(|r| r.reachable)
                && nodes.iter().any(|x| {
                    x.meta.id == n
                        && !x.status.phase.is_tombstone()
                        && x.status.ready == Tristate::True
                        && (!hyperstor || x.spec.role == crate::node::NodeRole::Server)
                })
        };
        if let Some(w) = d.worker.as_ref().filter(|w| fit(w)) {
            return Some(w.clone());
        }
        let me = self.local_node_id();
        if fit(&me) {
            return Some(me);
        }
        let mut ok: Vec<&String> = rows.keys().filter(|n| fit(n)).collect();
        ok.sort();
        ok.first().map(|n| n.to_string())
    }

    /// A claim outlives its VM's spec only as long as an instance has the
    /// disk open (D11): once none does, `attached_to` is cleared. Any node
    /// may do this, not only the disk's worker: the VM's node calls it as
    /// the instance ends.
    pub(crate) async fn release_if_unclaimed(&self, disk: &mut Disk) -> Result<(), VmManagerError> {
        if disk.attached_to.is_none()
            || Self::disk_claimed_by(&*self.vms.read().await, &disk.id, None).is_some()
        {
            return Ok(());
        }
        let vm = disk.attached_to.take();
        self.put_disk_with_event(
            disk,
            Some(Event::new(
                "controller",
                EventKind::Normal,
                "Released",
                format!("no longer claimed by VM {}", vm.unwrap_or_default()),
            )),
        )
    }

    /// One round for disk `id`: what its moves left behind, then the disk.
    pub async fn reconcile_disk(&self, id: &str) -> Next {
        let left = self.left_behind_round(id).await?;
        let next = self.disk_round(id).await?;
        Ok(match (left, next) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        })
    }

    /// Removes what the disk's moves left at their sources
    /// (spec/24-storage.md S54), as far as that is this node's to do, and
    /// takes each off the record once it is gone. One that can't be removed
    /// says why there, and is tried again later. The leader gives a shared
    /// datastore's to another node when the one that should remove it is
    /// away, and drops a node-local one whose node has left the cluster.
    pub(super) async fn left_behind_round(&self, id: &str) -> Next {
        let Ok(disk) = self.images.get_disk(id) else {
            return Ok(None);
        };
        if disk.left_behind.is_empty() {
            return Ok(None);
        }
        let mut next: Option<Duration> = None;
        let sooner = |next: &mut Option<Duration>, d: Duration| {
            *next = Some(next.map_or(d, |n| n.min(d)));
        };
        if self.cluster().is_some() && self.store.database().can_write() {
            for l in &disk.left_behind {
                if self.left_behind_leader_step(&disk, l).await? {
                    return Ok(Some(Duration::from_secs(1)));
                }
            }
            sooner(&mut next, LEFT_BEHIND_LOOK);
        }
        let me = self.local_node_id();
        for l in disk.left_behind.iter().filter(|l| l.by == me) {
            if let Some(d) = self.remove_left_behind(&disk.id, l).await? {
                sooner(&mut next, d);
            }
        }
        Ok(next)
    }

    /// The leader's part for one old copy `l` of `disk`: whether it changed
    /// the record.
    async fn left_behind_leader_step(
        &self,
        disk: &Disk,
        l: &LeftBehind,
    ) -> Result<bool, VmManagerError> {
        if l.node.is_some() {
            let left_cluster = self
                .nodes()
                .get(&l.by)
                .ok()
                .flatten()
                .is_none_or(|n| n.status.phase.is_tombstone());
            if !left_cluster {
                return Ok(false);
            }
            let msg = format!(
                "node {}, which has left the cluster, may still have its old copy on datastore {}",
                l.by,
                self.datastore_name(&l.datastore)
            );
            return self
                .change_left_behind(
                    &disk.id,
                    l,
                    |_| None,
                    Some(Event::new(
                        "controller",
                        EventKind::Warning,
                        "OldCopyForgotten",
                        msg,
                    )),
                )
                .await;
        }
        match self.pick_worker(&disk.at_left_behind(l)).await {
            Some(w) if w != l.by => {
                self.change_left_behind(
                    &disk.id,
                    l,
                    |l| {
                        Some(LeftBehind {
                            by: w.clone(),
                            ..l.clone()
                        })
                    },
                    None,
                )
                .await
            }
            _ => Ok(false),
        }
    }

    /// One try at removing `l`, which disk `id` left and this node removes:
    /// when to look again, `None` once it is gone.
    async fn remove_left_behind(
        &self,
        id: &str,
        l: &LeftBehind,
    ) -> Result<Option<Duration>, VmManagerError> {
        let key = left_behind_key(id, l);
        if let Some(wait) = self.disk_retry_left(&key) {
            return Ok(Some(wait));
        }
        // Another round of this node may be at it: two would let the slower
        // one remove what a later move brought back there.
        let Ok(_guard) = self.images.begin(&key, "removing its old copy") else {
            return Ok(Some(Duration::from_secs(1)));
        };
        // Not before the leader has taken the write that says so: one it
        // refuses (a cancel came first) leaves the disk where it was, and
        // then this is the disk itself.
        let mine = {
            let (settled, images) = (self.settled_disks(), self.images.clone());
            let (id, l) = (id.to_string(), l.clone());
            move || {
                Ok::<_, ImageError>(settled(&id)?.is_some_and(|d| {
                    !images.lives_at(&d, &l)
                        && d.left_behind
                            .iter()
                            .any(|x| x.same_place(&l) && x.by == l.by)
                }))
            }
        };
        match mine() {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(_) => return Ok(Some(Duration::from_secs(1))),
        }
        // A move off hyperstor: this node, if it was the mover, still has the
        // volume attached. Deleting it is a server's (S22): the leader names
        // one, if this isn't.
        let volume = self.volume_driver(&l.datastore);
        if let Some(hs) = &volume {
            let (hs, old) = (hs.clone(), self.images.get_disk(id)?.at_left_behind(l));
            let server = hs.has_identity();
            let let_go = tokio::task::spawn_blocking(move || hs.detach_forced(&old))
                .await
                .map_err(|e| ImageError::Io(e.to_string()))?;
            if let Err(e) = &let_go {
                // A server may run no `hyperstor-vhost`: then it has no hold.
                tracing::debug!(disk = id, "letting go of its old volume: {e}");
            }
            if !server {
                let wait = if let_go.is_ok() {
                    LEFT_BEHIND_LOOK
                } else {
                    DELETE_RETRY_FIRST
                };
                return Ok(Some(wait));
            }
        }
        let (images, disk, old) = (self.images.clone(), self.images.get_disk(id)?, l.clone());
        // Moved onto hyperstor, its volume may still be held here (§8.6).
        let removed = match self.let_go_of_moved(&disk).await {
            Err(ImageError::Busy(_)) => return Ok(Some(Duration::from_secs(1))),
            Err(e) => Err(e),
            Ok(()) => {
                tokio::task::spawn_blocking(move || images.remove_left_behind(&disk, &old, mine))
                    .await
                    .map_err(|e| ImageError::Io(e.to_string()))?
            }
        };
        let datastore = self.datastore_name(&l.datastore);
        match removed {
            Ok(()) => {
                let had_failed = l.failed.is_some();
                let event = had_failed.then(|| {
                    Event::new(
                        "controller",
                        EventKind::Normal,
                        "OldCopyRemoved",
                        format!("from datastore {datastore}"),
                    )
                });
                self.change_left_behind(id, l, |_| None, event).await?;
                self.disk_retry.lock().unwrap().remove(&key);
                tracing::info!(disk = id, datastore = %l.datastore, "removed the disk's old copy");
                Ok(None)
            }
            // The mover may be letting go of the volume just now.
            Err(ImageError::Busy(_))
                if volume.is_some() && !self.disk_retry.lock().unwrap().contains_key(&key) =>
            {
                Ok(Some(self.disk_retry_after(
                    &key,
                    DELETE_RETRY_FIRST,
                    DELETE_RETRY_MAX,
                )))
            }
            Err(e) => {
                let why = e.to_string();
                // Written, with one event, only when `why` is new, so that a
                // long outage doesn't fill the store.
                if l.failed.as_deref() != Some(why.as_str()) {
                    tracing::warn!(disk = id, datastore = %l.datastore, "removing the disk's old copy: {why}");
                    let event = Event::new(
                        "controller",
                        EventKind::Warning,
                        "OldCopyNotRemoved",
                        format!("on datastore {datastore}: {why}"),
                    );
                    self.change_left_behind(
                        id,
                        l,
                        |l| {
                            Some(LeftBehind {
                                failed: Some(why.clone()),
                                ..l.clone()
                            })
                        },
                        Some(event),
                    )
                    .await?;
                }
                Ok(Some(self.disk_retry_after(
                    &key,
                    DELETE_RETRY_FIRST,
                    DELETE_RETRY_MAX,
                )))
            }
        }
    }

    /// Changes `l` on disk `id`'s record as it is now, or takes it off
    /// (`None`), with `event`. Under the lock the API's writes take on this
    /// member, so neither loses the other. Whether it was there.
    pub(crate) async fn change_left_behind(
        &self,
        id: &str,
        l: &LeftBehind,
        to: impl FnOnce(&LeftBehind) -> Option<LeftBehind>,
        event: Option<Event>,
    ) -> Result<bool, VmManagerError> {
        let _vms = self.vms.read().await;
        let mut d = match self.images.get_disk(id) {
            Ok(d) => d,
            Err(ImageError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let Some(i) = d
            .left_behind
            .iter()
            .position(|x| x.same_place(l) && x.by == l.by)
        else {
            return Ok(false);
        };
        match to(&d.left_behind[i]) {
            Some(new) => d.left_behind[i] = new,
            None => {
                d.left_behind.remove(i);
            }
        }
        self.put_disk_with_event(&d, event)?;
        Ok(true)
    }

    async fn disk_round(&self, id: &str) -> Next {
        let Ok(disk) = self.images.get_disk(id) else {
            let old_copies = format!("{id}/");
            self.disk_retry
                .lock()
                .unwrap()
                .retain(|k, _| k != id && !k.starts_with(&old_copies));
            return Ok(None);
        };
        // A linked disk on a block datastore: its image records it (I15).
        if self.store.database().can_write()
            && let crate::images::DiskOrigin::Image {
                image_id,
                mode: crate::images::CloneMode::Linked,
            } = &disk.origin
            && self
                .images
                .get_image(image_id)
                .is_ok_and(|i| !i.linked_disks.contains(&disk.id))
            && self.images.datastore_is_hyperstor(&disk.datastore)
        {
            self.queue.add(Key::Image(image_id.clone()));
        }
        // Onto hyperstor: the leader's part and the mover's (§8.6), before
        // anything else, a deletion too, so that the volume it has made
        // there goes while the record still names it.
        if let Some(spec) = disk.moving.clone()
            && spec.volume_made.is_some()
        {
            return self.volume_move_round(disk, spec).await;
        }
        // Off hyperstor: its mover's, before a deletion too, so that what it
        // has put in place goes first.
        if let Some(spec) = disk.moving.clone()
            && self.images.moves_off_volume(&disk)
        {
            return self.copy_off_volume(disk, spec).await;
        }
        // A shared disk's worker is the leader's to choose (S6).
        if disk.node.is_none()
            && disk.moving.is_none()
            && self.cluster().is_some()
            && self.store.database().can_write()
            && self.images.is_shared(&disk)
            && let Some(w) = self.pick_worker(&disk).await
            && disk.worker.as_ref() != Some(&w)
        {
            let mut d = disk;
            let msg = format!(
                "{} acts on it now (was {})",
                w,
                d.worker.as_deref().unwrap_or("none")
            );
            d.worker = Some(w);
            self.put_disk_with_event(
                &d,
                Some(Event::new("controller", EventKind::Normal, "Worker", msg)),
            )?;
            return Ok(Some(Duration::from_secs(1)));
        }
        // A node-local disk no VM has placed yet is bound to no node, so no
        // node acts on it, and it has no file anywhere: its file is made
        // only once it is bound. Deleting it is the leader's, and only the
        // record goes (10-images.md §6.5).
        if disk.deletion_requested_at.is_some()
            && disk.node.is_none()
            && disk.phase == DiskPhase::Pending
            && self.cluster().is_some()
            && self.store.database().can_write()
            && !self.images.is_shared(&disk)
        {
            if Self::disk_claimed_by(&*self.vms.read().await, &disk.id, None).is_some() {
                return Ok(Some(Duration::from_secs(5)));
            }
            self.store.commit(Commit {
                delete_disks: vec![disk.id.as_str()],
                ..Default::default()
            })?;
            let _ = self.store.delete_events(&event_key("disk", &disk.id));
            self.images.uncache_disk(&disk.id);
            tracing::info!(disk = %disk.name, "disk deleted (never bound to a node)");
            return Ok(None);
        }
        // No node reaches its datastore, and none works on it: nobody would
        // say why it is still there (S42).
        if disk.deletion_requested_at.is_some()
            && self.cluster().is_some()
            && self.store.database().can_write()
            && self.images.is_shared(&disk)
            && !self.has_live_worker(&disk)
            && self.pick_worker(&disk).await.is_none()
        {
            if !delete_failed(&disk) {
                self.record_delete_failed(
                    &disk.id,
                    format!(
                        "no node reaches datastore {} now",
                        self.datastore_name(&disk.datastore)
                    ),
                )?;
            }
            return Ok(Some(Duration::from_secs(30)));
        }
        if !self.is_local_disk(&disk) {
            return Ok(None);
        }

        // Deletion: the file or volume, then the record (spec/24-storage.md
        // §8.4).
        if disk.deletion_requested_at.is_some() {
            if let Some(vm) = Self::disk_claimed_by(&*self.vms.read().await, &disk.id, None) {
                let mut d = disk;
                set_cond(
                    &mut d.conditions,
                    "Ready",
                    Tristate::False,
                    "Deleting",
                    format!("waiting for VM {} to let go of it", vm),
                );
                self.images.put_disk(&d)?;
                return Ok(Some(Duration::from_secs(5)));
            }
            return self.delete_round(disk).await;
        }

        // A move to another datastore, by its mover (spec/24-storage.md §8.3).
        if let Some(spec) = disk.moving.clone()
            && disk.phase == DiskPhase::Ready
        {
            return self.move_round(disk, spec).await;
        }

        match disk.phase {
            DiskPhase::Pending | DiskPhase::Creating => self.create_round(disk).await,
            DiskPhase::Failed => Ok(None),
            DiskPhase::Ready | DiskPhase::Resizing | DiskPhase::Missing => {
                self.ready_round(disk).await
            }
        }
    }

    /// Whether the node recorded as working on shared disk `d` is ready.
    fn has_live_worker(&self, d: &Disk) -> bool {
        let Some(w) = &d.worker else { return false };
        self.nodes()
            .get(w)
            .ok()
            .flatten()
            .is_some_and(|n| !n.status.phase.is_tombstone() && n.status.ready == Tristate::True)
    }

    /// One try at deleting `disk`, which nothing uses: its storage, then
    /// its record. Storage that can't be removed keeps the record, with
    /// why, and is tried again later (spec/24-storage.md S42, §8.4).
    async fn delete_round(&self, disk: Disk) -> Next {
        // What its moves left goes first: only the record names it (S54).
        if let Some(l) = disk.left_behind.first() {
            let asked = disk.deletion_requested_at.unwrap_or(0);
            if crate::tenancy::now().saturating_sub(asked) >= LEFT_BEHIND_GRACE_SECS {
                let why = format!(
                    "its old copy on datastore {} is still there: {}",
                    self.datastore_name(&l.datastore),
                    l.failed
                        .clone()
                        .unwrap_or_else(|| format!("node {} hasn't removed it yet", l.by))
                );
                self.record_delete_failed(&disk.id, why)?;
            }
            return Ok(Some(Duration::from_secs(5)));
        }
        if delete_failed(&disk) {
            // Each failure writes the record, and that write queues it.
            if let Some(left) = self.disk_retry_left(&disk.id) {
                return Ok(Some(left));
            }
        } else {
            // A wait its create left isn't its deletion's.
            self.disk_retry.lock().unwrap().remove(&disk.id);
        }
        let Ok(_guard) = self.images.begin(&disk.id, "delete") else {
            return Ok(Some(Duration::from_secs(1)));
        };
        let (images, d) = (self.images.clone(), disk.clone());
        let removed = tokio::task::spawn_blocking(move || images.remove_disk_storage(&d))
            .await
            .map_err(|e| ImageError::Io(e.to_string()))?;
        if let Err(e) = removed {
            if !self.record_delete_failed(&disk.id, e.to_string())? {
                return Ok(None);
            }
            return Ok(Some(self.disk_retry_after(
                &disk.id,
                DELETE_RETRY_FIRST,
                DELETE_RETRY_MAX,
            )));
        }
        self.store.commit(Commit {
            delete_disks: vec![disk.id.as_str()],
            ..Default::default()
        })?;
        let _ = self.store.delete_events(&event_key("disk", &disk.id));
        self.images.uncache_disk(&disk.id);
        self.disk_retry.lock().unwrap().remove(&disk.id);
        tracing::info!(disk = %disk.name, "disk deleted");
        Ok(None)
    }

    /// Say on deleted disk `id` why its storage is still there. Written,
    /// with one event, only when `why` is new, so that a long outage
    /// doesn't fill the store. `false` when the record is gone, which isn't
    /// written back.
    pub(crate) fn record_delete_failed(
        &self,
        id: &str,
        why: String,
    ) -> Result<bool, VmManagerError> {
        let mut d = match self.images.get_disk(id) {
            Ok(d) => d,
            Err(ImageError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let message = format!("its storage couldn't be removed: {why}");
        if delete_failed(&d)
            && d.conditions
                .iter()
                .any(|c| c.kind == "Ready" && c.message == message)
        {
            return Ok(true);
        }
        tracing::warn!(disk = %d.name, id = %d.id, datastore = %d.datastore, "deleting the disk: {message}");
        set_cond(
            &mut d.conditions,
            "Ready",
            Tristate::False,
            DELETE_FAILED,
            message.clone(),
        );
        self.put_disk_with_event(
            &d,
            Some(Event::new(
                "controller",
                EventKind::Warning,
                DELETE_FAILED,
                message,
            )),
        )?;
        Ok(true)
    }

    /// Copy the disk to its new datastore, record it there, remove the old
    /// file. Waits while a VM has it open or its image's copy isn't there
    /// yet; a copy that fails for good ends the move, the disk unchanged.
    /// A cancel (spec/34-operations.md D26) stops a copy in progress and
    /// ends the move the same way, unless the copy is in place already.
    async fn move_round(&self, disk: Disk, spec: crate::images::MoveSpec) -> Next {
        if self.cluster().is_some() && spec.mover != self.local_node_id() {
            return Ok(None);
        }
        if let Some((from, to)) = self.hyperstor_pools(&disk, &spec) {
            return self.hyperstor_move_round(disk, spec, from, to).await;
        }
        let (d, guard) = match self.begin_disk_op(&disk.id, "move").await {
            Ok(x) => x,
            Err(_) => return Ok(Some(Duration::from_secs(5))),
        };
        let dst = self.images.moved_record(&d, &spec);
        // A cancel asked before this round copies.
        let placed = || self.images.move_copy_in_place(&dst);
        match before_copy(&spec, placed) {
            MoveNext::Copy => {}
            MoveNext::Cancelled => {
                // A copy its mover left part way, restarted.
                if let Err(e) = self.images.discard_move_copy(&dst) {
                    tracing::warn!(disk = %d.name, "removing the move's copy: {e}");
                    return Ok(Some(Duration::from_secs(5)));
                }
                drop(guard);
                let _vms = self.vms.read().await;
                let latest = self.images.get_disk(&disk.id)?;
                if latest.moving.as_ref().is_some_and(|m| m.same_move(&spec)) {
                    self.end_cancelled_move(latest)?;
                }
                return Ok(None);
            }
            _ => return Ok(Some(Duration::from_secs(5))),
        }
        let stop = crate::images::qemu_img::Stop::default();
        let (mgr, src, to, flatten, s) = (
            self.images.clone(),
            d.clone(),
            dst.clone(),
            spec.flatten,
            stop.clone(),
        );
        let mut copy = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            crate::images::qemu_img::stoppable(&s, || mgr.move_volume(&src, &to, flatten))
        });
        // While it copies, a cancel stops the copy (D26), and its progress
        // is recorded (D27).
        let mut recorded_at = tokio::time::Instant::now();
        let result = loop {
            tokio::select! {
                r = &mut copy => break r,
                _ = tokio::time::sleep(CANCEL_LOOK) => {
                    let now = self
                        .images
                        .get_disk(&disk.id)
                        .ok()
                        .and_then(|d| d.moving)
                        .filter(|m| m.same_move(&spec));
                    let asked = now.as_ref().is_some_and(|m| m.cancel_asked);
                    if asked && !stop.asked() {
                        tracing::info!(disk = %d.name, "the move was cancelled: stopping its copy");
                        stop.ask();
                    }
                    if let Some(m) = now.filter(|m| m.operation.is_some() && !asked)
                        && recorded_at.elapsed() >= PROGRESS_EVERY
                    {
                        recorded_at = tokio::time::Instant::now();
                        if let Some(written) = self.images.move_copy_written(&dst)
                            && written > m.bytes
                            && let Err(e) = self.record_move_progress(&disk.id, &spec, written).await
                        {
                            // The leader refuses one that crossed its cancel:
                            // the next look sees the cancel.
                            tracing::debug!(disk = %d.name, "recording the move's progress: {e}");
                        }
                    }
                }
            }
        }
        .map_err(|e| ImageError::Io(e.to_string()))?;
        // The mover's write and the leader's of a cancel (on this member,
        // a standalone host's or the leader's own move) don't cross.
        let _vms = self.vms.read().await;
        let latest = self.images.get_disk(&disk.id)?;
        match after_copy(&latest, &spec, &result) {
            MoveNext::LookAgain | MoveNext::Copy => {
                // Changed meanwhile; the next round sees what is asked now.
                Ok(Some(Duration::from_secs(1)))
            }
            MoveNext::Cancelled => {
                // The stopped copy's driver removed what it made; this also
                // removes a copy a restart left before a wait.
                if let Err(e) = self.images.discard_move_copy(&dst) {
                    tracing::warn!(disk = %d.name, "removing the move's copy: {e}");
                    return Ok(Some(Duration::from_secs(5)));
                }
                self.end_cancelled_move(latest)?;
                Ok(None)
            }
            MoveNext::Moved => {
                let mut moved = self.images.moved_record(&latest, &spec);
                moved
                    .conditions
                    .retain(|c| !(c.kind == "Ready" && c.reason == "MovePending"));
                let msg = format!("now on datastore {}", self.datastore_name(&spec.datastore));
                self.put_disk_with_event(
                    &moved,
                    Some(Event::new("controller", EventKind::Normal, "Moved", msg)),
                )?;
                tracing::info!(disk = %d.name, from = %d.datastore, to = %spec.datastore, "disk moved");
                // The old file, on the old datastore. Recorded, it is
                // removed here or, should that fail, later (S54).
                if spec.records_source {
                    drop(_vms);
                    return self.left_behind_round(&d.id).await;
                }
                self.images.remove_disk_file(&d);
                Ok(None)
            }
            MoveNext::Pending(e) => {
                if let (Err(ImageError::NotReady(_)), DiskOrigin::Image { image_id, .. }) =
                    (&result, &latest.origin)
                {
                    self.queue.add(Key::Image(image_id.clone()));
                }
                if self.move_waits(latest, e, crate::tenancy::now(), MOVE_PENDING_LIMIT_SECS)? {
                    return Ok(None);
                }
                Ok(Some(Duration::from_secs(5)))
            }
            MoveNext::Failed(e) => {
                tracing::warn!(disk = %d.name, "moving the disk: {}", e);
                self.end_failed_move(latest, &e)?;
                Ok(None)
            }
        }
    }

    /// The drivers of a move between two pools of one hyperstor cluster
    /// (spec/24-storage.md S41), the source's and the destination's, with
    /// this server's identity; `None` for any other move.
    fn hyperstor_pools(
        &self,
        disk: &Disk,
        spec: &crate::images::MoveSpec,
    ) -> Option<(
        crate::datastore::hyperstor::HyperstorDriver,
        crate::datastore::hyperstor::HyperstorDriver,
    )> {
        use crate::datastore::{hyperstor::HyperstorDriver, record};
        let db = self.store.database();
        let src = record::find(&db, &disk.datastore).ok().flatten()?;
        let dst = record::find(&db, &spec.datastore).ok().flatten()?;
        use crate::datastore::manage::{MoveKind, move_kind};
        if move_kind(&disk.name, &src, &dst) != Ok(MoveKind::Pools) {
            return None;
        }
        Some((
            HyperstorDriver::of(&src, self.images.hyperstor_identity(&src))?,
            HyperstorDriver::of(&dst, self.images.hyperstor_identity(&dst))?,
        ))
    }

    /// A move between two pools of one hyperstor cluster, by its mover, a
    /// server (spec/24-storage.md S41, spec/34-operations.md D31): hyperstor
    /// moves the volume, keeping its id (`MoveVolume`), and the round
    /// follows hyperstor's operation (a restarted mover finds the running
    /// one by the volume), records its progress, and asks its cancel once.
    /// Its end is hyperstor's: one write records the disk on the
    /// destination, or ends the move cancelled or failed. Nothing is
    /// copied, and nothing is deleted: the volume is the disk's, wherever
    /// it is, and hyperstor removes the old pool's data itself.
    async fn hyperstor_move_round(
        &self,
        disk: Disk,
        spec: crate::images::MoveSpec,
        from: crate::datastore::hyperstor::HyperstorDriver,
        to: crate::datastore::hyperstor::HyperstorDriver,
    ) -> Next {
        use crate::datastore::hyperstor::{HsState, volume_id};
        use std::sync::Arc;
        let (d, _guard) = match self.begin_disk_op(&disk.id, "move").await {
            Ok(x) => x,
            Err(_) => return Ok(Some(Duration::from_secs(5))),
        };
        let volume = volume_id(&d);
        let pool = to.pool();
        let (from, to) = (Arc::new(from), Arc::new(to));
        // The API's calls block: off the runtime's workers.
        async fn off<T: Send + 'static>(
            f: impl FnOnce() -> Result<T, ImageError> + Send + 'static,
        ) -> Result<T, ImageError> {
            tokio::task::spawn_blocking(f)
                .await
                .map_err(|e| ImageError::Io(e.to_string()))?
        }
        let in_dest = || {
            let (to, volume) = (to.clone(), volume.clone());
            off(move || to.holds_volume(&volume))
        };
        // Hyperstor's running move of the volume, or none.
        let running = {
            let (from, volume) = (from.clone(), volume.clone());
            off(move || from.running_move(&volume, pool)).await
        };
        let mut op = match running {
            Ok(Some(o)) => o,
            Ok(None) => {
                let there = match in_dest().await {
                    Ok(t) => t,
                    Err(e) => return self.hyperstor_move_waits(&d, &spec, e).await,
                };
                match hyperstor_next(&spec, None, there) {
                    MoveNext::Copy => {
                        let (from, volume) = (from.clone(), volume.clone());
                        match off(move || from.move_volume_to(&volume, pool)).await {
                            Ok(o) => {
                                tracing::info!(disk = %d.name, operation = %o.id, pool, "hyperstor moves the disk's volume");
                                o
                            }
                            Err(e) => return self.hyperstor_move_waits(&d, &spec, e).await,
                        }
                    }
                    next => return self.end_hyperstor_move(&d.id, &spec, next).await,
                }
            }
            Err(e) => return self.hyperstor_move_waits(&d, &spec, e).await,
        };
        let mut cancel_sent = false;
        loop {
            let Some(now) = self
                .images
                .get_disk(&d.id)
                .ok()
                .and_then(|x| x.moving)
                .filter(|m| m.same_move(&spec))
            else {
                // Changed meanwhile; the next round sees what is asked now.
                return Ok(Some(Duration::from_secs(1)));
            };
            if op.state != HsState::Running {
                let there = op.state == HsState::Done || in_dest().await.unwrap_or(false);
                let next = hyperstor_next(&now, Some(&op), there);
                return self.end_hyperstor_move(&d.id, &spec, next).await;
            }
            if now.cancel_asked && !cancel_sent {
                tracing::info!(disk = %d.name, operation = %op.id, "the move was cancelled: cancelling hyperstor's operation");
                let (from, id) = (from.clone(), op.id.clone());
                match off(move || from.cancel_operation(&id)).await {
                    Ok(o) => {
                        cancel_sent = true;
                        op = o;
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(disk = %d.name, "cancelling hyperstor's operation {}: {e}", op.id)
                    }
                }
            } else if !now.cancel_asked
                && let Err(e) = self
                    .record_move_progress(&d.id, &spec, op.bytes(d.size_bytes))
                    .await
            {
                tracing::debug!(disk = %d.name, "recording the move's progress: {e}");
            }
            tokio::time::sleep(HYPERSTOR_LOOK).await;
            let (from, id) = (from.clone(), op.id.clone());
            match off(move || from.operation(&id)).await {
                Ok(o) => op = o,
                // Hyperstor's leader changing: look again.
                Err(ImageError::NotReady(_)) => {}
                // Its operation gone: the next round looks for it anew.
                Err(e) => {
                    tracing::warn!(disk = %d.name, "following hyperstor's operation {}: {e}", op.id);
                    return Ok(Some(Duration::from_secs(5)));
                }
            }
        }
    }

    /// A hyperstor move that couldn't ask or look (spec/24-storage.md S41):
    /// hyperstor unreachable, it waits (`MovePending`, and fails past the
    /// limit, O10); refused, it fails with hyperstor's reason.
    async fn hyperstor_move_waits(
        &self,
        d: &Disk,
        spec: &crate::images::MoveSpec,
        e: ImageError,
    ) -> Next {
        let _vms = self.vms.read().await;
        let latest = self.images.get_disk(&d.id)?;
        if !latest.moving.as_ref().is_some_and(|m| m.same_move(spec)) {
            return Ok(Some(Duration::from_secs(1)));
        }
        if let ImageError::NotReady(why) = e {
            if self.move_waits(latest, why, crate::tenancy::now(), MOVE_PENDING_LIMIT_SECS)? {
                return Ok(None);
            }
            return Ok(Some(Duration::from_secs(5)));
        }
        let why = e.to_string();
        tracing::warn!(disk = %d.name, "moving the disk: {why}");
        self.end_failed_move(latest, &why)?;
        Ok(None)
    }

    /// The one write that ends a hyperstor move (spec/24-storage.md S41), as
    /// [`hyperstor_next`] decided: the disk on the destination (the same
    /// volume; a linked one now full), or where it was, cancelled or
    /// failed. No volume is deleted or discarded.
    async fn end_hyperstor_move(
        &self,
        id: &str,
        spec: &crate::images::MoveSpec,
        next: MoveNext,
    ) -> Next {
        let _vms = self.vms.read().await;
        let latest = self.images.get_disk(id)?;
        if !latest.moving.as_ref().is_some_and(|m| m.same_move(spec)) {
            return Ok(Some(Duration::from_secs(1)));
        }
        match next {
            MoveNext::Moved => {
                let mut moved = self.images.moved_record(&latest, spec);
                moved
                    .conditions
                    .retain(|c| !(c.kind == "Ready" && c.reason == "MovePending"));
                let msg = format!("now on datastore {}", self.datastore_name(&spec.datastore));
                self.put_disk_with_event(
                    &moved,
                    Some(Event::new("controller", EventKind::Normal, "Moved", msg)),
                )?;
                tracing::info!(disk = %latest.name, from = %latest.datastore, to = %spec.datastore, "disk moved by hyperstor");
            }
            MoveNext::Cancelled => {
                self.end_cancelled_move(latest)?;
            }
            MoveNext::Failed(e) => {
                tracing::warn!(disk = %latest.name, "moving the disk: {e}");
                self.end_failed_move(latest, &e)?;
            }
            _ => return Ok(Some(Duration::from_secs(1))),
        }
        Ok(None)
    }

    /// The mover's record of its copy's progress, `written` bytes
    /// (spec/34-operations.md D27), on the disk as the store has it now,
    /// for the move `began`. Under the lock the leader's cancel takes on
    /// this member, so neither write loses the other; elsewhere the
    /// leader's check refuses one that would drop its cancel. `false` when
    /// there was nothing to write ([`with_progress`]).
    pub(crate) async fn record_move_progress(
        &self,
        id: &str,
        began: &crate::images::MoveSpec,
        written: u64,
    ) -> Result<bool, VmManagerError> {
        let _vms = self.vms.read().await;
        let latest = self.images.get_disk(id)?;
        let Some(w) = with_progress(&latest, began, written) else {
            return Ok(false);
        };
        self.images.put_disk(&w)?;
        Ok(true)
    }

    /// The mover's write of a move that waits, `why`, at Unix second `now`
    /// (`MovePending`), disk `latest` as the store has it: past `limit`
    /// seconds of waiting (spec/34-operations.md O10), the move fails, and
    /// `true`.
    pub(crate) fn move_waits(
        &self,
        latest: Disk,
        why: String,
        now: u64,
        limit: u64,
    ) -> Result<bool, VmManagerError> {
        let (w, expired) = waiting(&latest, why.clone(), now, limit);
        if expired {
            let to = latest
                .moving
                .as_ref()
                .map(|m| self.datastore_name(&m.datastore))
                .unwrap_or_default();
            let e = format!(
                "it waited more than {} to copy to datastore {to}: {why}",
                duration_words(limit)
            );
            tracing::warn!(disk = %latest.name, "moving the disk: {e}");
            self.end_failed_move(latest, &e)?;
            return Ok(true);
        }
        if w.conditions != latest.conditions {
            self.images.put_disk(&w)?;
        }
        Ok(false)
    }

    /// The mover's end of a failed move, disk `d` as the store has it:
    /// `moving` cleared, and the disk's `operation` with it, the disk where
    /// it was, with the event `MoveFailed` (why, naming the datastore by
    /// name). Its operation ends failed from this write and its event
    /// (spec/34-operations.md D24).
    pub(crate) fn end_failed_move(&self, d: Disk, why: &str) -> Result<Disk, VmManagerError> {
        let mut w = d;
        w.end_move();
        w.conditions
            .retain(|c| !(c.kind == "Ready" && c.reason == "MovePending"));
        let msg = format!(
            "it stays on datastore {}: {}",
            self.datastore_name(&w.datastore),
            why
        );
        self.put_disk_with_event(
            &w,
            Some(Event::new(
                "controller",
                EventKind::Warning,
                "MoveFailed",
                msg,
            )),
        )?;
        Ok(w)
    }

    /// The mover's end of a cancelled move (spec/34-operations.md D26),
    /// disk `d` as the store has it: `moving` cleared, and the disk's
    /// `operation` with it, the disk where it was, with the event
    /// `MoveCancelled`. Its operation ends `cancelled` from this write. The
    /// caller has removed the temporary copy.
    pub(crate) fn end_cancelled_move(&self, d: Disk) -> Result<Disk, VmManagerError> {
        let mut w = d;
        let to = w
            .moving
            .as_ref()
            .map(|m| self.datastore_name(&m.datastore))
            .unwrap_or_default();
        w.end_move();
        w.conditions
            .retain(|c| !(c.kind == "Ready" && c.reason == "MovePending"));
        let msg = format!(
            "the move to datastore {to} was cancelled; it stays on datastore {}",
            self.datastore_name(&w.datastore)
        );
        self.put_disk_with_event(
            &w,
            Some(Event::new(
                "controller",
                EventKind::Normal,
                "MoveCancelled",
                msg,
            )),
        )?;
        tracing::info!(disk = %w.name, to = %to, "disk move cancelled");
        Ok(w)
    }

    /// Pending → Creating → Ready, once the source image is ready.
    /// How long disk `id` still waits before its next create attempt.
    fn disk_retry_left(&self, id: &str) -> Option<Duration> {
        let m = self.disk_retry.lock().unwrap();
        let (at, _) = *m.get(id)?;
        let left = at.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            // Keep the wait it had: the next one doubles it.
            return None;
        }
        Some(left)
    }

    /// Hold disk `id`'s next create attempt off: `first`, then twice the
    /// last wait, up to `max`, while it keeps waiting.
    fn disk_retry_after(&self, id: &str, first: Duration, max: Duration) -> Duration {
        let mut m = self.disk_retry.lock().unwrap();
        let wait = match m.get(id) {
            Some((_, last)) => (*last * 2).min(max).max(first),
            None => first,
        };
        m.insert(id.to_string(), (std::time::Instant::now() + wait, wait));
        wait
    }

    async fn create_round(&self, mut disk: Disk) -> Next {
        if let DiskOrigin::Image { image_id, .. } = &disk.origin {
            let waiting = match self.images.get_image(image_id) {
                Ok(img) => match img.status {
                    ImageStatus::Ready => None,
                    // Extracting: only a kernel image, never a disk's source.
                    ImageStatus::Downloading { .. }
                    | ImageStatus::Uploading
                    | ImageStatus::Verifying
                    | ImageStatus::Extracting => Some((
                        "ImageNotReady",
                        format!("waiting for image {} to download", img.name),
                        false,
                    )),
                    ImageStatus::Failed { reason } => Some((
                        "ImageNotReady",
                        format!("image {} failed: {}", img.name, reason),
                        true,
                    )),
                    ImageStatus::Missing => Some((
                        "ImageNotReady",
                        format!("image {} is missing its file", img.name),
                        true,
                    )),
                },
                Err(_) => Some(("ImageNotReady", format!("image {} is gone", image_id), true)),
            };
            if let Some((reason, message, stuck)) = waiting {
                set_cond(
                    &mut disk.conditions,
                    "Ready",
                    Tristate::False,
                    reason,
                    message,
                );
                disk.phase = DiskPhase::Pending;
                self.images.put_disk(&disk)?;
                return Ok(Some(Duration::from_secs(if stuck { 30 } else { 3 })));
            }
        }
        // A disk that waits (its project not linked yet, a full datastore)
        // is tried again when its wait is up, not each time its own record
        // changes: each attempt writes it, and that write queues it again.
        if let Some(left) = self.disk_retry_left(&disk.id) {
            return Ok(Some(left));
        }
        // Its VM is being deleted: no new attempt; the VM's deletion waits
        // for one already running, then deletes the disk (S29).
        {
            let vms = self.vms.read().await;
            let vm = Self::disk_claimed_by(&vms, &disk.id, None).and_then(|id| vms.get(&id));
            if vm.is_some_and(|vm| vm.deletion_requested_at.is_some()) {
                return Ok(None);
            }
        }
        let guard = match self.images.begin(&disk.id, "create") {
            Ok(g) => g,
            Err(_) => return Ok(Some(Duration::from_secs(1))),
        };
        // Deleted since this round read it (its VM's deletion took it):
        // nothing to make, and no record to write back (#892).
        if matches!(self.images.get_disk(&disk.id), Err(ImageError::NotFound(_))) {
            return Ok(None);
        }
        if disk.phase != DiskPhase::Creating {
            disk.phase = DiskPhase::Creating;
            set_cond(
                &mut disk.conditions,
                "Ready",
                Tristate::False,
                "Progressing",
                "creating",
            );
            self.images.put_disk(&disk)?;
        }
        // The guard is held until this round's write: a VM's deletion
        // waits for it (S29), so it can't delete the record in between.
        let _guard = guard;
        let (mgr, d) = (self.images.clone(), disk.clone());
        let result = tokio::task::spawn_blocking(move || mgr.materialize(&d))
            .await
            .map_err(|e| ImageError::Io(e.to_string()))?;
        // Keep any change made meanwhile (a claim by a VM, a deletion).
        let latest = match self.images.get_disk(&disk.id) {
            Ok(d) => d,
            // The record went while the disk was made (a VM's deletion
            // between this attempt's end and this write): what was made
            // goes too, and the record isn't written back (#892).
            Err(ImageError::NotFound(_)) => {
                if let Ok(out) = result {
                    let made = out.disk.clone();
                    drop(out);
                    self.images.remove_disk_file(&made);
                }
                return Ok(None);
            }
            Err(_) => disk.clone(),
        };
        match result {
            Ok(out) => {
                self.disk_retry.lock().unwrap().remove(&disk.id);
                let mut d = out.disk;
                d.attached_to = latest.attached_to.clone();
                d.deletion_requested_at = latest.deletion_requested_at;
                d.purge = latest.purge;
                set_cond(&mut d.conditions, "Ready", Tristate::True, "Converged", "");
                let msg = if out.warnings.is_empty() {
                    format!("{} bytes", d.size_bytes)
                } else {
                    out.warnings.join("; ")
                };
                self.put_disk_with_event(
                    &d,
                    Some(Event::new("controller", EventKind::Normal, "Created", msg)),
                )?;
                drop(out._hold);
                // VMs waiting for it.
                if let Some(vm) = &d.attached_to {
                    self.queue.add(Key::Vm(vm.clone()));
                }
                Ok(if d.deletion_requested_at.is_some() {
                    Some(Duration::ZERO)
                } else {
                    None
                })
            }
            Err(ImageError::NotReady(m)) => {
                // Its image's controller may have a copy to make for it.
                if let DiskOrigin::Image { image_id, .. } = &latest.origin {
                    self.queue.add(Key::Image(image_id.clone()));
                }
                let mut d = latest;
                let new = !d
                    .conditions
                    .iter()
                    .any(|c| c.kind == "Ready" && c.message == m);
                if new {
                    tracing::warn!(disk = %d.name, "disk waits: {m}");
                }
                d.phase = DiskPhase::Pending;
                set_cond(
                    &mut d.conditions,
                    "Ready",
                    Tristate::False,
                    "ImageNotReady",
                    m,
                );
                self.images.put_disk(&d)?;
                Ok(Some(self.disk_retry_after(
                    &d.id,
                    NOT_READY_FIRST,
                    NOT_READY_MAX,
                )))
            }
            Err(e @ ImageError::InsufficientStorage { .. }) => {
                // A hyperstor pool that filled up (S30): wait for space,
                // asking again each minute, not at the error backoff.
                let mut d = latest;
                let first = !d
                    .conditions
                    .iter()
                    .any(|c| c.kind == "Ready" && c.reason == "DatastoreFull");
                d.phase = DiskPhase::Pending;
                set_cond(
                    &mut d.conditions,
                    "Ready",
                    Tristate::False,
                    "DatastoreFull",
                    e.to_string(),
                );
                let event = first.then(|| {
                    Event::new(
                        "controller",
                        EventKind::Warning,
                        "DatastoreFull",
                        format!("waiting for space: {e}"),
                    )
                });
                self.put_disk_with_event(&d, event)?;
                let wait = Duration::from_secs(60);
                Ok(Some(self.disk_retry_after(&d.id, wait, wait)))
            }
            Err(e @ (ImageError::InvalidDisk { .. } | ImageError::InvalidImage(_))) => {
                let mut d = latest;
                d.phase = DiskPhase::Failed;
                set_cond(
                    &mut d.conditions,
                    "Ready",
                    Tristate::False,
                    "InvalidDisk",
                    e.to_string(),
                );
                self.put_disk_with_event(
                    &d,
                    Some(Event::new(
                        "controller",
                        EventKind::Warning,
                        "CreateFailed",
                        e.to_string(),
                    )),
                )?;
                Ok(None)
            }
            Err(e) => {
                let mut d = latest;
                let reason = if matches!(e, ImageError::ToolMissing { .. }) {
                    "ToolUnavailable"
                } else {
                    "IoError"
                };
                set_cond(
                    &mut d.conditions,
                    "Ready",
                    Tristate::False,
                    reason,
                    e.to_string(),
                );
                self.put_disk_with_event(
                    &d,
                    Some(Event::new(
                        "controller",
                        EventKind::Warning,
                        reason,
                        e.to_string(),
                    )),
                )?;
                Err(e.into())
            }
        }
    }

    /// A made disk: missing file, resize, extend-root, on-boot grow done.
    async fn ready_round(&self, mut disk: Disk) -> Next {
        // Whether or not its file is there.
        self.release_if_unclaimed(&mut disk).await?;
        let driver = self.images.driver(&disk)?;
        let exists = match driver.exists(&disk) {
            Ok(e) => e,
            // Can't tell: its storage is down or not reachable yet (a
            // hyperstor datastore before the control plane has its key, at
            // start). Asked again, the disk left as it is.
            Err(e) => {
                tracing::debug!(disk = %disk.name, error = %e, "can't tell whether the disk's volume is there");
                return Ok(Some(Duration::from_secs(10)));
            }
        };
        if !exists {
            let path = driver.binding(&disk).path().to_path_buf();
            if disk.phase != DiskPhase::Missing {
                disk.phase = DiskPhase::Missing;
                set_cond(
                    &mut disk.conditions,
                    "Ready",
                    Tristate::False,
                    "FileMissing",
                    format!("{} is gone", path.display()),
                );
                let ev = Event::new(
                    "controller",
                    EventKind::Warning,
                    "FileMissing",
                    "the disk's file is gone",
                );
                self.put_disk_with_event(&disk, Some(ev))?;
            }
            // Looked for again: a volume that comes back makes it ready.
            return Ok(Some(Duration::from_secs(30)));
        }
        if disk.phase == DiskPhase::Missing {
            disk.phase = DiskPhase::Ready;
        }

        let in_use = Self::disk_in_use(&*self.vms.read().await, &disk.id);
        let mut pending = Vec::new();
        // The resize this round answers, as it read it.
        let seen_resize = disk.resize;

        // Resize (§10.1).
        if let Some(r) = disk.resize {
            if r.size_bytes == disk.size_bytes {
                disk.resize = None;
            } else if let Some(vm) = &in_use {
                pending.push(("ResizePending", format!("applied once VM {} stops", vm)));
            } else {
                let (d, guard) = match self.begin_disk_op(&disk.id, "resize").await {
                    Ok(x) => x,
                    Err(_) => return Ok(Some(Duration::from_secs(2))),
                };
                let mgr = self.images.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    mgr.resize_disk(&d.id, r.size_bytes, r.extend_root)
                })
                .await
                .map_err(|e| ImageError::Io(e.to_string()))?;
                disk = self.images.get_disk(&disk.id)?;
                match result {
                    Ok((_, outcome, warnings)) => {
                        disk.resize = None;
                        let msg = format!(
                            "now {} bytes{}{}",
                            disk.size_bytes,
                            outcome
                                .map(|o| format!(", root {:?}", o))
                                .unwrap_or_default(),
                            if warnings.is_empty() {
                                String::new()
                            } else {
                                format!("; {}", warnings.join("; "))
                            }
                        );
                        self.put_disk_with_event(
                            &disk,
                            Some(Event::new("controller", EventKind::Normal, "Resized", msg)),
                        )?;
                    }
                    Err(e @ ImageError::InvalidDisk { .. }) => {
                        // No longer valid (the guest grew a partition since):
                        // the spec stays until the user changes it.
                        pending.push(("ResizeInvalid", e.to_string()));
                    }
                    Err(e) => {
                        set_cond(
                            &mut disk.conditions,
                            "Ready",
                            Tristate::False,
                            "IoError",
                            e.to_string(),
                        );
                        self.images.put_disk(&disk)?;
                        return Err(e.into());
                    }
                }
            }
        }

        // Extend-root (D19).
        if let Some(e) = disk
            .extend_root
            .filter(|e| e.seq > disk.applied_extend_root_seq)
        {
            if let Some(vm) = &in_use {
                pending.push(("ExtendRootPending", format!("applied once VM {} stops", vm)));
            } else {
                let (d, guard) = match self.begin_disk_op(&disk.id, "extend-root").await {
                    Ok(x) => x,
                    Err(_) => return Ok(Some(Duration::from_secs(2))),
                };
                let mgr = self.images.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    mgr.extend_root(&d.id, e.mode)
                })
                .await
                .map_err(|e| ImageError::Io(e.to_string()))?;
                disk = self.images.get_disk(&disk.id)?;
                match result {
                    Ok((_, outcome, warnings)) => {
                        disk.applied_extend_root_seq = e.seq;
                        let msg = format!(
                            "{:?}{}",
                            outcome,
                            if warnings.is_empty() {
                                String::new()
                            } else {
                                format!("; {}", warnings.join("; "))
                            }
                        );
                        self.put_disk_with_event(
                            &disk,
                            Some(Event::new(
                                "controller",
                                EventKind::Normal,
                                "RootExtended",
                                msg,
                            )),
                        )?;
                    }
                    Err(err @ ImageError::InvalidDisk { .. }) => {
                        disk.applied_extend_root_seq = e.seq;
                        self.put_disk_with_event(
                            &disk,
                            Some(Event::new(
                                "controller",
                                EventKind::Warning,
                                "ExtendRootFailed",
                                err.to_string(),
                            )),
                        )?;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }

        // The on-boot grow ran: the claiming VM booted a seed carrying it.
        if disk.pending_growpart
            && let Some(vm_id) = &disk.attached_to
            && let Some(vm) = self.vm(vm_id).await
            && vm
                .status
                .seed_growpart_seq
                .is_some_and(|s| s >= disk.applied_extend_root_seq)
        {
            disk.pending_growpart = false;
            self.put_disk_with_event(
                &disk,
                Some(Event::new(
                    "controller",
                    EventKind::Normal,
                    "RootGrownOnBoot",
                    format!("by VM {}", vm.name),
                )),
            )?;
        }

        for kind in ["ResizePending", "ResizeInvalid", "ExtendRootPending"] {
            disk.conditions.retain(|c| c.reason != kind);
        }
        match pending.first() {
            Some((reason, msg)) => set_cond(
                &mut disk.conditions,
                "Ready",
                Tristate::False,
                reason,
                msg.clone(),
            ),
            None => set_cond(
                &mut disk.conditions,
                "Ready",
                Tristate::True,
                "Converged",
                "",
            ),
        }
        disk.phase = DiskPhase::Ready;
        // Only what this round decided goes over the stored record: a claim,
        // a deletion or a new resize written meanwhile (by the API, on
        // another server) stays, and its write has queued another round.
        // Writing the round's own copy cleared a resize that came during
        // the round, and nothing then answered it (#758).
        let mut stored = self.images.get_disk(&disk.id)?;
        let resize = if stored.resize == seen_resize {
            disk.resize
        } else {
            stored.resize
        };
        if stored.conditions != disk.conditions
            || stored.phase != disk.phase
            || stored.resize != resize
        {
            stored.conditions = disk.conditions;
            stored.phase = disk.phase;
            stored.resize = resize;
            self.images.put_disk(&stored)?;
        }
        Ok(if pending.is_empty() {
            None
        } else {
            Some(Duration::from_secs(10))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::MoveSpec;
    use crate::images::qemu_img::DiskFormat;

    fn moving(cancel_asked: bool) -> Disk {
        let mut d = Disk::new(
            "d1".into(),
            "data".into(),
            "p".into(),
            DiskFormat::Qcow2,
            1 << 30,
            DiskOrigin::Blank,
        );
        d.operation = Some("op1".into());
        d.moving = Some(MoveSpec {
            datastore: "ds-nfs".into(),
            node: None,
            mover: "n1".into(),
            flatten: false,
            raw: false,
            operation: Some("op1".into()),
            cancel_asked,
            bytes: 0,
            records_source: false,
            volume_made: None,
            stopped: None,
            checking: false,
        });
        d
    }

    fn spec(d: &Disk) -> MoveSpec {
        d.moving.clone().unwrap()
    }

    /// A resize stored while a round runs outlives the round's own write,
    /// for the next round to answer. The round used to write the disk as
    /// it read it, clearing the request (#758).
    #[tokio::test]
    async fn a_resize_stored_during_a_round_outlives_it() {
        let dir = tempfile::tempdir().unwrap();
        let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
        let size = 4 << 20;
        let mut d = Disk::new(
            "dr".into(),
            "dr".into(),
            "p".into(),
            DiskFormat::Raw,
            size,
            DiskOrigin::Blank,
        );
        d.phase = DiskPhase::Ready;
        m.images.put_disk(&d).unwrap();
        let path = m.images.disk_path(&d);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(&path).unwrap().set_len(size).unwrap();

        // The round began before the API stored the resize.
        let began = m.images.get_disk("dr").unwrap();
        let mut asked = began.clone();
        asked.resize = Some(crate::images::ResizeSpec {
            size_bytes: size / 2,
            extend_root: None,
        });
        m.images.put_disk(&asked).unwrap();
        m.ready_round(began).await.unwrap();

        let d = m.images.get_disk("dr").unwrap();
        assert_eq!(d.resize, asked.resize, "{:?}", d.conditions);
        assert!(
            d.conditions.iter().any(|c| c.reason == "Converged"),
            "the round's own verdict is written too: {:?}",
            d.conditions
        );
        // And the next round answers it.
        m.ready_round(d).await.unwrap();
        let d = m.images.get_disk("dr").unwrap();
        assert!(
            d.resize.is_none() || d.conditions.iter().any(|c| c.reason == "ResizeInvalid"),
            "{d:?}"
        );
    }

    /// A create round that began before its disk was deleted (its VM's
    /// deletion took it) neither makes the file nor writes the record
    /// back. It used to write it back, and the disk was then left Missing
    /// for good (#892).
    #[tokio::test]
    async fn a_create_round_doesnt_bring_back_a_deleted_disk() {
        let dir = tempfile::tempdir().unwrap();
        let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
        let mut d = Disk::new(
            "dc".into(),
            "dc".into(),
            "p".into(),
            DiskFormat::Raw,
            4 << 20,
            DiskOrigin::Blank,
        );
        d.phase = DiskPhase::Pending;
        d.create = Some(crate::images::DiskCreateSpec {
            size_bytes: Some(4 << 20),
            extend_root: None,
        });
        m.images.put_disk(&d).unwrap();
        let path = m.images.disk_path(&d);

        // The round read the disk; then the VM's deletion took the record.
        let began = m.images.get_disk("dc").unwrap();
        m.store
            .commit(crate::store::Commit {
                delete_disks: vec!["dc"],
                ..Default::default()
            })
            .unwrap();
        m.images.uncache_disk("dc");
        m.create_round(began).await.unwrap();

        assert!(
            matches!(m.images.get_disk("dc"), Err(ImageError::NotFound(_))),
            "the record stays gone: {:?}",
            m.images.get_disk("dc")
        );
        assert!(!path.exists(), "no file made for it: {}", path.display());
    }

    /// A manager on a temporary database, with ready disk `id`, being
    /// deleted, whose file can't be removed: a directory is in its place.
    fn stuck(dir: &std::path::Path, id: &str) -> (std::sync::Arc<VmManager>, std::path::PathBuf) {
        let m = VmManager::with_db_path(dir.join("t.db")).unwrap();
        let mut d = Disk::new(
            id.into(),
            id.into(),
            "p".into(),
            DiskFormat::Raw,
            4 << 20,
            DiskOrigin::Blank,
        );
        d.phase = DiskPhase::Ready;
        m.images.put_disk(&d).unwrap();
        let path = m.images.disk_path(&d);
        std::fs::create_dir_all(&path).unwrap();
        (m, path)
    }

    fn ready_reason(m: &VmManager, id: &str) -> (String, String) {
        let d = m.images.get_disk(id).unwrap();
        let c = d.conditions.iter().find(|c| c.kind == "Ready").unwrap();
        (c.reason.clone(), c.message.clone())
    }

    /// A deleted disk whose storage can't be removed keeps its record, with
    /// why, written and noted once however often it is tried; it can't be
    /// used meanwhile; and it goes once its storage does (S42, S44, #994).
    #[tokio::test]
    async fn a_deleted_disk_stays_until_its_storage_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (m, path) = stuck(dir.path(), "dd");
        m.delete_disk("dd").await.unwrap();
        let first = m.images.get_disk("dd").unwrap();
        assert!(first.deletion_requested_at.is_some());
        assert!(delete_failed(&first), "{:?}", first.conditions);
        assert!(ready_reason(&m, "dd").1.contains("couldn't be removed"));

        // It can't be given to a VM.
        let e = m
            .attachable_disk_in(&Default::default(), "dd", "p", None)
            .unwrap_err();
        assert!(e.to_string().contains("is being deleted"), "{e}");

        // Not again before its wait is up, however often it is queued.
        let left = m.reconcile_disk("dd").await.unwrap().unwrap();
        assert!(left <= DELETE_RETRY_FIRST, "{left:?}");
        // Asked again: tried at once, and nothing new is written.
        for _ in 0..3 {
            m.delete_disk("dd").await.unwrap();
        }
        assert_eq!(m.images.get_disk("dd").unwrap(), first);
        let events = m.object_events("disk", "dd").unwrap();
        let failed = events.iter().filter(|e| e.reason == DELETE_FAILED).count();
        assert_eq!(failed, 1, "{events:?}");

        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"data").unwrap();
        m.delete_disk("dd").await.unwrap();
        assert!(matches!(
            m.images.get_disk("dd"),
            Err(ImageError::NotFound(_))
        ));
        assert!(!path.exists(), "its file went too");
    }

    /// A ready disk on `local` whose move to another datastore left
    /// something there that can't be removed: a directory in its place.
    fn left(dir: &std::path::Path, id: &str) -> (std::sync::Arc<VmManager>, std::path::PathBuf) {
        let (m, path) = stuck(dir, id);
        let mut d = m.images.get_disk(id).unwrap();
        d.datastore = "ds-gone".into();
        d.left_behind = vec![LeftBehind {
            datastore: "local".into(),
            node: None,
            by: m.local_node_id(),
            format: d.format,
            failed: None,
            purge: false,
        }];
        m.images.put_disk(&d).unwrap();
        (m, path)
    }

    /// What a move left stays named until it is gone, with why, noted once;
    /// then the record forgets it (S54).
    #[tokio::test]
    async fn an_old_copy_stays_named_until_it_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (m, path) = left(dir.path(), "dl");
        let again = |m: &VmManager| {
            for w in m.disk_retry.lock().unwrap().values_mut() {
                w.0 = std::time::Instant::now();
            }
        };
        for _ in 0..3 {
            let wait = m.left_behind_round("dl").await.unwrap();
            assert!(wait.is_some());
            again(&m);
        }
        let d = m.images.get_disk("dl").unwrap();
        assert!(d.left_behind[0].failed.is_some(), "{:?}", d.left_behind);
        let reasons = |m: &VmManager| {
            let e = m.object_events("disk", "dl").unwrap();
            e.iter().map(|e| e.reason.clone()).collect::<Vec<_>>()
        };
        assert_eq!(reasons(&m), ["OldCopyNotRemoved"]);

        // Its deletion waits for it, and then says so; its record is all
        // that names the old copy, so nothing takes the record.
        let mut asked = d.clone();
        asked.deletion_requested_at = Some(crate::tenancy::now());
        m.images.put_disk(&asked).unwrap();
        assert!(m.delete_round(asked.clone()).await.unwrap().is_some());
        assert!(!delete_failed(&m.images.get_disk("dl").unwrap()));
        asked.deletion_requested_at = Some(1);
        m.images.put_disk(&asked).unwrap();
        m.delete_round(asked.clone()).await.unwrap();
        assert!(
            ready_reason(&m, "dl")
                .1
                .contains("old copy on datastore local")
        );
        assert!(m.images.remove_disk_storage(&asked).is_err());
        m.images.put_disk(&d).unwrap();

        // Gone after all: a file there is removed, and the record forgets it.
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"old").unwrap();
        again(&m);
        assert_eq!(m.left_behind_round("dl").await.unwrap(), None);
        assert!(!path.exists());
        assert!(m.images.get_disk("dl").unwrap().left_behind.is_empty());
        assert_eq!(reasons(&m).last().unwrap(), "OldCopyRemoved");
        assert!(m.disk_retry.lock().unwrap().is_empty());
    }

    /// A control plane that stopped between a move's record and the old
    /// copy's removal removes it when it is back (S54).
    #[tokio::test]
    async fn an_old_copy_goes_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (m, path) = left(dir.path(), "dm");
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"old").unwrap();
        drop(m);
        let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
        m.left_behind_round("dm").await.unwrap();
        assert!(!path.exists());
        assert!(m.images.get_disk("dm").unwrap().left_behind.is_empty());
    }

    /// What is where the disk lives, or is going, is never taken for an old
    /// copy, whether the host names its node or not; nor what is another
    /// node's to remove (S54).
    #[tokio::test]
    async fn the_disks_own_file_is_never_an_old_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (m, path) = left(dir.path(), "dn");
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"data").unwrap();
        let away = m.images.get_disk("dn").unwrap();
        let mut back = away.clone();
        back.datastore = "local".into();
        let mut named = back.clone();
        named.node = Some(m.local_node_id());
        let mut coming = away.clone();
        coming.moving = Some(MoveSpec {
            datastore: "local".into(),
            node: Some(m.local_node_id()),
            ..spec(&moving(false))
        });
        let mut anothers = away.clone();
        anothers.left_behind[0].by = "node-z".into();
        for d in [back, named, coming, anothers] {
            m.images.put_disk(&d).unwrap();
            m.left_behind_round("dn").await.unwrap();
            assert!(path.exists(), "{d:?}");
            assert_eq!(m.images.get_disk("dn").unwrap(), d, "unchanged");
        }
        // Changed between the look and the lock: left alone.
        let l = away.left_behind[0].clone();
        assert!(
            m.images
                .remove_left_behind(&away, &l, || Ok(false))
                .is_err()
        );
        assert!(path.exists());
    }

    /// The waits between tries double, up to five minutes.
    #[tokio::test]
    async fn a_failed_deletion_waits_longer_each_time() {
        let dir = tempfile::tempdir().unwrap();
        let (m, _path) = stuck(dir.path(), "dw");
        m.delete_disk("dw").await.unwrap();
        let mut waits = vec![];
        for _ in 0..8 {
            // Its wait is up.
            m.disk_retry.lock().unwrap().get_mut("dw").unwrap().0 = std::time::Instant::now();
            let d = m.images.get_disk("dw").unwrap();
            waits.push(m.delete_round(d).await.unwrap().unwrap().as_secs());
        }
        assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300, 300]);
    }

    /// A control plane that stopped before the storage was gone, or between
    /// the storage and the record, finishes the deletion when it is back.
    #[tokio::test]
    async fn a_deletion_goes_on_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (m, path) = stuck(dir.path(), "dr");
        m.delete_disk("dr").await.unwrap();
        assert_eq!(ready_reason(&m, "dr").0, DELETE_FAILED);
        drop(m);
        // Its storage is gone already: that counts as removed.
        std::fs::remove_dir(&path).unwrap();
        let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
        assert!(m.images.get_disk("dr").is_ok(), "the record outlived it");
        m.reconcile_disk("dr").await.unwrap();
        assert!(m.images.get_disk("dr").is_err());
    }

    /// Giving up is for a disk whose deletion has failed: it drops the
    /// record, says what is left, and leaves it (S45).
    #[tokio::test]
    async fn giving_up_leaves_the_storage_of_a_failed_deletion_only() {
        let dir = tempfile::tempdir().unwrap();
        let (m, path) = stuck(dir.path(), "da");
        let e = m.abandon_disk("da").await.unwrap_err().to_string();
        assert!(e.contains("is not being deleted"), "{e}");
        let mut d = m.images.get_disk("da").unwrap();
        d.deletion_requested_at = Some(1);
        m.images.put_disk(&d).unwrap();
        let e = m.abandon_disk("da").await.unwrap_err().to_string();
        assert!(e.contains("hasn't failed"), "{e}");
        assert!(m.images.get_disk("da").is_ok());

        m.delete_disk("da").await.unwrap();
        let left = m.abandon_disk("da").await.unwrap();
        assert_eq!(left, path.display().to_string());
        assert!(m.images.get_disk("da").is_err());
        assert!(path.exists(), "left where it is");
        assert!(m.object_events("disk", "da").unwrap().is_empty());
    }

    /// A round whose try fails after the record went (given up elsewhere)
    /// doesn't write it back.
    #[tokio::test]
    async fn a_failed_deletion_doesnt_bring_back_a_dropped_record() {
        let dir = tempfile::tempdir().unwrap();
        let (m, _path) = stuck(dir.path(), "dg");
        let mut d = m.images.get_disk("dg").unwrap();
        d.deletion_requested_at = Some(1);
        m.images.put_disk(&d).unwrap();
        m.store
            .commit(Commit {
                delete_disks: vec!["dg"],
                ..Default::default()
            })
            .unwrap();
        m.images.uncache_disk("dg");
        assert_eq!(m.delete_round(d).await.unwrap(), None);
        assert!(m.images.get_disk("dg").is_err());
    }

    /// A round after a cancel (spec/34-operations.md D26): pending, it ends
    /// without copying; copying, the stopped copy ends it; after the
    /// rename (the copy in place), the move finishes, whether the round
    /// sees the cancel before it copies or after.
    #[test]
    fn a_round_after_a_cancel() {
        let asked = moving(true);
        let not_placed = || Ok(false);
        let placed = || Ok(true);
        // No cancel: copy, whatever is there.
        assert_eq!(
            before_copy(&spec(&moving(false)), not_placed),
            MoveNext::Copy
        );
        // Pending (or the copy left part way by a restart): ended here.
        assert_eq!(before_copy(&spec(&asked), not_placed), MoveNext::Cancelled);
        // Renamed into place before the cancel was seen: finished.
        assert_eq!(before_copy(&spec(&asked), placed), MoveNext::Copy);
        // Where the copy is can't be told: not ended on a guess.
        assert_eq!(
            before_copy(&spec(&asked), || Err(ImageError::Io("down".into()))),
            MoveNext::LookAgain
        );

        // Copying when the cancel came (the round began without it): the
        // stopped copy ends the move cancelled, not failed.
        let began = spec(&moving(false));
        let stopped = Err(ImageError::Stopped("qemu-img was stopped".into()));
        assert_eq!(after_copy(&asked, &began, &stopped), MoveNext::Cancelled);
        // Waiting for its image, then cancelled: cancelled too.
        let pending = Err(ImageError::NotReady("not there yet".into()));
        assert_eq!(after_copy(&asked, &began, &pending), MoveNext::Cancelled);
        // The copy renamed into place: the point of no return.
        assert_eq!(after_copy(&asked, &began, &Ok(())), MoveNext::Moved);

        // Without a cancel, as before.
        let not_asked = moving(false);
        assert_eq!(after_copy(&not_asked, &began, &Ok(())), MoveNext::Moved);
        assert_eq!(
            after_copy(&not_asked, &began, &pending),
            MoveNext::Pending("not there yet".into())
        );
        assert!(matches!(
            after_copy(&not_asked, &began, &Err(ImageError::Io("disk full".into()))),
            MoveNext::Failed(m) if m == "disk full"
        ));
        // The move gone or another one meanwhile: look again.
        let mut other = moving(true);
        other.moving.as_mut().unwrap().datastore = "ds-other".into();
        assert_eq!(after_copy(&other, &began, &stopped), MoveNext::LookAgain);
        let mut ended = asked.clone();
        ended.end_move();
        assert_eq!(after_copy(&ended, &began, &Ok(())), MoveNext::LookAgain);
        assert!(ended.operation.is_none());
    }

    /// The mover's progress write (spec/34-operations.md D27): forwards
    /// only, on the same move with an operation and no cancel; it keeps
    /// what the leader wrote (a cancel's ask is the leader's to make), and
    /// drops `MovePending` (the copy is under way).
    #[test]
    fn a_progress_write_goes_forwards_on_the_same_move() {
        let mut d = moving(false);
        let began = spec(&d);
        crate::controller::vm::set_cond(
            &mut d.conditions,
            "Ready",
            Tristate::False,
            "MovePending",
            "waiting",
        );
        let w = with_progress(&d, &began, 4096).unwrap();
        assert_eq!(w.moving.as_ref().unwrap().bytes, 4096);
        assert!(w.conditions.is_empty(), "{:?}", w.conditions);
        assert!(with_progress(&w, &began, 4096).is_none(), "not forwards");
        assert!(with_progress(&w, &began, 100).is_none(), "backwards");
        // The round began before an earlier count: still the same move.
        assert_eq!(
            with_progress(&w, &began, 8192)
                .unwrap()
                .moving
                .unwrap()
                .bytes,
            8192
        );
        // A cancel asked: no more progress.
        assert!(with_progress(&moving(true), &began, 8192).is_none());
        // Another move, none, or one without an operation (D30).
        let mut other = moving(false);
        other.moving.as_mut().unwrap().datastore = "ds-other".into();
        assert!(with_progress(&other, &began, 8192).is_none());
        let mut ended = moving(false);
        ended.end_move();
        assert!(with_progress(&ended, &began, 8192).is_none());
        let mut old = moving(false);
        old.moving.as_mut().unwrap().operation = None;
        let old_began = spec(&old);
        assert!(with_progress(&old, &old_began, 8192).is_none());
    }

    /// A move that waits (spec/34-operations.md O10): counted from when it
    /// began to wait, kept while it waits on; past the limit it fails, not
    /// at it.
    #[test]
    fn a_pending_move_fails_after_the_limit() {
        const T: u64 = 1_800_000_000;
        let d = moving(false);
        let (w, expired) = waiting(&d, "not there yet".into(), T, 3600);
        assert!(!expired);
        let c = w.conditions.iter().find(|c| c.kind == "Ready").unwrap();
        assert_eq!(
            (c.reason.as_str(), c.last_transition_at),
            ("MovePending", T)
        );
        // Waiting on, with another reason's message: since then still.
        let (w2, expired) = waiting(&w, "held".into(), T + 3600, 3600);
        assert!(!expired, "at the limit, not past it");
        let c = w2.conditions.iter().find(|c| c.kind == "Ready").unwrap();
        assert_eq!((c.message.as_str(), c.last_transition_at), ("held", T));
        let (_, expired) = waiting(&w2, "held".into(), T + 3601, 3600);
        assert!(expired);
        // A Ready condition of another reason, from long ago, doesn't count.
        let mut other = moving(false);
        crate::controller::vm::set_cond(
            &mut other.conditions,
            "Ready",
            Tristate::False,
            "SomethingElse",
            "old",
        );
        other.conditions[0].last_transition_at = 1;
        let (w, expired) = waiting(&other, "not there yet".into(), T, 3600);
        assert!(!expired);
        assert_eq!(w.conditions[0].last_transition_at, T);
        assert_eq!(duration_words(3600), "1 hour");
        assert_eq!(duration_words(7200), "2 hours");
        assert_eq!(duration_words(120), "2 minutes");
        assert_eq!(duration_words(5), "5 seconds");
    }
}
