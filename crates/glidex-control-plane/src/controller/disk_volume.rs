//! A disk's move onto hyperstor from a file or an LVM volume, and off it
//! (spec/24-storage.md §8.6). Onto it is the work of two nodes that meet
//! only in the disk's record:
//! - **the leader**, whose server holds glidex's hyperstor identity, makes
//!   the volume ([`MoveSpec::volume_made`]), and removes it again and ends
//!   the move if that won't happen;
//! - **the mover**, the node with the file, attaches the volume to its own
//!   `hyperstor-vhost`, copies, reads everything back, and records the disk
//!   on hyperstor while it still holds the volume. If it can't, it lets go
//!   and says so ([`MoveSpec::stopped`]).
//!
//! No finished copy is ever found, only made: a mover that starts again
//! copies again from the beginning (S51), and the source goes only after
//! one run has copied it, read it back and recorded the switch (S52, S53).
//!
//! Off it, the mover does everything but delete the volume it leaves, which
//! a server does from `left_behind`. What it has made at the destination is
//! its own until the switch is recorded, and a run that starts again makes
//! it again.

use super::disk::{
    MOVE_PENDING_LIMIT_SECS, MoveNext, Next, PROGRESS_EVERY, after_copy, duration_words, waiting,
    with_progress,
};
use crate::datastore::VolumeBinding;
use crate::datastore::hyperstor::{HyperstorDriver, volume_id};
use crate::images::qemu_img::{self, DiskFormat, Stop};
use crate::images::{Disk, ImageError, ImageManager, LeftBehind, MoveSpec, MoveStopped};
use crate::state::{VmManager, VmManagerError};
use crate::store::{Event, EventKind};
use glidex_volume_nbd::{Bridge, Options};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

/// How often the mover looks for a cancel, and at its copy's progress.
const LOOK: Duration = Duration::from_millis(500);

/// How long a mover that has copied and checked a disk tries to record it
/// (the leader may be changing) before it lets go and starts again.
const SWITCH_LIMIT: Duration = Duration::from_secs(300);

/// What a hyperstor volume's size is a multiple of.
const VOLUME_BLOCK: u64 = 4096;

const SOON: Duration = Duration::from_secs(1);
const LATER: Duration = Duration::from_secs(5);

/// How far a copy is, as its thread says it.
#[derive(Default)]
struct Progress {
    bytes: AtomicU64,
    checking: AtomicBool,
}

/// Why the move of `d` is to stop: cancelled (`None`), or its disk is being
/// deleted, as a VM's own is with the VM.
fn dropped(d: &Disk) -> Option<Option<String>> {
    if d.moving.as_ref().is_some_and(|m| m.cancel_asked) {
        return Some(None);
    }
    d.deletion_requested_at
        .map(|_| Some("the disk is being deleted".to_string()))
}

fn volume_size(d: &Disk) -> u64 {
    d.size_bytes.next_multiple_of(VOLUME_BLOCK)
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ImageError> + Send + 'static,
) -> Result<T, ImageError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ImageError::Io(e.to_string()))?
}

/// A directory for one copy's NBD socket, ours alone, and no other copy's:
/// a `qemu-img` that found another's would write to its volume.
fn socket_dir(disk: &str) -> Result<tempfile::TempDir, ImageError> {
    let moves = crate::paths::run_dir().join("moves");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&moves)
        .and_then(|()| {
            tempfile::Builder::new()
                .prefix(&format!("{disk}-"))
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in(&moves)
        })
        .map_err(|e| ImageError::Io(format!("{}: {e}", moves.display())))
}

/// A bridge to the volume at the vhost-user socket `socket`, which must have
/// `size` bytes. The service not answering is [`ImageError::NotReady`].
fn bridge_to(socket: &Path, dir: &Path, size: u64) -> Result<Bridge, ImageError> {
    let bridge = Bridge::start(socket, dir, Options::default()).map_err(|e| match e {
        // This node's own, which waiting doesn't mend.
        glidex_volume_nbd::Error::Socket { .. } => ImageError::Io(e.to_string()),
        e => ImageError::NotReady(e.to_string()),
    })?;
    if bridge.size() != size {
        return Err(ImageError::Io(format!(
            "its volume has {} bytes, not {size}",
            bridge.size()
        )));
    }
    Ok(bridge)
}

