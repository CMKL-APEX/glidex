//! Datastores (spec/24-storage.md): where disks live, behind a driver.
//!
//! The built-in `local` datastore is each node's disk directory, through
//! [`file::FileDriver`]; disk records that name no datastore are on it. It
//! is never stored ([`record`]). Registered `dir` datastores (S2) are a
//! directory on each node, through the same driver.
//!
//! Like the disk operations that call it, everything here blocks.

pub mod file;
pub mod hyperstor;
#[cfg(any(test, feature = "test-kinds"))]
#[doc(hidden)]
pub mod hyperstor_fake;
pub mod lvm;
pub mod manage;
pub mod probe;
pub mod record;

use crate::images::qemu_img::DiskFormat;
use crate::images::{Disk, ImageError};
use std::path::Path;

/// The built-in datastore: each node's disk directory (spec/24-storage.md S3).
pub const LOCAL: &str = "local";

/// What a hypervisor, or a disk tool, needs to open a volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeBinding {
    /// A file in a file datastore.
    File {
        path: String,
        format: DiskFormat,
        /// qcow2 overlay on an image: the backend must allow backing
        /// files. Only ever set for disks glidex created.
        backing_files: bool,
        /// On a shared datastore: the file whose write lock says who has the
        /// volume open (spec/24-storage.md S16).
        lock: Option<String>,
    },
    /// A raw block device, `/dev/<vg>/<lv>` (spec/24-storage.md §11.1).
    Block { path: String },
    /// A hyperstor volume (spec/24-storage.md §11.2): served to the VM over
    /// vhost-user-blk at `socket` once staged; to the partition code it is
    /// the path `hyperstor://<map>/<volume>`, read and written through
    /// `hsctl` (`socket` is empty there).
    VhostUserBlk {
        socket: String,
        volume: String,
        map: String,
    },
}

impl VolumeBinding {
    /// Where a disk tool opens it: the file or device, or a hyperstor
    /// volume's `hyperstor://` path.
    pub fn path(&self) -> std::borrow::Cow<'_, Path> {
        match self {
            VolumeBinding::File { path, .. } | VolumeBinding::Block { path } => {
                std::borrow::Cow::Borrowed(Path::new(path))
            }
            VolumeBinding::VhostUserBlk { volume, map, .. } => {
                std::borrow::Cow::Owned(std::path::PathBuf::from(hyperstor::tool_path(map, volume)))
            }
        }
    }

    /// A vhost-user-blk socket the hypervisor connects to, once staged.
    pub fn vhost_socket(&self) -> Option<&str> {
        match self {
            VolumeBinding::VhostUserBlk { socket, .. } if !socket.is_empty() => Some(socket),
            _ => None,
        }
    }

    pub fn format(&self) -> DiskFormat {
        match self {
            VolumeBinding::File { format, .. } => *format,
            VolumeBinding::Block { .. } | VolumeBinding::VhostUserBlk { .. } => DiskFormat::Raw,
        }
    }

    pub fn lock(&self) -> Option<&str> {
        match self {
            VolumeBinding::File { lock, .. } => lock.as_deref(),
            // On one node the hypervisors' own locks suffice (S19); a
            // hyperstor volume's lease keeps every other node out (S23).
            VolumeBinding::Block { .. } | VolumeBinding::VhostUserBlk { .. } => None,
        }
    }

    pub fn is_block(&self) -> bool {
        matches!(self, VolumeBinding::Block { .. })
    }
}

/// What a driver can do (spec/24-storage.md §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Disks can be qcow2 overlays on an image in the same datastore.
    pub linked_clones: bool,
    /// Volumes can be made smaller.
    pub shrink: bool,
}

/// What a new volume starts from.
#[derive(Debug, Clone, Copy)]
pub enum VolumeSource<'a> {
    Blank,
    /// An image file of `size_bytes` (virtual), copied, or linked when
    /// `linked`.
    Image {
        path: &'a Path,
        size_bytes: u64,
        linked: bool,
    },
    /// A copy-on-write clone of hyperstor volume `volume`'s snapshot at
    /// `epoch`: a fork's disk (spec/33-agent-sandboxes.md §6). Only
    /// hyperstor makes it (D1).
    Snapshot {
        volume: &'a str,
        epoch: u64,
    },
}

