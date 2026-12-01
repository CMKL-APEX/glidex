//! The disk controller (spec/12-reconciliation.md §10.1): makes pending
//! disks once their image is ready, applies resizes and extend-root
//! requests while no instance has the disk open, notices missing files,
//! clears an on-boot root grow once the guest ran it, and finishes
//! deletions.

use crate::controller::queue::Key;
use crate::controller::vm::set_cond;
use crate::images::{Disk, DiskOrigin, DiskPhase, ImageError, ImageStatus};
use crate::models::Tristate;
use crate::state::{VmManager, VmManagerError};
use crate::store::{Commit, Event, EventKind, event_key};
use std::time::Duration;

type Next = Result<Option<Duration>, VmManagerError>;

/// A disk that can't be made yet is tried again after this, then twice as
/// long each time, up to [`NOT_READY_MAX`].
const NOT_READY_FIRST: Duration = Duration::from_secs(3);
const NOT_READY_MAX: Duration = Duration::from_secs(60);

/// How often a mover looks for a cancel of the move it copies.
const CANCEL_LOOK: Duration = Duration::from_millis(500);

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

    /// One round for disk `id`.
    pub async fn reconcile_disk(&self, id: &str) -> Next {
        let Ok(disk) = self.images.get_disk(id) else {
            self.disk_retry.lock().unwrap().remove(id);
            return Ok(None);
        };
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
        if !self.is_local_disk(&disk) {
            return Ok(None);
        }

        // Deletion: record first, then the file (10-images.md §6.5).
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
            if self.images.busy_op(&disk.id).is_some() {
                return Ok(Some(Duration::from_secs(1)));
            }
            self.store.commit(Commit {
                delete_disks: vec![disk.id.as_str()],
                ..Default::default()
            })?;
            let _ = self.store.delete_events(&event_key("disk", &disk.id));
            self.images.uncache_disk(&disk.id);
            self.images.remove_disk_file(&disk);
            tracing::info!(disk = %disk.name, "disk deleted");
            return Ok(None);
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

    /// Copy the disk to its new datastore, record it there, remove the old
    /// file. Waits while a VM has it open or its image's copy isn't there
    /// yet; a copy that fails for good ends the move, the disk unchanged.
    /// A cancel (spec/34-operations.md D26) stops a copy in progress and
    /// ends the move the same way, unless the copy is in place already.
    async fn move_round(&self, disk: Disk, spec: crate::images::MoveSpec) -> Next {
        if self.cluster().is_some() && spec.mover != self.local_node_id() {
            return Ok(None);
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
        // While it copies, a cancel stops the copy (D26).
        let result = loop {
            tokio::select! {
                r = &mut copy => break r,
                _ = tokio::time::sleep(CANCEL_LOOK) => {
                    let asked = self
                        .images
                        .get_disk(&disk.id)
                        .ok()
                        .and_then(|d| d.moving)
                        .is_some_and(|m| m.cancel_asked && m.same_move(&spec));
                    if asked && !stop.asked() {
                        tracing::info!(disk = %d.name, "the move was cancelled: stopping its copy");
                        stop.ask();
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
                // The old file, on the old datastore.
                self.images.remove_disk_file(&d);
                tracing::info!(disk = %d.name, from = %d.datastore, to = %spec.datastore, "disk moved");
                Ok(None)
            }
            MoveNext::Pending(e) => {
                if let (Err(ImageError::NotReady(_)), DiskOrigin::Image { image_id, .. }) =
                    (&result, &latest.origin)
                {
                    self.queue.add(Key::Image(image_id.clone()));
                }
                let mut w = latest;
                set_cond(
                    &mut w.conditions,
                    "Ready",
                    Tristate::False,
                    "MovePending",
                    e,
                );
                if w.conditions != disk.conditions {
                    self.images.put_disk(&w)?;
                }
                Ok(Some(Duration::from_secs(5)))
            }
            MoveNext::Failed(e) => {
                tracing::warn!(disk = %d.name, "moving the disk: {}", e);
                let mut w = latest;
                // The operation that follows the move ends with it
                // (spec/34-operations.md D24), from this write and its event.
                w.end_move();
                w.conditions
                    .retain(|c| !(c.kind == "Ready" && c.reason == "MovePending"));
                let msg = format!(
                    "it stays on datastore {}: {}",
                    self.datastore_name(&w.datastore),
                    e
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
                Ok(None)
            }
        }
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
        let (mgr, d) = (self.images.clone(), disk.clone());
        let result = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            mgr.materialize(&d)
        })
        .await
        .map_err(|e| ImageError::Io(e.to_string()))?;
        // Keep any change made meanwhile (a claim by a VM, a deletion).
        let latest = self.images.get_disk(&disk.id).unwrap_or(disk.clone());
        match result {
            Ok(out) => {
                self.disk_retry.lock().unwrap().remove(&disk.id);
                let mut d = out.disk;
                d.attached_to = latest.attached_to.clone();
                d.deletion_requested_at = latest.deletion_requested_at;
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
        let stored = self.images.get_disk(&disk.id)?;
        if stored.conditions != disk.conditions
            || stored.phase != disk.phase
            || stored.resize != disk.resize
        {
            // Keep a claim or deletion written meanwhile.
            disk.attached_to = stored.attached_to;
            disk.deletion_requested_at = stored.deletion_requested_at;
            self.images.put_disk(&disk)?;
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
        });
        d
    }

    fn spec(d: &Disk) -> MoveSpec {
        d.moving.clone().unwrap()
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
}