/// Copies the disk file or device `path` onto the volume at the vhost-user
/// socket `socket`, and reads it back. On success nothing written through
/// `socket` can still be on its way. The volume going away is
/// [`ImageError::NotReady`]: the move waits for it.
fn copy_and_compare(
    (path, format): (&Path, DiskFormat),
    socket: &Path,
    dir: &Path,
    size: u64,
    progress: &Arc<Progress>,
) -> Result<(), ImageError> {
    let bridge = bridge_to(socket, dir, size)?;
    let copied = (|| {
        let image = bridge.image();
        let p = progress.clone();
        let told: qemu_img::Progress =
            Arc::new(move |share| p.bytes.store((share * size as f64) as u64, Relaxed));
        qemu_img::convert_onto_volume(path, format, &image, &told)?;
        bridge
            .flush()
            .map_err(|e| ImageError::NotReady(e.to_string()))?;
        progress.bytes.store(size, Relaxed);
        progress.checking.store(true, Relaxed);
        qemu_img::compare_with_volume(path, format, &image)
            .map_err(|e| e.context("reading back what was copied"))
    })();
    let gone = bridge.failure();
    let closed = bridge.close();
    match (copied, gone) {
        (Err(e @ ImageError::Stopped(_)), _) => Err(e),
        (_, Some(why)) => Err(ImageError::NotReady(format!("its volume: {why}"))),
        (Err(e), None) => Err(e),
        (Ok(()), None) => closed.map_err(|e| ImageError::NotReady(e.to_string())),
    }
}

/// One run of the mover's copy of the volume of `src` to where `dst`, its
/// moved record, says: put in place there whole, and on stable storage. On
/// success the volume stays attached, held until the switch is recorded
/// (S52); on any error it is let go, and nothing new is in place.
fn copy_off(
    images: &ImageManager,
    hs: &HyperstorDriver,
    src: &Disk,
    dst: &Disk,
) -> Result<(), ImageError> {
    let dir = socket_dir(&src.id)?;
    hs.detach_forced(src)?;
    let VolumeBinding::VhostUserBlk { socket, .. } = hs.attach_moving(src)? else {
        return Err(ImageError::Io("hyperstor gave no vhost-user socket".into()));
    };
    let r = bridge_to(Path::new(&socket), dir.path(), volume_size(src)).and_then(|bridge| {
        let intact = || match bridge.failure() {
            Some(why) => Err(ImageError::NotReady(format!("its volume: {why}"))),
            None => Ok(()),
        };
        let copied = images.copy_from_volume(dst, &bridge.image(), bridge.size(), &intact);
        match copied {
            Ok(()) | Err(ImageError::Stopped(_)) => copied,
            // What the tool says of it is only that a read failed.
            Err(e) => Err(intact().err().unwrap_or(e)),
        }
    });
    if r.is_err() {
        let_go(hs, src);
    }
    r
}

/// One run of the mover's copy of `src` onto its volume `dst`. On success
/// the volume stays attached, held until the switch is recorded (S52); on
/// any error it is let go.
fn copy_onto(
    images: &ImageManager,
    hs: &HyperstorDriver,
    src: &Disk,
    dst: &Disk,
    progress: &Arc<Progress>,
) -> Result<(), ImageError> {
    let from = images.driver(src)?;
    let _lock = from.lock(src)?;
    let path = from.tool_binding(src)?.path().to_path_buf();
    let dir = socket_dir(&src.id)?;
    // An earlier run's, which may have writes on their way.
    hs.detach_forced(dst)?;
    let VolumeBinding::VhostUserBlk { socket, .. } = hs.attach_moving(dst)? else {
        return Err(ImageError::Io("hyperstor gave no vhost-user socket".into()));
    };
    let r = copy_and_compare(
        (&path, src.format),
        Path::new(&socket),
        dir.path(),
        volume_size(src),
        progress,
    );
    if r.is_err() {
        let_go(hs, dst);
    }
    r
}