/// Called on a volume before it becomes the disk's: a failure leaves the
/// disk as it was.
pub type Prepare<'a> = &'a mut dyn FnMut(&VolumeBinding) -> Result<(), ImageError>;

/// Snapshots of several volumes taken at one moment (a hyperstor
/// consistency group; spec/33-agent-sandboxes.md D2): the group's id, and
/// each volume's snapshot epoch, by the volume's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSnapshot {
    pub group: String,
    pub epochs: std::collections::BTreeMap<String, u64>,
}

/// A disk on a datastore that can't snapshot groups or clone (D1).
fn not_forkable(disk: Option<&Disk>) -> ImageError {
    ImageError::invalid_disk(match disk {
        Some(d) => format!(
            "disk {} isn't on a hyperstor datastore, so its VM can't be checkpointed or forked",
            d.name
        ),
        None => "only hyperstor datastores have snapshot groups".to_string(),
    })
}

/// A datastore's driver. Its methods follow CSI's (spec/24-storage.md §7, §12)
/// so that a CSI adapter can be one more driver.
pub trait StorageDriver: Send + Sync + std::fmt::Debug {
    fn capabilities(&self) -> Caps;

    /// How `disk`'s volume is opened, whether or not it exists yet.
    fn binding(&self, disk: &Disk) -> VolumeBinding;

    /// Whether `disk`'s volume is there. An error is "can't tell" (the
    /// storage service down, or not reachable yet), never "gone".
    fn exists(&self, disk: &Disk) -> Result<bool, ImageError>;

    /// Make `disk`'s volume of `size` bytes from `source`, run `prepare`
    /// on it, and only then make it the disk's. Nothing is left behind if
    /// either fails.
    fn create_volume(
        &self,
        disk: &Disk,
        size: u64,
        source: VolumeSource<'_>,
        prepare: Prepare<'_>,
    ) -> Result<(), ImageError>;

    /// Make `disk`'s volume a copy of `from` (another datastore's volume, of
    /// `from_format`), standalone with `flatten`; `prepare` runs on the copy, then
    /// it becomes the disk's (spec/24-storage.md §8.3). Nothing is left
    /// behind if either fails.
    fn copy_in(
        &self,
        disk: &Disk,
        from: &Path,
        from_format: DiskFormat,
        flatten: bool,
        prepare: Prepare<'_>,
    ) -> Result<(), ImageError>;

    /// Remove what a [`StorageDriver::copy_in`] of `disk` that didn't end
    /// left behind (its mover restarted part way): the temporary copy, never
    /// the volume. A move's cancel (spec/34-operations.md D26). Nothing
    /// left is not an error.
    fn discard_copy(&self, _disk: &Disk) -> Result<(), ImageError> {
        Ok(())
    }

    /// How far a [`StorageDriver::copy_in`] of `disk` in progress has come:
    /// the bytes its temporary copy takes so far (a move's progress,
    /// spec/34-operations.md D27). `None` when it can't be told: no copy
    /// there (yet), or a driver whose copy has no size of its own to read
    /// (a block volume's is its full size from the start).
    fn copy_written(&self, _disk: &Disk) -> Option<u64> {
        None
    }

    /// Remove `disk`'s volume; one already gone is not an error.
    fn delete_volume(&self, disk: &Disk) -> Result<(), ImageError>;

    /// Grow `disk`'s volume in place to `size` bytes.
    fn expand_volume(&self, disk: &Disk, size: u64) -> Result<(), ImageError>;