/// Detaches `dst`'s volume, which is no disk's yet. Should that fail, the
/// node's datastore probe does it later.
fn let_go(hs: &HyperstorDriver, dst: &Disk) {
    if let Err(e) = hs.detach_forced(dst) {
        tracing::warn!(disk = %dst.name, "letting go of the move's volume: {e}");
    }
}

/// [`let_go`], off the runtime's workers.
async fn let_go_now(hs: Arc<HyperstorDriver>, dst: Disk) {
    let _ = tokio::task::spawn_blocking(move || let_go(&hs, &dst)).await;
}

/// What became of recording a move done ([`VmManager::record_switch`]).
enum Switch {
    Recorded,
    /// The move is to stop instead, [`dropped`]'s why.
    Stop(Option<String>),
    /// The volume is let go: to be copied again, after this long.
    Again(Duration),
}

impl VmManager {
    /// One round of a move onto hyperstor (§8.6): the leader's part or the
    /// mover's, whichever is next; nothing when that is another node's.
    pub(super) async fn volume_move_round(&self, disk: Disk, spec: MoveSpec) -> Next {
        let leads = self.store.database().can_write();
        let moves = self.cluster().is_none() || spec.mover == self.local_node_id();
        match (&spec.stopped, spec.volume_made) {
            (Some(s), _) if leads => {
                let failed = s.failed.clone();
                self.end_volume_move(&disk.id, &spec, failed).await
            }
            (None, Some(false)) if leads => self.make_move_volume(disk, spec).await,
            (None, Some(true)) if moves => self.copy_onto_volume(disk, spec).await,
            _ => Ok(None),
        }
    }

    /// Datastore `id`'s driver on this node, if it is on hyperstor.
    pub(super) fn volume_driver(&self, id: &str) -> Option<Arc<HyperstorDriver>> {
        let ds = crate::datastore::record::find(&self.store.database(), id).ok()??;
        self.images.hyperstor_driver(&ds).map(Arc::new)
    }

    fn move_driver(&self, spec: &MoveSpec) -> Result<Arc<HyperstorDriver>, ImageError> {
        self.volume_driver(&spec.datastore).ok_or_else(|| {
            ImageError::Io(format!("datastore {} isn't on hyperstor", spec.datastore))
        })
    }

    /// Whether the move `spec` of disk `id`, before it has a volume or once
    /// it is to end, is still this server's to act on. Asked right before
    /// each removal: a server that lost the lead while it worked must not
    /// remove what has become a disk.
    fn leads_move(&self, id: &str, spec: &MoveSpec) -> impl Fn() -> bool + Send + 'static {
        let (images, db) = (self.images.clone(), self.store.database());
        let (id, spec) = (id.to_string(), spec.clone());
        move || {
            db.can_write()
                && images.get_disk(&id).is_ok_and(|d| {
                    d.moving.as_ref().is_some_and(|m| {
                        m.same_move(&spec)
                            && m.volume_made == spec.volume_made
                            && m.stopped == spec.stopped
                    })
                })
        }
    }

    /// The leader makes the volume, then says so in the record. Nothing
    /// writes to it before, so one that an earlier try made, whose mark
    /// wasn't recorded, is made anew.
    async fn make_move_volume(&self, disk: Disk, spec: MoveSpec) -> Next {
        if let Some(why) = dropped(&disk) {
            return self.end_volume_move(&disk.id, &spec, why).await;
        }
        let made = match self.move_driver(&spec) {
            Ok(hs) => {
                let dst = self.images.moved_record(&disk, &spec);
                let (size, still) = (volume_size(&disk), self.leads_move(&disk.id, &spec));
                blocking(move || hs.make_for_move(&dst, size, &still)).await
            }
            Err(e) => Err(e),
        };
        let why = {
            // Against the cancel's write, and a mover's on this member.
            let _vms = self.vms.write().await;
            let mut latest = self.images.get_disk(&disk.id)?;
            let Some(m) = latest.moving.as_mut().filter(|m| m.same_move(&spec)) else {
                return Ok(Some(SOON));
            };
            match made {
                Ok(()) => {
                    if !m.cancel_asked {
                        m.volume_made = Some(true);
                        latest
                            .conditions
                            .retain(|c| !(c.kind == "Ready" && c.reason == "MovePending"));
                        self.images.put_disk(&latest)?;
                        tracing::info!(disk = %disk.name, to = %spec.datastore, mover = %spec.mover, "made the volume the disk moves onto");
                    }
                    return Ok(Some(Duration::from_millis(100)));
                }
                Err(ImageError::Stopped(_)) => return Ok(Some(SOON)),
                Err(ImageError::NotReady(why) | ImageError::Busy(why)) => {
                    match self.volume_move_waits(&latest, why)? {
                        Some(why) => why,
                        None => return Ok(Some(LATER)),
                    }
                }
                Err(e) => e.to_string(),
            }
        };
        self.end_volume_move(&disk.id, &spec, Some(why)).await
    }

    /// Writes on `latest` that its move waits, `why`. Past the limit
    /// (spec/34-operations.md O10), why it fails instead.
    fn volume_move_waits(
        &self,
        latest: &Disk,
        why: String,
    ) -> Result<Option<String>, VmManagerError> {
        let limit = MOVE_PENDING_LIMIT_SECS;
        let (w, expired) = waiting(latest, why.clone(), crate::tenancy::now(), limit);
        if expired {
            let to = latest
                .moving
                .as_ref()
                .map(|m| self.datastore_name(&m.datastore))
                .unwrap_or_default();
            return Ok(Some(format!(
                "it waited more than {} to copy to datastore {to}: {why}",
                duration_words(limit)
            )));
        }
        if w.conditions != latest.conditions {
            self.images.put_disk(&w)?;
        }
        Ok(None)
    }

    /// The leader ends a move that won't happen, cancelled or `failed`: the
    /// volume goes, for good (S25). When it can't go now, the move ends all
    /// the same, since the disk is usable where it is, and the volume stays
    /// named in `left_behind` until it is gone (S59).
    async fn end_volume_move(&self, id: &str, spec: &MoveSpec, failed: Option<String>) -> Next {
        let disk = self.images.get_disk(id)?;
        let gone = match self.move_driver(spec) {
            Ok(hs) => {
                let dst = self.images.moved_record(&disk, spec);
                let still = self.leads_move(id, spec);
                blocking(move || hs.discard_for_move(&dst, &still)).await
            }
            Err(e) => Err(e),
        };
        let _vms = self.vms.write().await;
        let mut latest = self.images.get_disk(id)?;
        if !latest.moving.as_ref().is_some_and(|m| m.same_move(spec)) {
            return Ok(Some(SOON));
        }
        match gone {
            Ok(()) => {}
            Err(ImageError::Stopped(_)) => return Ok(Some(SOON)),
            Err(e) => {
                tracing::warn!(disk = %latest.name, "removing the volume of a move that ended: {e}");
                latest.left_behind.push(LeftBehind {
                    datastore: spec.datastore.clone(),
                    node: None,
                    by: self.local_node_id(),
                    format: DiskFormat::Raw,
                    failed: Some(e.to_string()),
                    purge: true,
                });
            }
        }
        match failed {
            Some(why) => {
                tracing::warn!(disk = %latest.name, "moving the disk: {why}");
                self.end_failed_move(latest, &why)?;
            }
            None => {
                self.end_cancelled_move(latest)?;
            }
        }
        Ok(Some(SOON))
    }

    /// The mover: copies, reads back and records the switch, or says that
    /// it stopped.
    async fn copy_onto_volume(&self, disk: Disk, spec: MoveSpec) -> Next {
        let hs = self.move_driver(&spec)?;
        let dst = self.images.moved_record(&disk, &spec);
        if let Some(why) = dropped(&disk) {
            return self.stop_volume_move(&spec, hs, dst, why).await;
        }
        let Ok((src, guard)) = self.begin_disk_op(&disk.id, "move").await else {
            return Ok(Some(LATER));
        };
        let (stop, progress) = (Stop::default(), Arc::new(Progress::default()));
        let mut copy = {
            let (images, hs, dst) = (self.images.clone(), hs.clone(), dst.clone());
            let (stop, progress) = (stop.clone(), progress.clone());
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                qemu_img::stoppable(&stop, || copy_onto(&images, &hs, &src, &dst, &progress))
            })
        };
        let mut recorded = tokio::time::Instant::now();
        let mut checking = spec.checking;
        let result = loop {
            tokio::select! {
                r = &mut copy => break r.map_err(|e| ImageError::Io(e.to_string()))?,
                _ = tokio::time::sleep(LOOK) => {
                    let Ok(now) = self.images.get_disk(&disk.id) else {
                        // Its record gone: nothing to copy for.
                        stop.ask();
                        continue;
                    };
                    if dropped(&now).is_some() {
                        stop.ask();
                        continue;
                    }
                    let reads_back = progress.checking.load(Relaxed);
                    if reads_back != checking || recorded.elapsed() >= PROGRESS_EVERY {
                        recorded = tokio::time::Instant::now();
                        let bytes = progress.bytes.load(Relaxed);
                        match self.record_volume_progress(&disk.id, &spec, bytes, reads_back).await {
                            Ok(()) => checking = reads_back,
                            // The leader refuses one that crossed its cancel.
                            Err(e) => tracing::debug!(disk = %disk.name, "recording the move's progress: {e}"),
                        }
                    }
                }
            }
        };
        let why = {
            let _vms = self.vms.read().await;
            let latest = match self.images.get_disk(&disk.id) {
                Ok(d) => d,
                Err(e) => {
                    drop(_vms);
                    let_go_now(hs, dst).await;
                    return Err(e.into());
                }
            };
            match (dropped(&latest), after_copy(&latest, &spec, &result)) {
                (_, MoveNext::LookAgain) => {
                    drop(_vms);
                    let_go_now(hs, dst).await;
                    return Ok(Some(SOON));
                }
                (Some(why), _) => why,
                (None, MoveNext::Pending(why)) => match self.volume_move_waits(&latest, why)? {
                    Some(why) => Some(why),
                    None => return Ok(Some(LATER)),
                },
                (None, MoveNext::Failed(why)) => Some(why),
                (None, _) => {
                    drop(_vms);
                    return match self
                        .record_switch(&disk.id, &spec, hs.clone(), dst.clone())
                        .await?
                    {
                        // Lets go of the volume first.
                        Switch::Recorded => self.left_behind_round(&disk.id).await,
                        Switch::Stop(why) => self.stop_volume_move(&spec, hs, dst, why).await,
                        Switch::Again(after) => Ok(Some(after)),
                    };
                }
            }
        };
        self.stop_volume_move(&spec, hs, dst, why).await
    }

    /// The mover's write of how far its copy is.
    async fn record_volume_progress(
        &self,
        id: &str,
        began: &MoveSpec,
        bytes: u64,
        checking: bool,
    ) -> Result<(), VmManagerError> {
        let _vms = self.vms.read().await;
        let latest = self.images.get_disk(id)?;
        let mut w = with_progress(&latest, began, bytes).unwrap_or_else(|| latest.clone());
        if let Some(m) = w
            .moving
            .as_mut()
            .filter(|m| m.same_move(began) && !m.cancel_asked && m.stopped.is_none())
        {
            m.checking = checking;
        }
        if w != latest {
            self.images.put_disk(&w)?;
        }
        Ok(())
    }

    /// The copy is whole: the mover records the disk where it has moved,
    /// still holding the volume at the move's one end, `held`'s, which is its
    /// proof that nobody else wrote to it (S52). Recorded, or to be stopped,
    /// it is held still.
    async fn record_switch(
        &self,
        id: &str,
        spec: &MoveSpec,
        hs: Arc<HyperstorDriver>,
        held: Disk,
    ) -> Result<Switch, VmManagerError> {
        let volume = volume_id(&held);
        let until = tokio::time::Instant::now() + SWITCH_LIMIT;
        loop {
            let holds = {
                let (hs, volume) = (hs.clone(), volume.clone());
                blocking(move || Ok(hs.held_volumes()?.contains(&volume))).await
            };
            let tried = {
                let _vms = self.vms.read().await;
                let latest = self.images.get_disk(id)?;
                if !latest.moving.as_ref().is_some_and(|m| m.same_move(spec)) {
                    if latest.datastore == spec.datastore && latest.moving.is_none() {
                        // Recorded by an earlier try whose answer was lost.
                        return Ok(Switch::Recorded);
                    }
                    drop(_vms);
                    let_go_now(hs, held).await;
                    return Ok(Switch::Again(SOON));
                }
                if let Some(why) = dropped(&latest) {
                    return Ok(Switch::Stop(why));
                }
                match holds {
                    Ok(true) => {
                        let mut moved = self.images.moved_record(&latest, spec);
                        moved.size_bytes = volume_size(&latest);
                        moved
                            .conditions
                            .retain(|c| !(c.kind == "Ready" && c.reason == "MovePending"));
                        let to = self.datastore_name(&spec.datastore);
                        self.put_disk_with_event(
                            &moved,
                            Some(Event::new(
                                "controller",
                                EventKind::Normal,
                                "Moved",
                                format!("now on datastore {to}"),
                            )),
                        )
                        .map(|()| {
                            tracing::info!(disk = %latest.name, from = %latest.datastore, to = %spec.datastore, "disk moved");
                        })
                        .map_err(|e| e.to_string())
                    }
                    Ok(false) => {
                        drop(_vms);
                        tracing::warn!(disk = %latest.name, "this node lost the moving disk's volume: copying it again");
                        let_go_now(hs, held).await;
                        return Ok(Switch::Again(LATER));
                    }
                    Err(e) => Err(e.to_string()),
                }
            };
            let Err(e) = tried else {
                return Ok(Switch::Recorded);
            };
            if tokio::time::Instant::now() >= until {
                tracing::warn!(disk = %held.name, "recording the disk's move: {e}; copying it again");
                let_go_now(hs, held).await;
                return Ok(Switch::Again(LATER));
            }
            tracing::warn!(disk = %held.name, "recording the disk's move: {e}; trying again");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// The mover stops: it lets go of the volume, then tells the leader,
    /// which removes it and ends the move.
    async fn stop_volume_move(
        &self,
        spec: &MoveSpec,
        hs: Arc<HyperstorDriver>,
        dst: Disk,
        failed: Option<String>,
    ) -> Next {
        let id = dst.id.clone();
        let_go_now(hs, dst).await;
        let _vms = self.vms.read().await;
        let mut latest = self.images.get_disk(&id)?;
        if let Some(m) = latest
            .moving
            .as_mut()
            .filter(|m| m.same_move(spec) && m.stopped.is_none())
        {
            m.stopped = Some(MoveStopped { failed });
            m.checking = false;
            latest
                .conditions
                .retain(|c| !(c.kind == "Ready" && c.reason == "MovePending"));
            self.images.put_disk(&latest)?;
        }
        Ok(Some(Duration::from_millis(100)))
    }

    /// One round of a move off hyperstor, all of it the mover's (§8.6).
    pub(super) async fn copy_off_volume(&self, disk: Disk, spec: MoveSpec) -> Next {
        if self.cluster().is_some() && spec.mover != self.local_node_id() {
            return Ok(None);
        }
        let hs = self.volume_driver(&disk.datastore).ok_or_else(|| {
            ImageError::Io(format!("datastore {} isn't on hyperstor", disk.datastore))
        })?;
        let Ok((src, guard)) = self.begin_disk_op(&disk.id, "move").await else {
            return Ok(Some(LATER));
        };
        // For as long as the copy's thread runs, and this round.
        let guard = Arc::new(guard);
        let dst = self.images.moved_record(&src, &spec);
        if let Some(why) = dropped(&src) {
            return self.end_move_off(&spec, hs, src, dst, why).await;
        }
        // An earlier run's copy is made again (S51): this node may have lost
        // the volume since, and with it the proof that nobody wrote to it.
        let result = match self.clear_move_copy(&spec, &dst).await {
            Ok(false) => return Ok(Some(LATER)),
            Ok(true) => {
                self.run_copy_off(&spec, &hs, &src, &dst, guard.clone())
                    .await?
            }
            Err(e) => Err(e),
        };
        let why = {
            let vms = self.vms.read().await;
            let latest = match self.images.get_disk(&disk.id) {
                Ok(d) => d,
                Err(e) => {
                    drop(vms);
                    let_go_now(hs, src).await;
                    return Err(e.into());
                }
            };
            match (dropped(&latest), after_copy(&latest, &spec, &result)) {
                (_, MoveNext::LookAgain) => {
                    drop(vms);
                    let_go_now(hs, src).await;
                    return Ok(Some(SOON));
                }
                (Some(why), _) => why,
                (None, MoveNext::Pending(why)) => match self.volume_move_waits(&latest, why)? {
                    Some(why) => Some(why),
                    None => return Ok(Some(LATER)),
                },
                (None, MoveNext::Failed(why)) => Some(why),
                (None, _) => {
                    drop(vms);
                    match self
                        .record_switch(&disk.id, &spec, hs.clone(), src.clone())
                        .await?
                    {
                        Switch::Recorded => {
                            drop(guard);
                            // Here, since the leader may have named a server
                            // to remove the volume already, and then the
                            // round below is nothing of this node's. Not
                            // before the leader has the switch (S52).
                            let settled = self.settled_disks();
                            if settled(&disk.id).is_ok() {
                                let_go_now(hs, src).await;
                            }
                            return self.left_behind_round(&disk.id).await;
                        }
                        Switch::Stop(why) => why,
                        Switch::Again(after) => return Ok(Some(after)),
                    }
                }
            }
        };
        self.end_move_off(&spec, hs, src, dst, why).await
    }

    /// Runs [`copy_off`] on a thread of its own, recording its progress,
    /// until it ends or the move is to stop.
    async fn run_copy_off(
        &self,
        spec: &MoveSpec,
        hs: &Arc<HyperstorDriver>,
        src: &Disk,
        dst: &Disk,
        guard: Arc<crate::images::BusyGuard>,
    ) -> Result<Result<(), ImageError>, VmManagerError> {
        let stop = Stop::default();
        let mut copy = {
            let (images, hs, stop) = (self.images.clone(), hs.clone(), stop.clone());
            let (src, dst) = (src.clone(), dst.clone());
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                qemu_img::stoppable(&stop, || copy_off(&images, &hs, &src, &dst))
            })
        };
        let mut recorded = tokio::time::Instant::now();
        loop {
            tokio::select! {
                r = &mut copy => return Ok(r.map_err(|e| ImageError::Io(e.to_string()))?),
                _ = tokio::time::sleep(LOOK) => {
                    // Its record gone: nothing to copy for.
                    if self.images.get_disk(&src.id).map_or(true, |d| dropped(&d).is_some()) {
                        stop.ask();
                    } else if recorded.elapsed() >= PROGRESS_EVERY {
                        recorded = tokio::time::Instant::now();
                        if let Some(written) = self.images.move_copy_written(dst)
                            // The leader refuses one that crossed its cancel.
                            && let Err(e) = self.record_move_progress(&src.id, spec, written).await
                        {
                            tracing::debug!(disk = %src.name, "recording the move's progress: {e}");
                        }
                    }
                }
            }
        }
    }

    /// Removes what an earlier run of this move put in place at `dst`, if
    /// anything. `false`: not now.
    ///
    /// Never the disk itself, which it is once the switch is recorded, and a
    /// mover back from a crash may not have heard that. So the cluster has
    /// to take a write first that says the move still goes on: from then on
    /// only this node can end it.
    async fn clear_move_copy(&self, spec: &MoveSpec, dst: &Disk) -> Result<bool, ImageError> {
        let there = {
            let (images, dst) = (self.images.clone(), dst.clone());
            blocking(move || images.move_copy_there(&dst)).await?
        };
        if !there {
            return Ok(true);
        }
        let goes_on = |d: &Disk| d.moving.as_ref().is_some_and(|m| m.same_move(spec));
        let said = {
            let _vms = self.vms.read().await;
            self.images
                .update_stored_disk(&dst.id, |d| goes_on(d).then_some(()))
        };
        match said {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(false),
            Err(e) => {
                tracing::warn!(disk = %dst.name, "asking whether its move still goes on: {e}");
                return Ok(false);
            }
        }
        // A write that is only queued says nothing yet.
        let settled = self.settled_disks();
        if !settled(&dst.id).is_ok_and(|d| d.as_ref().is_some_and(goes_on)) {
            return Ok(false);
        }
        let (images, dst) = (self.images.clone(), dst.clone());
        blocking(move || images.remove_move_copy(&dst)).await?;
        Ok(true)
    }

    /// The mover ends a move off hyperstor that won't happen, cancelled or
    /// `failed`: it lets go of the volume, which is still the disk, and
    /// removes what it made.
    async fn end_move_off(
        &self,
        spec: &MoveSpec,
        hs: Arc<HyperstorDriver>,
        src: Disk,
        dst: Disk,
        failed: Option<String>,
    ) -> Next {
        let id = src.id.clone();
        let_go_now(hs, src).await;
        let partial = {
            let (images, dst) = (self.images.clone(), dst.clone());
            blocking(move || images.discard_move_copy(&dst)).await
        };
        let cleared = self.clear_move_copy(spec, &dst).await;
        // As S59 for a volume: the disk is usable where it is, and what may
        // still be there stays named until it is gone, so that no later move
        // takes it for its own.
        let left = match cleared.and_then(|c| partial.map(|()| c)) {
            Ok(true) => None,
            Ok(false) => return Ok(Some(LATER)),
            Err(e) => {
                tracing::warn!(disk = %dst.name, "removing the copy of a move that ended: {e}");
                Some(LeftBehind {
                    datastore: spec.datastore.clone(),
                    node: spec.node.clone(),
                    by: self.local_node_id(),
                    format: dst.format,
                    failed: Some(e.to_string()),
                    purge: true,
                })
            }
        };
        let _vms = self.vms.read().await;
        let mut latest = self.images.get_disk(&id)?;
        if latest.moving.as_ref().is_some_and(|m| m.same_move(spec)) {
            latest.left_behind.extend(left);
            match failed {
                Some(why) => {
                    tracing::warn!(disk = %latest.name, "moving the disk: {why}");
                    self.end_failed_move(latest, &why)?;
                }
                None => {
                    self.end_cancelled_move(latest)?;
                }
            }
        }
        Ok(Some(SOON))
    }

    /// Lets go of the volume `disk` moved onto, should this node, its mover,
    /// still hold it: before the source goes, so that it is done after a
    /// restart too. Left alone once a VM here has the disk.
    pub(super) async fn let_go_of_moved(&self, disk: &Disk) -> Result<(), ImageError> {
        let ds = crate::datastore::record::find(&self.store.database(), &disk.datastore)
            .map_err(|e| ImageError::Io(e.to_string()))?;
        let Some(hs) = ds.and_then(|ds| self.images.hyperstor_driver(&ds)) else {
            return Ok(());
        };
        match self
            .begin_disk_op(&disk.id, "letting go of its volume")
            .await
        {
            Ok((d, guard)) => {
                blocking(move || {
                    let _guard = guard;
                    hs.detach(&d)
                })
                .await
            }
            Err(VmManagerError::Image(ImageError::InUse(_))) => Ok(()),
            Err(VmManagerError::Image(e)) => Err(e),
            Err(e) => Err(ImageError::Io(e.to_string())),
        }
    }
}

#[cfg(test)]
#[path = "disk_volume_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "disk_volume_off_tests.rs"]
mod off_tests;