    /// Shrink `disk`'s volume to `size` bytes: on a copy, given to
    /// `prepare` and checked, that replaces the volume only if both pass.
    fn shrink_volume(&self, disk: &Disk, size: u64, prepare: Prepare<'_>)
    -> Result<(), ImageError>;

    /// Hold `disk`'s volume against every other node while the returned
    /// guard lives (S16): `Busy` when someone holds it. `None` where no
    /// lock is needed (a node-local volume only its node opens).
    fn lock(&self, disk: &Disk) -> Result<Option<std::fs::File>, ImageError> {
        let Some(path) = self.binding(disk).lock().map(String::from) else {
            return Ok(None);
        };
        match glidex_vm_shim::util::try_lock_file(Path::new(&path)) {
            Ok(Some(f)) => Ok(Some(f)),
            Ok(None) => Err(ImageError::Busy(format!(
                "disk {} is in use elsewhere ({path} is locked)",
                disk.name
            ))),
            Err(e) => Err(ImageError::Io(format!("{path}: {e}"))),
        }
    }

    /// Bytes `disk`'s volume takes where it lives (metering's
    /// `disk.stored`); `None` when it can't be told.
    fn stored_bytes(&self, disk: &Disk) -> Option<u64> {
        crate::images::qemu_img::info(&self.binding(disk).path(), Some(disk.format))
            .ok()
            .map(|i| i.actual_size)
    }

    /// `disk`'s volume's size in bytes, when the driver can tell it without
    /// a disk tool; `None`: ask `qemu-img info`.
    fn volume_size(&self, disk: &Disk) -> Option<u64> {
        let _ = disk;
        None
    }

    /// `disk`'s volume as the disk tools (partition reads and edits) open
    /// it on this node; the staged binding unless the driver says
    /// otherwise.
    fn tool_binding(&self, disk: &Disk) -> Result<VolumeBinding, ImageError> {
        self.stage(disk)
    }

    /// `disk`'s volume, staged for a VM about to start here; `preempt`
    /// when the VM was re-placed from a fenced node (S23), which only a
    /// driver with leases uses.
    fn attach_for_vm(&self, disk: &Disk, preempt: bool) -> Result<VolumeBinding, ImageError> {
        let _ = preempt;
        self.stage(disk)
    }

    /// The VM using `disk` here has stopped: let go of what staging holds
    /// (a hyperstor volume's lease). Nothing for most drivers.
    fn unstage(&self, disk: &Disk) -> Result<(), ImageError> {
        let _ = disk;
        Ok(())
    }

    /// Snapshot `disks`' volumes at one moment, as group `name`
    /// (spec/33-agent-sandboxes.md D2). Only a driver whose volumes every
    /// node sees can, so forks may run anywhere (D1).
    fn snapshot_group(&self, disks: &[&Disk], name: &str) -> Result<GroupSnapshot, ImageError> {
        let _ = name;
        Err(not_forkable(disks.first().copied()))
    }

    /// Make `fork`'s volume a copy-on-write clone of `origin`'s snapshot at
    /// `epoch` (spec/33-agent-sandboxes.md §6), in `fork`'s project.
    fn clone_volume_at(&self, origin: &Disk, epoch: u64, fork: &Disk) -> Result<(), ImageError> {
        let _ = (epoch, fork);
        Err(not_forkable(Some(origin)))
    }

    /// Delete a group `snapshot_group` made: its snapshots go to the trash
    /// once no clone depends on them.
    fn delete_snapshot_group(&self, group: &str) -> Result<(), ImageError> {
        let _ = group;
        Err(not_forkable(None))
    }

    /// Purge disk `id`'s deleted volume from the driver's trash, where it
    /// would wait, holding the snapshot it was cloned from
    /// (spec/33-agent-sandboxes.md D24). One already gone is fine; a driver
    /// without a trash has nothing to do.
    fn purge_from_trash(&self, id: &str) -> Result<(), ImageError> {
        let _ = id;
        Ok(())
    }

    /// Remove `disk`'s volume for good: deleted, and purged from the
    /// driver's trash, the purge waited for (spec/24-storage.md S46). One
    /// gone already counts as removed. A driver without a trash deletes it.
    fn purge_volume(&self, disk: &Disk) -> Result<(), ImageError> {
        self.delete_volume(disk)
    }

    /// `disk`'s volume, ready to be opened on this node.
    fn stage(&self, disk: &Disk) -> Result<VolumeBinding, ImageError> {
        let b = self.binding(disk);
        if !self.exists(disk)? {
            return Err(ImageError::Io(format!(
                "disk {} file is missing: {}",
                disk.name,
                b.path().display()
            )));
        }
        Ok(b)
    }
}
