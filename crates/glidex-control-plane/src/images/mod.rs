//! Images and disks (spec/10-images.md).
//!
//! *Images* are read-only base cloud images downloaded from the catalog
//! (`catalog.rs`) or a URL and verified (`download.rs`). *Disks* are
//! writable volumes VMs boot from or attach, blank or cloned from an
//! image, that can be grown, shrunk and have their root partition
//! extended (`disk.rs`, `partition.rs`). All host tools are wrapped in
//! `qemu_img.rs`.
//!
//! *Firmware* images (`firmware.rs`) are UEFI firmware files VMs boot
//! through, pulled from the firmware catalog or a URL; they are images of
//! kind `firmware` and never the source of a disk.
//!
//! *Kernel* images (`kernel.rs`, spec/23-kernel-boot.md §4) are a kernel, an
//! optional initramfs and a default command line VMs boot directly,
//! pulled from a URL or copied from the host; they are images of kind
//! `kernel` and never the source of a disk either.
//!
//! Records live in the `images` and `disks` tables of the control plane's
//! ReDB file; files live under `<dir>/images` and `<dir>/disks`, named by
//! id only.

pub mod catalog;
pub mod check;
pub mod disk;
pub mod download;
pub mod extract;
pub mod extractor;
pub mod firmware;
pub mod kernel;
pub mod partition;
pub mod publish;
pub mod qemu_img;
pub mod spare;
pub mod upload;

use crate::store::Db;
use catalog::{Arch, HashAlgo};
use qemu_img::DiskFormat;
use redb::{ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const IMAGES_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("images");
pub const DISKS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("disks");
/// Image-module bookkeeping, e.g. which firmware was auto-imported once.
pub const IMAGE_META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("image_meta");

pub use disk::{MaterializeOutcome, wanted_root_size};

pub const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    AlreadyExists(String),
    /// A name more than one record has, where a name was given.
    #[error("{0}")]
    Ambiguous(String),
    #[error("{0}")]
    InUse(String),
    #[error("{0}")]
    Busy(String),
    #[error("{0}")]
    NotReady(String),
    /// A tool's run killed because its work was cancelled
    /// ([`qemu_img::Stop`]: a disk move's cancel, spec/34-operations.md
    /// D26).
    #[error("{0}")]
    Stopped(String),
    #[error("invalid image: {0}")]
    InvalidImage(String),
    #[error("invalid disk: {message}")]
    InvalidDisk {
        message: String,
        details: serde_json::Value,
    },
    #[error("{tool} is not installed (install {package})")]
    ToolMissing { tool: String, package: String },
    #[error("{0}")]
    Io(String),
    #[error("{tool} failed: {stderr}")]
    Tool { tool: String, stderr: String },
    #[error("download failed: {0}")]
    Download(String),
    #[error("image storage error: {0}")]
    Storage(String),
    /// A datastore that doesn't overcommit has no room (spec/24-storage.md §5.2).
    #[error("{message}")]
    InsufficientStorage {
        message: String,
        details: serde_json::Value,
    },
}

impl ImageError {
    pub fn invalid_disk(message: impl Into<String>) -> Self {
        ImageError::InvalidDisk {
            message: message.into(),
            details: serde_json::Value::Null,
        }
    }

    pub fn details(&self) -> serde_json::Value {
        match self {
            ImageError::InvalidDisk { details, .. }
            | ImageError::InsufficientStorage { details, .. } => details.clone(),
            _ => serde_json::Value::Null,
        }
    }

    /// Prefix the message (used when a multi-step operation fails part way).
    pub fn context(self, prefix: &str) -> Self {
        match self {
            ImageError::Tool { tool, stderr } => ImageError::Tool {
                tool,
                stderr: format!("{}: {}", prefix, stderr),
            },
            ImageError::Io(m) => ImageError::Io(format!("{}: {}", prefix, m)),
            other => other,
        }
    }
}

impl From<crate::store::StoreError> for ImageError {
    fn from(e: crate::store::StoreError) -> Self {
        ImageError::Storage(e.to_string())
    }
}

fn storage(e: impl std::fmt::Display) -> ImageError {
    ImageError::Storage(e.to_string())
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---- records ------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ImageSource {
    Catalog {
        key: String,
        url: String,
        version: String,
    },
    Url {
        url: String,
        expected_sha256: Option<String>,
    },
    /// A firmware catalog entry (`firmware.rs`): `url` is the pinned
    /// download or, for a host package, the file it was copied from.
    Firmware {
        key: String,
        url: String,
        version: String,
    },
    /// Copied from a host file by an admin (a kernel image's `kernel_path`).
    Host { path: String },
    /// Uploaded into its project (spec/36-image-service.md I4), with the
    /// sha256 the uploader declared, if any; the image's own is computed.
    Upload {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declared_sha256: Option<String>,
    },
    /// Extracted from a disk image's `/boot` (spec/23-kernel-boot.md §10):
    /// the image, the digest of the copy read, the kernel's place in it
    /// (`vda13:/vmlinuz-…`; empty until extracted), and whether that image
    /// was verified.
    Extracted {
        /// Empty when extracted from a VM's disk (`disk_id`).
        #[serde(default)]
        image_id: String,
        /// The VM disk it was extracted from (§10.5).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disk_id: Option<String>,
        #[serde(default)]
        image_sha256: String,
        #[serde(default)]
        path: String,
        #[serde(default)]
        verified: bool,
    },
    /// A project image published as a cluster image
    /// (spec/36-image-service.md §4): the image and its project at the
    /// time, and whether that image was verified. Its files are the same
    /// bytes, linked on each node that has the project image's.
    Published {
        image_id: String,
        project: String,
        #[serde(default)]
        verified: bool,
    },
}

/// What an image is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ImageKind {
    /// A bootable cloud image disks are cloned from (qcow2).
    #[default]
    Disk,
    /// UEFI firmware a VM boots through (raw `.fd`).
    Firmware,
    /// A kernel, its initramfs and command line a VM boots directly
    /// (spec/23-kernel-boot.md §4).
    Kernel,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum ImageStatus {
    /// An upload session fills it (spec/36-image-service.md §5): the
    /// ranges received are known only to [`Image::upload`]'s node.
    Uploading,
    Downloading {
        received_bytes: u64,
        total_bytes: Option<u64>,
    },
    Verifying,
    /// A kernel image waiting for, or running, its extraction (§10).
    Extracting,
    Ready,
    Failed {
        reason: String,
    },
    Missing,
}

/// Download bookkeeping, kept so an interrupted download can resume.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DownloadMeta {
    /// The URL actually fetched (catalog entries resolve to one).
    #[serde(default)]
    pub url: String,
    /// Expected digest from the vendor or the caller.
    #[serde(default)]
    pub expected: Option<(HashAlgo, String)>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    /// A firmware download's UEFI variable-store template (QEMU), fetched
    /// after the code file and stored as `<id>.vars.fd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vars_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vars_sha256: Option<String>,
    /// A kernel download's initramfs, fetched after the kernel and stored
    /// as `<id>.initrd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initrd_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initrd_sha256: Option<String>,
}

/// A file an image is made of besides its main one.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileMeta {
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub id: String,
    pub name: String,
    /// Records from before firmware images load as disk images.
    #[serde(default)]
    pub kind: ImageKind,
    /// The hypervisor a firmware image is built for; `None` for disk images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypervisor: Option<crate::hypervisor::HypervisorType>,
    pub source: ImageSource,
    pub status: ImageStatus,
    pub format: DiskFormat,
    pub virtual_size_bytes: u64,
    pub file_size_bytes: u64,
    /// sha256 of the stored file (hex); empty until Ready.
    pub sha256: String,
    /// sha256 of a firmware image's stored variable-store template (hex),
    /// however it came (a download, a package, a host file): what another
    /// node's copy is checked against. `None` without a template, and on
    /// records made before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vars_sha256: Option<String>,
    pub arch: Arch,
    pub created_at: u64,
    #[serde(default)]
    pub download: DownloadMeta,
    /// Bumped by `POST /images/{id}/retry` (D19); a failed image is
    /// downloaded again once this is newer than `applied_retry_seq`.
    #[serde(default)]
    pub retry_seq: u64,
    #[serde(default)]
    pub applied_retry_seq: u64,
    /// Deletion requested; the image controller aborts the download,
    /// removes the files, then the record (spec/12-reconciliation.md §6.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletion_requested_at: Option<u64>,
    /// Nodes that keep a copy whether or not they need it
    /// (spec/14-clustering.md §9.2.2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned: Vec<String>,
    /// Nodes asked to drop their copy; the leader clears a node once its
    /// copy is gone (§9.2.2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub release: Vec<String>,
    /// Linked disks made from its image volume on a hyperstor datastore,
    /// recorded by the leader: a deleted one's clone waits in hyperstor's
    /// trash and holds the volume, so it is purged when the volume is to
    /// go (spec/36-image-service.md I15).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_disks: Vec<String>,
    /// The datastore of each of [`Self::linked_disks`], recorded with it:
    /// a former home's volume purges only its own datastore's clones. A
    /// disk recorded before this field has none, and isn't purged then.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub linked_disk_datastores: std::collections::BTreeMap<String, String>,
    /// `false`: a copy nothing needs nor pins goes once a pinned node has
    /// one (the downloading server's, §9.2.2).
    #[serde(default = "keep_copies", skip_serializing_if = "is_true")]
    pub keep_server_copy: bool,
    /// A kernel image's initramfs (`<id>.initrd`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initrd: Option<FileMeta>,
    /// A kernel image's default `kernel_args` (spec/23-kernel-boot.md K7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    /// A kernel image's release, from its header when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_release: Option<String>,
    /// The disk image (id) a kernel image was extracted from (K3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_image: Option<String>,
    /// The VM a kernel extracted from its own disk belongs to (K12): such a
    /// kernel is deleted once no VM uses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The node extracting this kernel image, when not the leader
    /// (spec/23-kernel-boot.md §10.2): one of the image's architecture with a
    /// copy of the disk image. It reports the result in its cache row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract_node: Option<String>,
    /// The running `import-image` operation of its pull, while the pull runs
    /// (spec/34-operations.md D7, D29): set in the write that starts it (a
    /// pull, a retry, and the kernel a catalog pull extracts, O11), and
    /// cleared by the write that ends it ([`Image::end_operation`]). Written
    /// only once every server has feature level 5 (D30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// The project a **project image** belongs to; `None` for a cluster
    /// image, everyone's (spec/36-image-service.md I2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Projects of the same tenant a project image is shared with (I3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<String>,
    /// While an upload fills it: where its bytes go and how many there
    /// are (spec/36-image-service.md I11). Written when the upload starts
    /// and cleared when it ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload: Option<UploadInfo>,
}

/// An image's upload session (spec/36-image-service.md §3, §5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadInfo {
    /// The node staging its bytes: the leader that started it, or `""`
    /// on a host without a cluster.
    pub node: String,
    /// The size declared, which the quota counts until it ends (I9).
    pub size_bytes: u64,
    /// A kernel upload (spec/36-image-service.md §4): the kernel's
    /// bytes, followed in the same upload by its initramfs's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_bytes: Option<u64>,
}

impl Image {
    /// Whether its pull (a download, or an extraction) is under way.
    pub fn in_progress(&self) -> bool {
        matches!(
            self.status,
            ImageStatus::Downloading { .. } | ImageStatus::Verifying | ImageStatus::Extracting
        )
    }

    /// Whether a retry has been asked that hasn't started yet (D19).
    pub fn retry_pending(&self) -> bool {
        matches!(self.status, ImageStatus::Failed { .. }) && self.retry_seq > self.applied_retry_seq
    }

    /// Clears `operation` once its pull has ended (ready, failed with no
    /// retry asked, missing): every write of the image goes through this,
    /// so the write that ends a pull clears it (D7), as the mover's ending
    /// write clears a disk's.
    pub fn end_operation(&mut self) {
        if !self.in_progress() && !self.retry_pending() {
            self.operation = None;
        }
    }
}

fn keep_copies() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

impl Image {
    /// A kernel extracted from a VM's disk (§10.5), not a disk image.
    pub fn extracted_from_disk(&self) -> bool {
        matches!(
            self.source,
            ImageSource::Extracted {
                disk_id: Some(_),
                ..
            }
        )
    }

    /// Whether the file was checked against a digest the caller or vendor
    /// published (catalog images always are).
    pub fn verified(&self) -> bool {
        match &self.source {
            // Pinned digests, or a host package its manager verified.
            ImageSource::Catalog { .. } | ImageSource::Firmware { .. } => true,
            // Every file it is made of was checked.
            ImageSource::Url {
                expected_sha256, ..
            } => {
                expected_sha256.is_some()
                    && (self.download.vars_url.is_none() || self.download.vars_sha256.is_some())
                    && (self.download.initrd_url.is_none() || self.download.initrd_sha256.is_some())
            }
            // An admin's file: nothing glidex checked it against.
            ImageSource::Host { .. } => false,
            // Checked against what the uploader declared, if anything.
            ImageSource::Upload { declared_sha256 } => declared_sha256.is_some(),
            // As trusted as the image it came from.
            ImageSource::Extracted { verified, .. } | ImageSource::Published { verified, .. } => {
                *verified
            }
        }
    }

    pub fn catalog_key(&self) -> Option<&str> {
        match &self.source {
            ImageSource::Catalog { key, .. } => Some(key),
            ImageSource::Url { .. }
            | ImageSource::Firmware { .. }
            | ImageSource::Host { .. }
            | ImageSource::Upload { .. }
            | ImageSource::Published { .. }
            | ImageSource::Extracted { .. } => None,
        }
    }

    pub fn firmware_key(&self) -> Option<&str> {
        match &self.source {
            ImageSource::Firmware { key, .. } => Some(key),
            _ => None,
        }
    }

    pub fn is_firmware(&self) -> bool {
        self.kind == ImageKind::Firmware
    }

    pub fn is_kernel(&self) -> bool {
        self.kind == ImageKind::Kernel
    }

    /// Ready and not being deleted: usable by a new disk or VM.
    pub fn usable(&self) -> bool {
        self.status == ImageStatus::Ready && self.deletion_requested_at.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CloneMode {
    /// qcow2 overlay with the image as backing file.
    #[default]
    Linked,
    /// Standalone copy.
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum DiskOrigin {
    Blank,
    Image {
        image_id: String,
        mode: CloneMode,
    },
    /// A fork's disk (spec/33-agent-sandboxes.md §6): a copy-on-write clone
    /// of checkpoint `checkpoint`'s snapshot of disk `disk`, which is
    /// hyperstor volume `volume` at `epoch`.
    Fork {
        checkpoint: String,
        disk: String,
        volume: String,
        epoch: u64,
    },
}

/// Where a disk is in its life (spec/12-reconciliation.md §10.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DiskPhase {
    /// Recorded; its file is made once the source image is ready.
    Pending,
    Creating,
    #[default]
    Ready,
    Resizing,
    /// The file is gone. Never recreated: the data is gone.
    Missing,
    /// Creating it failed; see its `Ready` condition.
    Failed,
}

/// How a pending disk is to be made (the create request, kept until it is).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskCreateSpec {
    /// Requested size; `None`: the image's size or the default root size.
    #[serde(default)]
    pub size_bytes: Option<u64>,
    /// Grow the root partition into a disk larger than its image.
    #[serde(default)]
    pub extend_root: Option<bool>,
}

/// A one-shot extend-root request (D19): applied once `seq` is newer than
/// the disk's `applied_extend_root_seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtendRootSpec {
    pub mode: ExtendMode,
    pub seq: u64,
}

/// A resize waiting to be applied (§10.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResizeSpec {
    pub size_bytes: u64,
    #[serde(default)]
    pub extend_root: Option<bool>,
}

/// The feature level from which every server honours a disk's `purge`
/// (spec/24-storage.md S46); a server below it leaves the volume in the
/// trash.
pub const DISK_PURGE_FEATURE_LEVEL: u32 = 8;

/// A disk: spec (`format`, `origin`, `create`, `resize`, `extend_root`,
/// `owner`) and status (`phase`, `size_bytes`, `pending_growpart`,
/// `applied_extend_root_seq`, `conditions`). The record keeps its flat
/// shape; the fields added for the controller default, so records from
/// before it load as `Ready` disks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Disk {
    pub id: String,
    pub name: String,
    /// Owning project id (spec/11-security.md §6); empty in old records
    /// until `VmManager::initialize` assigns the default project.
    #[serde(default)]
    pub project: String,
    pub format: DiskFormat,
    /// Actual virtual size, a multiple of 1 MiB (0 until created).
    pub size_bytes: u64,
    pub origin: DiskOrigin,
    /// VM id; at most one.
    #[serde(default)]
    pub attached_to: Option<String>,
    /// The next generated cloud-init seed grows the root partition.
    #[serde(default)]
    pub pending_growpart: bool,
    pub created_at: u64,
    #[serde(default)]
    pub phase: DiskPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create: Option<DiskCreateSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize: Option<ResizeSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extend_root: Option<ExtendRootSpec>,
    #[serde(default)]
    pub applied_extend_root_seq: u64,
    /// The VM this disk was made for (deleted with it, unless kept).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletion_requested_at: Option<u64>,
    /// Its deletion purges its storage from the driver's trash too
    /// (spec/24-storage.md S46).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub purge: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<crate::models::Condition>,
    /// The node holding the disk's file (spec/14-clustering.md §9.2). `None`
    /// until the disk is bound, at creation or at its first VM (D6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The datastore holding the disk (spec/24-storage.md §4.2). Records
    /// without one, and every record written today, are `local`, which is
    /// left out so they stay as older releases wrote them.
    #[serde(
        default = "local_datastore",
        skip_serializing_if = "is_local_datastore"
    )]
    pub datastore: String,
    /// On a shared datastore, where `node` stays `None`: the node that acts
    /// on the disk's file now, its VM's when placed (spec/24-storage.md S6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    /// A move to another datastore asked for and not done yet
    /// (spec/24-storage.md §8.3); its `mover` makes the copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moving: Option<MoveSpec>,
    /// The running long operation on the disk, a move's
    /// (spec/34-operations.md D7, D24): written with `moving` by the start,
    /// cleared with it by the mover. Only with a mover of feature level 5
    /// (D30), which keeps it when it writes the disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// What its moves left at their sources and isn't removed yet
    /// (spec/24-storage.md S54).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_behind: Vec<LeftBehind>,
}

/// The feature level from which a move records what it leaves at its source
/// ([`Disk::left_behind`], spec/24-storage.md S54): every node of the
/// cluster must have it, since one below drops the field from a disk it
/// writes.
pub const LEFT_BEHIND_FEATURE_LEVEL: u32 = 9;

/// The feature level from which a disk moves onto hyperstor
/// (spec/24-storage.md §8.6): every node must have it, since one below
/// drops [`MoveSpec::volume_made`], [`MoveSpec::stopped`] and
/// [`LeftBehind::purge`] from a disk it writes.
pub const VOLUME_MOVE_FEATURE_LEVEL: u32 = 10;

/// The feature level from which a disk moves off hyperstor
/// (spec/24-storage.md §8.6), on every node: one below fails such a move as
/// its mover, and deletes a VM's own disk while it still moves.
pub const MOVE_OFF_FEATURE_LEVEL: u32 = 11;

/// The file or volume a move left where the disk was, until it is removed
/// (spec/24-storage.md S54); or the volume of a move onto hyperstor that
/// didn't happen (S59).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LeftBehind {
    pub datastore: String,
    /// The node a node-local datastore's file is on; `None` on a shared one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The node that removes it: `node`, or for a shared datastore the
    /// move's mover, until the leader names another.
    pub by: String,
    /// The disk's format there, which names its file.
    pub format: DiskFormat,
    /// Why the last try didn't remove it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    /// It never was the disk's, so the driver's trash isn't to keep it: the
    /// volume of a move that didn't happen (S59).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub purge: bool,
}

impl LeftBehind {
    /// What `disk`, moved by `mover`, leaves where it is now.
    pub fn at_source(disk: &Disk, mover: &str) -> Self {
        LeftBehind {
            datastore: disk.datastore.clone(),
            node: disk.node.clone(),
            by: mover.to_string(),
            format: disk.format,
            failed: None,
            purge: false,
        }
    }

    /// Whether `other` is about the same file or volume, whoever removes it.
    pub fn same_place(&self, other: &LeftBehind) -> bool {
        self.is_at(&other.datastore, other.node.as_deref())
    }

    /// Whether it is on `datastore`, and for a node-local one on `node`. A
    /// standalone host names its node on some local disks and not on
    /// others: without a name on either side, it is the same place, so that
    /// what may be the disk's own is never taken for an old copy.
    pub fn is_at(&self, datastore: &str, node: Option<&str>) -> bool {
        self.datastore == datastore
            && match (self.node.as_deref(), node) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }
}

/// `POST /disks/{id}/move` (spec/24-storage.md §8.3).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MoveSpec {
    pub datastore: String,
    /// The node a node-local destination is on; `None` for a shared one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The node that holds the file now and reaches the destination: it
    /// copies, records the move and removes the old file.
    pub mover: String,
    /// Copy a linked disk as a standalone one instead of rebasing it onto
    /// the destination's copy of its image.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flatten: bool,
    /// The copy is raw: the destination keeps block volumes (spec/
    /// 24-storage.md §11.1). Moves to or from one are always flattened.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub raw: bool,
    /// The `move-disk` operation that follows this move
    /// (spec/34-operations.md D24); none below feature level 5 (D30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// The move's operation was cancelled (spec/34-operations.md D26):
    /// written by the leader, never by a node. The mover, at its next
    /// round, stops a copy in progress, deletes its temporary copy and
    /// clears `moving`, the disk where it was; unless the copy is in place
    /// on the destination already, and the move finishes. Only on a move
    /// with an operation, whose mover has feature level 5 (D30).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancel_asked: bool,
    /// The bytes the mover has written to the destination so far
    /// (spec/34-operations.md D27): the allocated size of its temporary
    /// copy, recorded by the mover at most every 2 s, only forwards. The
    /// operation shows it against the disk's size. Only on a move with an
    /// operation, whose mover has feature level 5 (D30).
    #[serde(default, skip_serializing_if = "is_zero_bytes")]
    pub bytes: u64,
    /// The write that ends the move records what it leaves at the source
    /// ([`Disk::left_behind`]). Decided at the start: only when every node
    /// keeps the field, and never for a move that leaves nothing (S41).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub records_source: bool,
    /// Set for a move onto hyperstor, which the leader and the mover share
    /// (§8.6): whether the leader has made the volume. Only then may the
    /// mover write to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_made: Option<bool>,
    /// A move onto hyperstor that won't happen: the mover has stopped and
    /// let go of the volume, which the leader removes as it ends the move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<MoveStopped>,
    /// The mover has copied the disk onto hyperstor and is reading it back
    /// (S53).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checking: bool,
}

/// Why a mover stopped ([`MoveSpec::stopped`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MoveStopped {
    /// What went wrong; `None` when the move was cancelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

fn is_zero_bytes(n: &u64) -> bool {
    *n == 0
}

impl MoveSpec {
    /// Whether `other` is the same move, cancelled or not, however far its
    /// copy has come.
    pub fn same_move(&self, other: &MoveSpec) -> bool {
        MoveSpec {
            cancel_asked: other.cancel_asked,
            bytes: other.bytes,
            volume_made: self.volume_made.and(other.volume_made.or(self.volume_made)),
            stopped: other.stopped.clone(),
            checking: other.checking,
            ..self.clone()
        } == *other
    }
}

fn local_datastore() -> String {
    crate::datastore::LOCAL.to_string()
}

fn is_local_datastore(d: &str) -> bool {
    d == crate::datastore::LOCAL
}

impl Disk {
    /// A disk record with the controller fields at their defaults.
    pub fn new(
        id: String,
        name: String,
        project: String,
        format: DiskFormat,
        size_bytes: u64,
        origin: DiskOrigin,
    ) -> Self {
        Disk {
            id,
            name,
            project,
            format,
            size_bytes,
            origin,
            attached_to: None,
            pending_growpart: false,
            created_at: now(),
            phase: DiskPhase::Ready,
            create: None,
            resize: None,
            extend_root: None,
            applied_extend_root_seq: 0,
            owner: None,
            deletion_requested_at: None,
            purge: false,
            conditions: Vec::new(),
            node: None,
            datastore: local_datastore(),
            worker: None,
            moving: None,
            operation: None,
            left_behind: Vec::new(),
        }
    }

    /// The disk as it was where a move left `l`: what its driver there needs
    /// to remove it.
    pub fn at_left_behind(&self, l: &LeftBehind) -> Disk {
        let mut d = self.clone();
        d.datastore = l.datastore.clone();
        d.node = l.node.clone();
        d.worker = l.node.is_none().then(|| l.by.clone());
        d.format = l.format;
        d.attached_to = None;
        d.moving = None;
        d.operation = None;
        d.left_behind = Vec::new();
        d.purge |= l.purge;
        d
    }

    /// Whether `l` is where the disk is now, or where it is moving to: then
    /// what is there is the disk's, and is never to be removed.
    pub fn lives_at(&self, l: &LeftBehind) -> bool {
        l.is_at(&self.datastore, self.node.as_deref())
            || self
                .moving
                .as_ref()
                .is_some_and(|m| l.is_at(&m.datastore, m.node.as_deref()))
    }

    /// Whether it is moving onto hyperstor (§8.6): then it has a volume
    /// there too, or may have, which only its `moving` names.
    pub fn moves_onto_volume(&self) -> bool {
        self.moving
            .as_ref()
            .is_some_and(|m| m.volume_made.is_some())
    }

    /// Ends its move, done or not: clears `moving`, and the disk's
    /// `operation` when that names the move's (spec/34-operations.md D24).
    pub fn end_move(&mut self) {
        if let Some(m) = self.moving.take()
            && m.operation.is_some()
            && self.operation == m.operation
        {
            self.operation = None;
        }
    }

    /// The operation that follows its move in progress, if it has one.
    pub fn move_operation(&self) -> Option<&str> {
        self.moving
            .as_ref()
            .and_then(|m| m.operation.as_deref())
            .or(self.operation.as_deref().filter(|_| self.moving.is_some()))
    }

    /// Bind it to the node of its VM: a shared disk's worker follows the
    /// VM; any other disk is bound once, where it is first used (D6).
    pub fn bind_to(&mut self, node: &str, shared: bool) {
        if shared {
            self.worker = Some(node.to_string());
        } else {
            self.node.get_or_insert_with(|| node.to_string());
        }
    }

    pub fn is_linked(&self) -> bool {
        matches!(
            self.origin,
            DiskOrigin::Image {
                mode: CloneMode::Linked,
                ..
            }
        )
    }

    pub fn is_from_image(&self) -> bool {
        matches!(self.origin, DiskOrigin::Image { .. })
    }
}

// ---- requests / responses ------------------------------------------------

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PullImageRequest {
    #[serde(default)]
    pub catalog: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// Firmware catalog key (`firmware.rs`).
    #[serde(default)]
    pub firmware: Option<String>,
    /// `firmware` with `url`: the download is UEFI firmware for this
    /// hypervisor, not a cloud image.
    #[serde(default)]
    pub kind: Option<ImageKind>,
    #[serde(default)]
    pub hypervisor: Option<crate::hypervisor::HypervisorType>,
    /// With a QEMU firmware `url`: its variable-store template.
    #[serde(default)]
    pub vars_url: Option<String>,
    #[serde(default)]
    pub vars_sha256: Option<String>,
    /// `x86_64` or `aarch64`; default: the host's, or in a cluster that of
    /// `nodes` (spec/14-clustering.md §9.2.1).
    #[serde(default)]
    pub arch: Option<String>,
    /// In a cluster: nodes (ids or names) that get a copy once downloaded
    /// (§9.2.2). Resolved to ids before the download starts.
    #[serde(default)]
    pub nodes: Vec<String>,
    /// `false`: the server's copy goes once one of `nodes` has one.
    #[serde(default)]
    pub keep_server_copy: Option<bool>,
    /// With a kernel `url`: its initramfs (spec/23-kernel-boot.md §4.2).
    #[serde(default)]
    pub initrd_url: Option<String>,
    #[serde(default)]
    pub initrd_sha256: Option<String>,
    /// A kernel image's default `kernel_args`.
    #[serde(default)]
    pub cmdline: Option<String>,
    /// Copy a kernel from this host file (needs `useHostPath`), with
    /// `initrd_path` as its initramfs.
    #[serde(default)]
    pub kernel_path: Option<String>,
    #[serde(default)]
    pub initrd_path: Option<String>,
    /// Extract a kernel image from this disk image (id or name, §10).
    #[serde(default)]
    pub kernel_from: Option<String>,
    /// With a disk image pull: also extract its kernel once downloaded
    /// (K10; default: on for catalog pulls with an extractor for the
    /// architecture, off for URL pulls).
    #[serde(default)]
    pub with_kernel: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CreateDiskRequest {
    pub name: String,
    /// Project id or name; default: the caller's default project. The
    /// control plane resolves it to an id before the disk is created.
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub size_gib: Option<u64>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    /// Image id or name.
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub clone: Option<CloneMode>,
    #[serde(default)]
    pub format: Option<DiskFormat>,
    #[serde(default)]
    pub extend_root: Option<bool>,
    /// Bind the disk to a node now (id or name); otherwise it binds to the
    /// node of the first VM that uses it (spec/14-clustering.md §9.2).
    #[serde(default)]
    pub node: Option<String>,
    /// Datastore id or name; default: the one that is default for disks,
    /// else `local` (spec/24-storage.md S13).
    #[serde(default)]
    pub datastore: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ResizeDiskRequest {
    #[serde(default)]
    pub size_gib: Option<u64>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub extend_root: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ExtendMode {
    #[default]
    Offline,
    OnBoot,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ExtendRootRequest {
    #[serde(default)]
    pub mode: ExtendMode,
}

/// What an extend-root step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtendOutcome {
    Grown,
    AlreadyFull,
    /// Deferred to the guest's cloud-init on next boot.
    OnBoot,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageCopy {
    pub node: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    /// `downloading`, `ready` or `failed`; `wanted` (pinned, not started)
    /// or `releasing` (asked to go, spec/14-clustering.md §9.2.2).
    pub state: String,
    /// Bytes copied so far (all of them once ready).
    pub bytes: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// Kept whether or not the node needs it (§9.2.2).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// A shared datastore's copy (`node` empty), spec/24-storage.md S9.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub datastore: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub datastore_name: Option<String>,
    /// The images' home copy (spec/36-image-service.md §7).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub home: bool,
    /// A raw home copy's digest, which fills from it are checked against
    /// (spec/36-image-service.md I12).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_sha256: Option<String>,
    /// Converted from a raw home copy, not the original bytes (I13).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub derived: bool,
    /// Not needed on its node for the idle days (I17).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub idle: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageResponse {
    pub id: String,
    pub name: String,
    pub kind: ImageKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hypervisor: Option<crate::hypervisor::HypervisorType>,
    pub source: ImageSource,
    pub status: ImageStatus,
    pub format: DiskFormat,
    pub virtual_size_bytes: u64,
    pub file_size_bytes: u64,
    pub sha256: String,
    pub arch: Arch,
    pub created_at: u64,
    pub verified: bool,
    pub path: String,
    /// Linked disks that depend on this image.
    pub linked_disks: Vec<String>,
    /// A firmware image carries a UEFI variable-store template (QEMU maps
    /// code and a per-VM store; without one, `-bios`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub vars_template: bool,
    /// VMs that boot through this firmware or kernel image (filled in by
    /// `VmManager`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub used_by_vms: Vec<String>,
    /// A kernel image's initramfs, command line and release.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel: Option<KernelResponse>,
    /// The disk image a kernel image was extracted from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub for_image: Option<String>,
    /// The VM a kernel extracted from its disk belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// In a cluster, each node's copy of the file (spec/14-clustering.md §9.2,
    /// spec/16-clustering-ui.md §5.3; filled in by `VmManager`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<ImageCopy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub info: Option<qemu_img::ImgInfo>,
    /// Deletion requested and not finished yet.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deleting: bool,
    /// The running `import-image` operation of its pull
    /// (spec/34-operations.md D29).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// A project image's project (spec/36-image-service.md I2).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The projects a project image is shared with (I3).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<String>,
    /// Its upload, while one fills it (§5).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload: Option<UploadInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct KernelResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initrd: Option<FileMeta>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskResponse {
    pub id: String,
    pub name: String,
    pub project: String,
    pub format: DiskFormat,
    pub size_bytes: u64,
    pub origin: DiskOrigin,
    pub attached_to: Option<String>,
    /// The node holding the file (spec/14-clustering.md §9.2); absent until bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// That node's name (spec/16-clustering-ui.md §9).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    pub pending_growpart: bool,
    /// `pending`, `creating`, `ready`, `resizing`, `busy`, `missing` or
    /// `failed`.
    pub status: String,
    pub phase: DiskPhase,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<crate::models::Condition>,
    /// A resize not applied yet (the disk is in use, §10.1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deleting: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy_op: Option<String>,
    pub path: String,
    pub created_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub info: Option<qemu_img::ImgInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition_table: Option<partition::PartitionTable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extend_root: Option<ExtendOutcome>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub datastore: String,
    pub worker: Option<String>,
    pub worker_name: Option<String>,
    pub moving_to: Option<String>,
    /// Old copies its moves left and haven't been removed yet
    /// (spec/24-storage.md S54).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_behind: Vec<LeftBehind>,
    /// The running long operation on it, a move's (spec/34-operations.md
    /// D7, D24).
    pub operation: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogItem {
    pub key: String,
    pub distro: String,
    pub release: String,
    pub arch: Arch,
    pub url: String,
    pub downloaded_image_id: Option<String>,
}

/// What the startup firmware auto-import did for one catalog entry.
#[derive(Debug, Clone, PartialEq)]
pub enum AutoImport {
    /// Imported as the named image.
    Imported(String),
    /// Done before (the marker is set): never again, even if deleted since.
    AlreadyDone,
    /// A firmware image for the hypervisor exists already.
    HaveOne(String),
    /// No local source (installer copy or host package) yet; tried again
    /// at the next start.
    NoLocalSource,
    Failed(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct FirmwareCatalogItem {
    pub key: String,
    pub name: String,
    pub hypervisor: crate::hypervisor::HypervisorType,
    pub arch: Arch,
    /// `download` (pinned) or `host` (copied from the host's package).
    pub source: &'static str,
    /// The download URL, or the host file that would be copied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// Whether it can be pulled now (a host entry needs its package).
    pub available: bool,
    /// What to install when it isn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    pub downloaded_image_id: Option<String>,
}

// ---- manager ---------------------------------------------------------------

/// Tunables, from the environment by default.
#[derive(Debug, Clone)]
pub struct ImageSettings {
    pub image_dir: PathBuf,
    pub disk_dir: PathBuf,
    pub max_image_size: u64,
    pub default_root_bytes: u64,
    pub max_downloads: usize,
    pub allow_private_urls: bool,
    /// A kernel image's kernel and initramfs limits (spec/23-kernel-boot.md §4.3).
    pub max_kernel_size: u64,
    pub max_initrd_size: u64,
    /// Extractions at once on this node (`GLIDEX_MAX_EXTRACTIONS`, §10.2).
    pub max_extractions: usize,
    /// `GLIDEX_KERNEL_EXTRACTION=off`: never extract kernels (a host that
    /// can't download the extractor, or tests).
    pub kernel_extraction: bool,
    /// Check downloads in the `glidex-image-check@` unit
    /// (spec/36-image-service.md I5) rather than in this process: when
    /// this process is the control-plane service, or
    /// `GLIDEX_IMAGE_CHECK=unit`; `GLIDEX_IMAGE_CHECK=in-process` turns it
    /// off (dev runs and tests have no unit).
    pub confined_check: bool,
}

impl ImageSettings {
    /// `base` is the directory holding the database (normally `~/.glidex`).
    pub fn from_env(base: &Path) -> Self {
        let dir = |var: &str, sub: &str| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .unwrap_or_else(|| base.join(sub))
        };
        Self {
            image_dir: dir("GLIDEX_IMAGE_DIR", "images"),
            disk_dir: dir("GLIDEX_DISK_DIR", "disks"),
            max_image_size: std::env::var("GLIDEX_MAX_IMAGE_SIZE")
                .ok()
                .and_then(|v| parse_size(&v))
                .unwrap_or(64 * GIB),
            default_root_bytes: std::env::var("GLIDEX_DEFAULT_ROOT_GIB")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(10)
                * GIB,
            max_downloads: std::env::var("GLIDEX_MAX_DOWNLOADS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .filter(|n| *n > 0)
                .unwrap_or(2),
            allow_private_urls: std::env::var("GLIDEX_ALLOW_PRIVATE_IMAGE_URLS")
                .is_ok_and(|v| v == "1"),
            max_kernel_size: std::env::var("GLIDEX_MAX_KERNEL_SIZE")
                .ok()
                .and_then(|v| parse_size(&v))
                .unwrap_or(kernel::MAX_KERNEL_SIZE),
            max_initrd_size: std::env::var("GLIDEX_MAX_INITRD_SIZE")
                .ok()
                .and_then(|v| parse_size(&v))
                .unwrap_or(kernel::MAX_INITRD_SIZE),
            max_extractions: std::env::var("GLIDEX_MAX_EXTRACTIONS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .filter(|n| *n > 0)
                .unwrap_or(1),
            kernel_extraction: std::env::var("GLIDEX_KERNEL_EXTRACTION")
                .map_or(true, |v| v != "off"),
            confined_check: match std::env::var("GLIDEX_IMAGE_CHECK").as_deref() {
                Ok("unit") => true,
                Ok("in-process") => false,
                _ => crate::instance::runner::runs_as_control_plane_service(),
            },
        }
    }
}

/// `123`, `64G`, `512M`, `1T` (binary units) → bytes.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mult) = match s.chars().last()?.to_ascii_uppercase() {
        'K' => (&s[..s.len() - 1], 1u64 << 10),
        'M' => (&s[..s.len() - 1], 1 << 20),
        'G' => (&s[..s.len() - 1], 1 << 30),
        'T' => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    num.trim().parse::<u64>().ok()?.checked_mul(mult)
}

/// The parts an image of `kind` is made of: `main` first, then a
/// firmware's `vars` template or a kernel's `initrd`, which an image may
/// lack.
pub fn image_parts(kind: ImageKind) -> &'static [&'static str] {
    match kind {
        ImageKind::Disk => &["main"],
        ImageKind::Firmware => &["main", "vars"],
        ImageKind::Kernel => &["main", "initrd"],
    }
}

/// The file name of image `id`'s `part`, on a node and in a shared
/// datastore's `images/` alike (spec/36-image-service.md I16).
pub fn part_file_name(id: &str, kind: ImageKind, part: &str) -> String {
    let ext = match (kind, part) {
        (ImageKind::Disk, _) => "qcow2",
        (ImageKind::Firmware, "vars") => "vars.fd",
        (ImageKind::Firmware, _) => "fd",
        (ImageKind::Kernel, "initrd") => "initrd",
        (ImageKind::Kernel, _) => "kernel",
    };
    format!("{}.{ext}", safe_stem(id))
}

/// Names of images and disks: what users type in CLIs and URLs.
/// An id as a file name: anything but letters, digits, `-` and `_` becomes
/// `_`, so an id can never name a path outside its directory. Generated ids
/// (UUIDs) are unchanged.
pub(crate) fn safe_stem(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn validate_name(kind: &str, name: &str) -> Result<(), ImageError> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && !name.starts_with('.');
    if ok {
        Ok(())
    } else {
        let msg = format!(
            "{} name must be 1-64 characters of A-Z a-z 0-9 . _ - (not starting with '.')",
            kind
        );
        Err(if kind == "image" {
            ImageError::InvalidImage(msg)
        } else {
            ImageError::invalid_disk(msg)
        })
    }
}

/// What stands in for the extractor appliance in tests: given the disk
/// image's path, write the extractor's output stream (§10.3) to the path.
pub type ExtractorJob =
    Arc<dyn Fn(&std::path::Path, &std::path::Path) -> Result<(), String> + Send + Sync>;

pub struct ImageManager {
    db: Arc<Db>,
    pub settings: ImageSettings,
    images: RwLock<HashMap<String, Image>>,
    disks: RwLock<HashMap<String, Disk>>,
    /// Disk id → operation in progress.
    busy: Mutex<HashMap<String, &'static str>>,
    /// Image id → disks being cloned from it but not yet committed.
    holds: Mutex<HashMap<String, usize>>,
    downloads: Arc<tokio::sync::Semaphore>,
    /// Extractor runs at once (§10.2), and the extractor appliance's
    /// download and assembly, done once.
    pub(crate) extractions: Arc<tokio::sync::Semaphore>,
    pub(crate) extractor_lock: tokio::sync::Mutex<()>,
    /// Tests only: writes the extractor's output stream instead of booting
    /// the appliance ([`ImageManager::set_extractor_job`]).
    pub(crate) extractor_job: std::sync::RwLock<Option<ExtractorJob>>,
    tasks: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    http: reqwest::Client,
    /// The `local` datastore's driver, over `settings.disk_dir`.
    local: Arc<crate::datastore::file::FileDriver>,
    /// This node's id: which of a datastore's paths is this node's (S14).
    node_id: arc_swap::ArcSwap<String>,
    /// The holder of the secrets key, once the API's auth service exists:
    /// opens a hyperstor datastore's key on servers (spec/24-storage.md S20).
    secrets: std::sync::OnceLock<Arc<dyn crate::cluster::runtime::SecretsKey>>,
    /// Uploads whose files a writer holds (`upload.rs`).
    upload_locks: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Tests only: this node's `hyperstor-vhost` directory.
    vhost_dir: std::sync::OnceLock<PathBuf>,
}

/// Marks a disk busy for as long as it lives.
pub struct BusyGuard {
    mgr: Arc<ImageManager>,
    id: String,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.mgr.busy.lock().unwrap().remove(&self.id);
    }
}

/// Keeps an image from being deleted while a disk cloned from it is
/// created but not yet in the disk cache (which `delete_image` checks).
/// Drop it after the disk record is committed and cached.
pub struct ImageHold {
    mgr: Arc<ImageManager>,
    image_id: String,
}

impl Drop for ImageHold {
    fn drop(&mut self) {
        let mut holds = self.mgr.holds.lock().unwrap();
        if let Some(n) = holds.get_mut(&self.image_id) {
            *n -= 1;
            if *n == 0 {
                holds.remove(&self.image_id);
            }
        }
    }
}

fn mkdir_private(dir: &Path) -> Result<(), ImageError> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| ImageError::Io(format!("{}: {}", dir.display(), e)))
}

impl ImageManager {
    /// Tests only: run kernel extractions through `job`, which writes the
    /// extractor's output stream, instead of the appliance in a VM. The
    /// stream is then read, checked and installed as for a real run.
    pub fn set_extractor_job(&self, job: ExtractorJob) {
        *self.extractor_job.write().unwrap() = Some(job);
    }

    pub fn new(db: Arc<Db>, settings: ImageSettings) -> Result<Arc<Self>, ImageError> {
        // Every image and disk path is built under these (paths::file_in).
        for dir in [&settings.image_dir, &settings.disk_dir] {
            crate::paths::checked_path(dir).map_err(ImageError::Io)?;
        }
        mkdir_private(&settings.image_dir)?;
        mkdir_private(&settings.disk_dir)?;

        let mgr = Self {
            downloads: Arc::new(tokio::sync::Semaphore::new(settings.max_downloads)),
            extractions: Arc::new(tokio::sync::Semaphore::new(settings.max_extractions)),
            extractor_job: std::sync::RwLock::new(None),
            extractor_lock: tokio::sync::Mutex::new(()),
            upload_locks: Default::default(),
            http: download::http_client(settings.allow_private_urls)?,
            local: Arc::new(crate::datastore::file::FileDriver::new(
                settings.disk_dir.clone(),
            )),
            node_id: arc_swap::ArcSwap::from_pointee(crate::authz::node_id()),
            secrets: std::sync::OnceLock::new(),
            vhost_dir: std::sync::OnceLock::new(),
            db,
            settings,
            images: RwLock::new(HashMap::new()),
            disks: RwLock::new(HashMap::new()),
            busy: Mutex::new(HashMap::new()),
            holds: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()),
        };
        *mgr.images.write().unwrap() = mgr.load(IMAGES_TABLE)?;
        *mgr.disks.write().unwrap() = mgr.load(DISKS_TABLE)?;
        Ok(Arc::new(mgr))
    }

    fn load<T: serde::de::DeserializeOwned>(
        &self,
        table: TableDefinition<&str, &[u8]>,
    ) -> Result<HashMap<String, T>, ImageError> {
        let txn = self.db.begin_read().map_err(storage)?;
        let t = txn.open_table(table).map_err(storage)?;
        let mut out = HashMap::new();
        for row in t.iter().map_err(storage)? {
            let (k, v) = row.map_err(storage)?;
            match serde_json::from_slice(v.value()) {
                Ok(rec) => {
                    out.insert(k.value().to_string(), rec);
                }
                Err(e) => tracing::warn!(
                    id = k.value(),
                    "skipping unreadable {} record: {}",
                    table,
                    e
                ),
            }
        }
        Ok(out)
    }

    /// Bring the in-memory records in step with the table after entries were
    /// applied from the replicated log (spec/14-clustering.md §6.5): `keys` are
    /// the ids that changed in `table`.
    pub fn sync_keys(&self, table: crate::store::TableId, keys: &[String]) {
        use crate::store::TableId;
        let Ok(txn) = self.db.begin_read() else {
            return;
        };
        let Ok(t) = txn.open_table(table.definition()) else {
            return;
        };
        for k in keys {
            let raw = t.get(k.as_str()).ok().flatten().map(|v| v.value().to_vec());
            match table {
                TableId::Images => {
                    let rec = raw.and_then(|b| serde_json::from_slice::<Image>(&b).ok());
                    let mut m = glidex_raftstore::wait::write(&self.images).unwrap();
                    match rec {
                        Some(r) => {
                            m.insert(k.clone(), r);
                        }
                        None => {
                            m.remove(k);
                        }
                    }
                }
                TableId::Disks => {
                    let rec = raw.and_then(|b| serde_json::from_slice::<Disk>(&b).ok());
                    let mut m = self.disks.write().unwrap();
                    match rec {
                        Some(r) => {
                            m.insert(k.clone(), r);
                        }
                        None => {
                            m.remove(k);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Reload every record (after a snapshot install).
    pub fn reload_all(&self) {
        if let Ok(m) = self.load(IMAGES_TABLE) {
            *glidex_raftstore::wait::write(&self.images).unwrap() = m;
        }
        if let Ok(m) = self.load(DISKS_TABLE) {
            *self.disks.write().unwrap() = m;
        }
    }

    /// Reconcile records with files and resume interrupted downloads.
    /// Never deletes anything: orphans are only logged, and records whose
    /// file is gone are marked missing (spec §2), unless `held_elsewhere`
    /// says another node has a ready copy (14-clustering.md §9.2.2).
    pub fn initialize(self: &Arc<Self>, held_elsewhere: impl Fn(&Image) -> bool) {
        let mut resume = Vec::new();
        let mut known = std::collections::HashSet::new();
        let images: Vec<Image> = glidex_raftstore::wait::read(&self.images)
            .unwrap()
            .values()
            .cloned()
            .collect();
        for mut img in images {
            known.extend(self.image_files(&img).into_iter().map(|(_, p)| p));
            known.insert(self.part_path(&img.id));
            known.insert(self.initrd_part_path(&img.id));
            known.insert(self.extract_out_path(&img.id));
            let exists = self.image_file(&img).exists();
            let new_status = match &img.status {
                ImageStatus::Ready if !exists && held_elsewhere(&img) => None,
                ImageStatus::Ready | ImageStatus::Missing if !exists => Some(ImageStatus::Missing),
                ImageStatus::Missing if exists => Some(ImageStatus::Ready),
                ImageStatus::Downloading { .. } | ImageStatus::Verifying => {
                    resume.push(img.id.clone());
                    None
                }
                _ => None,
            };
            if let Some(s) = new_status
                && s != img.status
            {
                tracing::warn!(image = %img.name, "image status {:?} -> {:?}", img.status, s);
                img.status = s;
                let _ = self.put_image(&img);
            }
        }
        let disks: Vec<Disk> = self.disks.read().unwrap().values().cloned().collect();
        let me = self.node_id.load_full();
        for d in &disks {
            let path = self.disk_path(d);
            // Only a file is looked for here: a hyperstor volume's path is
            // no file, and an inactive LVM volume has no device node. The
            // disk controller asks their drivers. A file another node holds
            // (not on a shared directory) isn't expected here.
            let elsewhere =
                d.node.as_deref().is_some_and(|n| n != me.as_str()) && !self.on_shared_dir(d);
            if self.on_files(d) && !elsewhere && !path.exists() {
                tracing::warn!(disk = %d.name, path = %path.display(), "disk file is missing");
            }
            known.insert(path);
        }
        for dir in [&self.settings.image_dir, &self.settings.disk_dir] {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    let index = p
                        .file_name()
                        .is_some_and(|n| n == "spare-index.json" || n == extract::EXTRACTOR_DIR);
                    if !known.contains(&p) && !index {
                        tracing::warn!(path = %p.display(), "file without a glidex record left in place");
                    }
                }
            }
        }
        for id in resume {
            tracing::info!(image = %id, "resuming interrupted image download");
            self.spawn_download(id);
        }
    }

    // ---- paths -----------------------------------------------------------

    /// A disk image's file.
    pub fn image_path(&self, id: &str) -> PathBuf {
        crate::paths::file_in(
            &self.settings.image_dir,
            &format!("{}.qcow2", safe_stem(id)),
        )
    }

    /// A firmware image's code file.
    pub fn firmware_path(&self, id: &str) -> PathBuf {
        crate::paths::file_in(&self.settings.image_dir, &format!("{}.fd", safe_stem(id)))
    }

    /// The UEFI variable-store template stored with a firmware image
    /// (OVMF), copied into each QEMU VM's own store on first boot.
    pub fn firmware_vars_template(&self, id: &str) -> PathBuf {
        crate::paths::file_in(
            &self.settings.image_dir,
            &format!("{}.vars.fd", safe_stem(id)),
        )
    }

    /// A kernel image's kernel.
    pub fn kernel_path(&self, id: &str) -> PathBuf {
        crate::paths::file_in(
            &self.settings.image_dir,
            &format!("{}.kernel", safe_stem(id)),
        )
    }

    /// A kernel image's initramfs.
    pub fn kernel_initrd_path(&self, id: &str) -> PathBuf {
        crate::paths::file_in(
            &self.settings.image_dir,
            &format!("{}.initrd", safe_stem(id)),
        )
    }

    /// A kernel download's initramfs while it arrives.
    pub fn initrd_part_path(&self, id: &str) -> PathBuf {
        crate::paths::file_in(
            &self.settings.image_dir,
            &format!("{}.initrd.part", safe_stem(id)),
        )
    }

    /// The file an image's record stands for.
    pub fn image_file(&self, img: &Image) -> PathBuf {
        match img.kind {
            ImageKind::Disk => self.image_path(&img.id),
            ImageKind::Firmware => self.firmware_path(&img.id),
            ImageKind::Kernel => self.kernel_path(&img.id),
        }
    }

    /// Every file an image is made of, by the part name nodes copy it under
    /// (spec/14-clustering.md §9.2): `main` first, then a firmware's `vars`
    /// template or a kernel's `initrd`, which an image may lack.
    pub fn image_files(&self, img: &Image) -> Vec<(&'static str, PathBuf)> {
        image_parts(img.kind)
            .iter()
            .map(|p| {
                let name = part_file_name(&img.id, img.kind, p);
                (*p, crate::paths::file_in(&self.settings.image_dir, &name))
            })
            .collect()
    }

    pub fn part_path(&self, id: &str) -> PathBuf {
        crate::paths::file_in(
            &self.settings.image_dir,
            &format!("{}.qcow2.part", safe_stem(id)),
        )
    }

    /// The file of a disk on this node, whether or not it exists: for
    /// reading it (responses, metering). Changes to a disk go through its
    /// datastore's driver ([`Self::driver`]). A disk on a datastore this
    /// node can't reach gets the path it would have in `local`, which
    /// doesn't exist.
    /// Bytes `d`'s volume takes (metering's `disk.stored`). Blocks.
    pub fn stored_bytes(&self, d: &Disk) -> Option<u64> {
        self.driver(d).ok()?.stored_bytes(d)
    }

    pub fn disk_path(&self, d: &Disk) -> PathBuf {
        self.driver(d)
            .map(|dr| dr.binding(d).path().to_path_buf())
            .unwrap_or_else(|_| self.local.path(d))
    }

    /// The driver of `d`'s datastore on this node: `local`, or a registered
    /// `dir` datastore at this node's path to it (spec/24-storage.md S14). A
    /// datastore this node isn't on is refused rather than looked for
    /// somewhere else.
    pub fn driver(&self, d: &Disk) -> Result<Arc<dyn crate::datastore::StorageDriver>, ImageError> {
        use crate::datastore::record;
        if d.datastore == crate::datastore::LOCAL {
            return Ok(self.local.clone());
        }
        let missing = |why: &str| {
            ImageError::NotReady(format!(
                "disk {} is on datastore {}, {why}",
                d.name, d.datastore
            ))
        };
        let ds = record::find(&self.db, &d.datastore)
            .map_err(|e| ImageError::Io(e.to_string()))?
            .ok_or_else(|| missing("which doesn't exist"))?;
        let node = self.node_id.load();
        if !ds.on_node(&node) {
            return Err(missing("which this node isn't on"));
        }
        if let Some(d) = self.hyperstor_driver(&ds) {
            return Ok(Arc::new(d));
        }
        if let crate::datastore::record::DriverSpec::Lvm { thin_pool, .. } = &ds.driver {
            return Ok(Arc::new(crate::datastore::lvm::LvmDriver::new(
                ds.path_for(&node).to_string(),
                thin_pool.clone(),
                crate::datastore::lvm::socket_path(),
            )));
        }
        let root = std::path::Path::new(ds.path_for(&node));
        let dir = root.join("disks");
        crate::paths::checked_path(&dir).map_err(ImageError::Io)?;
        Ok(Arc::new(if ds.is_shared() {
            crate::datastore::file::FileDriver::shared(dir, root.join(".locks"))
        } else {
            crate::datastore::file::FileDriver::new(dir)
        }))
    }

    /// Whether `d` is on a shared datastore (S4): unbound, with a worker.
    pub fn is_shared(&self, d: &Disk) -> bool {
        d.datastore != crate::datastore::LOCAL
            && crate::datastore::record::find(&self.db, &d.datastore)
                .ok()
                .flatten()
                .is_some_and(|ds| ds.is_shared())
    }

    /// The node this manager works for (cluster attach and detach).
    pub fn set_node_id(&self, id: &str) {
        self.node_id.store(Arc::new(id.to_string()));
    }

    /// Whether `d` is moving off hyperstor to another kind of datastore
    /// (§8.6): its mover reads the volume through its `hyperstor-vhost`.
    pub fn moves_off_volume(&self, d: &Disk) -> bool {
        d.moving
            .as_ref()
            .is_some_and(|m| !self.datastore_is_hyperstor(&m.datastore))
            && self.is_hyperstor(d)
    }

    /// Whether datastores `a` and `b` (ids) name a disk's volume the same: the
    /// same datastore, or two pools of one hyperstor cluster, where a
    /// volume's id, the disk's, is the whole cluster's. Two hyperstor
    /// datastores that can't be told apart count as one.
    pub fn same_volume_ids(&self, a: &str, b: &str) -> bool {
        use crate::datastore::{hyperstor::cluster_of, record};
        if a == b {
            return true;
        }
        let hs = |id: &str| {
            let ds = record::find(&self.db, id).ok().flatten()?;
            ds.driver.is_hyperstor().then(|| cluster_of(&ds.driver))
        };
        match (hs(a), hs(b)) {
            (Some(Some(a)), Some(Some(b))) => a == b,
            (Some(_), Some(_)) => true,
            _ => false,
        }
    }

    /// [`Disk::lives_at`], and for an old copy on hyperstor, whether the
    /// disk is, or is moving, anywhere in that cluster: its volume there has
    /// the old copy's id, so removing the one would remove the other.
    pub fn lives_at(&self, d: &Disk, l: &LeftBehind) -> bool {
        d.lives_at(l)
            || (l.node.is_none()
                && std::iter::once(&d.datastore)
                    .chain(d.moving.as_ref().map(|m| &m.datastore))
                    .any(|at| *at != l.datastore && self.same_volume_ids(at, &l.datastore)))
    }

    /// Whether `d`'s volume is a file: on `local`, or a directory datastore.
    fn on_files(&self, d: &Disk) -> bool {
        use crate::datastore::record::DriverSpec;
        d.datastore == crate::datastore::LOCAL
            || crate::datastore::record::find(&self.db, &d.datastore)
                .ok()
                .flatten()
                .is_some_and(|ds| {
                    matches!(
                        ds.driver,
                        DriverSpec::Dir { .. } | DriverSpec::SharedDir { .. }
                    )
                })
    }

    /// Whether `d`'s file is on a directory every node shares.
    fn on_shared_dir(&self, d: &Disk) -> bool {
        use crate::datastore::record::DriverSpec;
        d.datastore != crate::datastore::LOCAL
            && crate::datastore::record::find(&self.db, &d.datastore)
                .ok()
                .flatten()
                .is_some_and(|ds| matches!(ds.driver, DriverSpec::SharedDir { .. }))
    }

    /// Whether `d` is on a hyperstor datastore (spec/24-storage.md §11.2).
    pub fn is_hyperstor(&self, d: &Disk) -> bool {
        d.datastore != crate::datastore::LOCAL
            && crate::datastore::record::find(&self.db, &d.datastore)
                .ok()
                .flatten()
                .is_some_and(|ds| ds.driver.is_hyperstor())
    }

    pub fn set_secrets(&self, s: Arc<dyn crate::cluster::runtime::SecretsKey>) {
        let _ = self.secrets.set(s);
    }

    /// A hyperstor datastore's identity, opened: on servers, whose key
    /// opens the sealed key; `None` elsewhere (S20, S22).
    /// Tests: where this node's `hyperstor-vhost` is, for one process that
    /// plays several nodes.
    #[doc(hidden)]
    pub fn __set_vhost_dir_for_tests(&self, dir: PathBuf) {
        let _ = self.vhost_dir.set(dir);
    }

    /// `ds`'s driver as this node uses it, if it is a hyperstor datastore.
    pub fn hyperstor_driver(
        &self,
        ds: &crate::datastore::record::Datastore,
    ) -> Option<crate::datastore::hyperstor::HyperstorDriver> {
        let d = crate::datastore::hyperstor::HyperstorDriver::of(ds, self.hyperstor_identity(ds))?
            .on_node(&self.node_id.load());
        if let Some(dir) = self.vhost_dir.get() {
            let ctl = d.ctl().to_path_buf();
            return Some(d.with_paths(dir.clone(), ctl));
        }
        Some(d)
    }

    pub fn hyperstor_identity(
        &self,
        ds: &crate::datastore::record::Datastore,
    ) -> Option<crate::datastore::hyperstor::Identity> {
        use crate::datastore::record::{DriverSpec, hyperstor_secret_owner};
        let DriverSpec::Hyperstor {
            identity: Some(id), ..
        } = &ds.driver
        else {
            return None;
        };
        let key = self
            .secrets
            .get()?
            .open_value(&hyperstor_secret_owner(&ds.id), "key")
            .ok()
            .flatten()?;
        Some(crate::datastore::hyperstor::Identity {
            cert: id.cert.clone(),
            key: zeroize::Zeroizing::new(key.to_string()),
            root: id.root.clone(),
        })
    }

    // ---- persistence -------------------------------------------------------

    /// Record a new image.
    fn insert_image(&self, img: &Image) -> Result<(), ImageError> {
        self.insert_image_with(img, None)
    }

    /// Records new image `img` and, with `op`, its pull's operation in the
    /// same write, the API's (spec/34-operations.md D29: neither is ever
    /// stored without the other).
    pub(crate) fn insert_image_with(
        &self,
        img: &Image,
        op: Option<&crate::operations::Op>,
    ) -> Result<(), ImageError> {
        let mut cache = glidex_raftstore::wait::write(&self.images).unwrap();
        self.write_image(img, op)?;
        cache.insert(img.id.clone(), img.clone());
        drop(cache);
        Ok(())
    }

    /// Update an image. Writers hold copies (the download task does for
    /// minutes), so two rules keep a deletion from being undone: an image
    /// no longer recorded stays gone (the write is dropped), and a
    /// requested deletion is kept.
    ///
    /// An image's `operation` goes with the write that ends its pull
    /// ([`Image::end_operation`]).
    pub fn put_image(&self, img: &Image) -> Result<(), ImageError> {
        self.put_image_with(img, None)
    }

    /// [`put_image`](Self::put_image), with `op`, a new operation of its
    /// pull (a retry's), in the same write, the API's.
    pub(crate) fn put_image_with(
        &self,
        img: &Image,
        op: Option<&crate::operations::Op>,
    ) -> Result<(), ImageError> {
        let mut cache = glidex_raftstore::wait::write(&self.images).unwrap();
        let Some(current) = cache.get(&img.id) else {
            return Ok(());
        };
        let mut img = img.clone();
        img.deletion_requested_at = img.deletion_requested_at.or(current.deletion_requested_at);
        img.end_operation();
        self.write_image(&img, op)?;
        cache.insert(img.id.clone(), img);
        drop(cache);
        Ok(())
    }

    /// Writes `img`, and with `op` that operation's new row, in one write:
    /// the API's when it starts an operation (spec/34-operations.md D15),
    /// else the images' own.
    fn write_image(
        &self,
        img: &Image,
        op: Option<&crate::operations::Op>,
    ) -> Result<(), ImageError> {
        let bytes = serde_json::to_vec(img).map_err(storage)?;
        let origin = match op {
            Some(_) => crate::store::Origin::Api,
            None => crate::store::Origin::Images,
        };
        let txn = self.db.begin(origin).map_err(storage)?;
        txn.open_table(IMAGES_TABLE)
            .map_err(storage)?
            .insert(img.id.as_str(), bytes.as_slice())
            .map_err(storage)?;
        if let Some(op) = op {
            let row = crate::operations::row(op).map_err(storage)?;
            txn.open_table(crate::store::TableId::Operations.definition())
                .map_err(storage)?
                .insert(op.meta.id.as_str(), row.as_slice())
                .map_err(storage)?;
        }
        txn.commit().map_err(storage)
    }

    /// Update the cached record only (download progress between persists),
    /// under the same rules as `put_image`.
    fn cache_image(&self, img: &Image) {
        let mut cache = glidex_raftstore::wait::write(&self.images).unwrap();
        if let Some(current) = cache.get(&img.id) {
            let mut img = img.clone();
            img.deletion_requested_at = img.deletion_requested_at.or(current.deletion_requested_at);
            img.end_operation();
            cache.insert(img.id.clone(), img);
            drop(cache);
        }
    }

    fn remove_image_record(&self, id: &str) -> Result<(), ImageError> {
        let mut cache = glidex_raftstore::wait::write(&self.images).unwrap();
        let txn = self
            .db
            .begin(crate::store::Origin::Images)
            .map_err(storage)?;
        txn.open_table(IMAGES_TABLE)
            .map_err(storage)?
            .remove(id)
            .map_err(storage)?;
        txn.commit().map_err(storage)?;
        cache.remove(id);
        drop(cache);
        Ok(())
    }

    pub fn put_disk(&self, d: &Disk) -> Result<(), ImageError> {
        let txn = self
            .db
            .begin(crate::store::Origin::Images)
            .map_err(storage)?;
        write_disk(&txn, d)?;
        txn.commit().map_err(storage)?;
        self.cache_disk(d);
        Ok(())
    }

    /// Changes disk `id` as the store has it, in one write, or leaves it when
    /// `f` answers `None`: the disk as written.
    pub(crate) fn update_stored_disk(
        &self,
        id: &str,
        f: impl FnOnce(&mut Disk) -> Option<()>,
    ) -> Result<Option<Disk>, ImageError> {
        let txn = self
            .db
            .begin(crate::store::Origin::Images)
            .map_err(storage)?;
        let found: Option<Disk> = txn
            .open_table(DISKS_TABLE)
            .map_err(storage)?
            .get(id)
            .map_err(storage)?
            .and_then(|v| serde_json::from_slice(v.value()).ok());
        let Some(mut d) = found else {
            return Ok(None);
        };
        if f(&mut d).is_none() {
            return Ok(None);
        }
        write_disk(&txn, &d)?;
        txn.commit().map_err(storage)?;
        self.cache_disk(&d);
        Ok(Some(d))
    }

    /// After a transaction that wrote `d` (see `persistence::VmStore::commit`).
    pub fn cache_disk(&self, d: &Disk) {
        self.disks.write().unwrap().insert(d.id.clone(), d.clone());
    }

    pub fn uncache_disk(&self, id: &str) {
        self.disks.write().unwrap().remove(id);
    }

    pub(crate) fn meta_get(&self, key: &str) -> Result<Option<Vec<u8>>, ImageError> {
        let txn = self.db.begin_read().map_err(storage)?;
        let t = txn.open_table(IMAGE_META_TABLE).map_err(storage)?;
        Ok(t.get(key).map_err(storage)?.map(|v| v.value().to_vec()))
    }

    pub(crate) fn meta_put(&self, key: &str, value: &[u8]) -> Result<(), ImageError> {
        let txn = self
            .db
            .begin(crate::store::Origin::Images)
            .map_err(storage)?;
        txn.open_table(IMAGE_META_TABLE)
            .map_err(storage)?
            .insert(key, value)
            .map_err(storage)?;
        txn.commit().map_err(storage)
    }

    // ---- lookup ------------------------------------------------------------

    pub fn list_images(&self) -> Vec<Image> {
        let mut v: Vec<Image> = glidex_raftstore::wait::read(&self.images)
            .unwrap()
            .values()
            .cloned()
            .collect();
        v.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.name.cmp(&b.name)));
        v
    }

    /// By id, then by a cluster image's name. A project image's name
    /// means it only within a project: [`get_image_in`](Self::get_image_in).
    pub fn get_image(&self, key: &str) -> Result<Image, ImageError> {
        self.get_image_in(key, None)
    }

    /// Image `key` as a request in `project` names it
    /// (spec/36-image-service.md I2): an id; `<project>/<name>`, that
    /// project's image; or a bare name, a cluster image's or, with a
    /// project, that project's own. A cluster image and a project image
    /// never share a name, so a bare name means one image at most. Whether
    /// the caller may use what this finds is for the caller to check.
    pub fn get_image_in(&self, key: &str, project: Option<&str>) -> Result<Image, ImageError> {
        let images = glidex_raftstore::wait::read(&self.images).unwrap();
        let found = images.get(key).or_else(|| match key.split_once('/') {
            Some((p, name)) => images
                .values()
                .find(|i| i.project.as_deref() == Some(p) && i.name == name),
            None => images.values().find(|i| {
                i.name == key && (i.project.is_none() || i.project.as_deref() == project)
            }),
        });
        found
            .cloned()
            .ok_or_else(|| ImageError::NotFound(format!("image not found: {}", key)))
    }

    /// Whether `name` is free for a new project image of `project` (I2):
    /// no cluster image has it, nor another image of that project.
    pub fn project_image_name_free(&self, project: &str, name: &str) -> Result<(), ImageError> {
        let images = glidex_raftstore::wait::read(&self.images).unwrap();
        match images.values().find(|i| {
            i.name == name && (i.project.is_none() || i.project.as_deref() == Some(project))
        }) {
            Some(i) if i.project.is_none() => Err(ImageError::AlreadyExists(format!(
                "{name} is a cluster image's name: a project image may not take it"
            ))),
            Some(_) => Err(ImageError::AlreadyExists(format!(
                "project {project} already has an image named {name}"
            ))),
            None => Ok(()),
        }
    }

    pub fn list_disks(&self) -> Vec<Disk> {
        let mut v: Vec<Disk> = self.disks.read().unwrap().values().cloned().collect();
        v.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.name.cmp(&b.name)));
        v
    }

    /// Disk `key`: an id, or a name that only one disk has. Names are
    /// unique per tenant (spec/19-tenancy.md D24): where a tenant is known,
    /// [`get_disk_in`](Self::get_disk_in) resolves them.
    pub fn get_disk(&self, key: &str) -> Result<Disk, ImageError> {
        self.get_disk_in(key, |_| true)
    }

    /// Disk `key`: an id, or a name among the disks of the projects
    /// `in_scope` accepts (a tenant's). A name two of them share is
    /// refused: give the id.
    pub fn get_disk_in(
        &self,
        key: &str,
        in_scope: impl Fn(&str) -> bool,
    ) -> Result<Disk, ImageError> {
        let disks = self.disks.read().unwrap();
        if let Some(d) = disks.get(key) {
            return Ok(d.clone());
        }
        let mut named = disks
            .values()
            .filter(|d| d.name == key && in_scope(&d.project));
        match (named.next(), named.next()) {
            (Some(d), None) => Ok(d.clone()),
            (Some(_), Some(_)) => Err(ImageError::Ambiguous(format!(
                "more than one disk is named {key}: give its id"
            ))),
            (None, _) => Err(ImageError::NotFound(format!("disk not found: {}", key))),
        }
    }

    /// Whether a disk of the projects `in_scope` accepts, other than
    /// `except`, is named `name`.
    pub fn disk_name_taken_in(
        &self,
        name: &str,
        in_scope: impl Fn(&str) -> bool,
        except: Option<&str>,
    ) -> bool {
        self.disks
            .read()
            .unwrap()
            .values()
            .any(|d| d.name == name && in_scope(&d.project) && Some(d.id.as_str()) != except)
    }

    pub fn linked_disks(&self, image_id: &str) -> Vec<Disk> {
        self.disks
            .read()
            .unwrap()
            .values()
            .filter(|d| matches!(&d.origin, DiskOrigin::Image { image_id: i, mode: CloneMode::Linked } if i == image_id))
            .cloned()
            .collect()
    }

    // ---- busy marks ----------------------------------------------------------

    /// Mark a disk busy with `op`; `409` if another operation holds it.
    pub fn begin(self: &Arc<Self>, id: &str, op: &'static str) -> Result<BusyGuard, ImageError> {
        let mut busy = self.busy.lock().unwrap();
        if let Some(other) = busy.get(id) {
            return Err(ImageError::Busy(format!("disk {} is busy ({})", id, other)));
        }
        busy.insert(id.to_string(), op);
        Ok(BusyGuard {
            mgr: self.clone(),
            id: id.to_string(),
        })
    }

    pub fn busy_op(&self, id: &str) -> Option<&'static str> {
        self.busy.lock().unwrap().get(id).copied()
    }

    /// See `ImageHold`. Taken under the same lock `delete_image` checks.
    pub fn hold_image(self: &Arc<Self>, image_id: &str) -> ImageHold {
        *self
            .holds
            .lock()
            .unwrap()
            .entry(image_id.to_string())
            .or_insert(0) += 1;
        ImageHold {
            mgr: self.clone(),
            image_id: image_id.to_string(),
        }
    }

    // ---- responses -------------------------------------------------------------

    pub fn image_response(&self, img: &Image, with_info: bool) -> ImageResponse {
        let path = self.image_file(img);
        let info = (with_info && img.status == ImageStatus::Ready && img.kind == ImageKind::Disk)
            .then(|| qemu_img::info(&path, Some(DiskFormat::Qcow2)).ok())
            .flatten();
        ImageResponse {
            id: img.id.clone(),
            name: img.name.clone(),
            kind: img.kind,
            hypervisor: img.hypervisor,
            source: img.source.clone(),
            status: img.status.clone(),
            format: img.format,
            virtual_size_bytes: img.virtual_size_bytes,
            file_size_bytes: img.file_size_bytes,
            sha256: img.sha256.clone(),
            arch: img.arch,
            created_at: img.created_at,
            verified: img.verified(),
            path: path.to_string_lossy().into_owned(),
            linked_disks: self
                .linked_disks(&img.id)
                .into_iter()
                .map(|d| d.name)
                .collect(),
            used_by_vms: Vec::new(),
            copies: Vec::new(),
            vars_template: img.is_firmware() && self.firmware_vars_template(&img.id).exists(),
            kernel: img.is_kernel().then(|| KernelResponse {
                release: img.kernel_release.clone(),
                cmdline: img.cmdline.clone(),
                initrd: img.initrd.clone(),
            }),
            for_image: img.for_image.clone(),
            owner: img.owner.clone(),
            info,
            deleting: img.deletion_requested_at.is_some(),
            operation: img.operation.clone(),
            project: img.project.clone(),
            shared_with: img.shared_with.clone(),
            upload: img.upload.clone(),
        }
    }

    /// `with_detail` runs `qemu-img info` (for a hyperstor volume, asks the
    /// driver its size) and reads the partition table; blocking, so only
    /// for single-disk responses.
    pub fn disk_response(&self, d: &Disk, with_detail: bool) -> DiskResponse {
        let path = self.disk_path(d);
        let busy_op = self.busy_op(&d.id);
        let status = match d.phase {
            DiskPhase::Pending => "pending",
            DiskPhase::Creating => "creating",
            DiskPhase::Failed => "failed",
            _ if busy_op.is_some() => "busy",
            DiskPhase::Resizing => "resizing",
            // The node holding the file says so (its disk controller sets
            // `Missing`); the server answering may not have the file at all.
            DiskPhase::Missing => "missing",
            _ => "ready",
        };
        // A hyperstor volume's path names it for the disk tools; it is no
        // file to look for, nor one `qemu-img info` opens (24-storage.md §11.2).
        let volume = crate::datastore::hyperstor::parse_tool_path(&path).is_some();
        let (info, table) = if !with_detail || status != "ready" {
            (None, None)
        } else if volume {
            let driver = self.driver(d).ok();
            let size = driver.as_ref().and_then(|dr| dr.volume_size(d));
            (
                size.map(|virtual_size| qemu_img::ImgInfo {
                    format: d.format.as_str().to_string(),
                    virtual_size,
                    actual_size: driver
                        .as_ref()
                        .and_then(|dr| dr.stored_bytes(d))
                        .unwrap_or(0),
                    backing_filename: None,
                    backing_format: None,
                    format_specific: None,
                    encrypted: false,
                }),
                partition::read_table(&path, d.format, size.unwrap_or(d.size_bytes))
                    .ok()
                    .flatten(),
            )
        } else if path.exists() {
            (
                qemu_img::info(&path, Some(d.format)).ok(),
                partition::read_table(&path, d.format, d.size_bytes)
                    .ok()
                    .flatten(),
            )
        } else {
            (None, None)
        };
        DiskResponse {
            id: d.id.clone(),
            name: d.name.clone(),
            project: d.project.clone(),
            format: d.format,
            size_bytes: d.size_bytes,
            origin: d.origin.clone(),
            attached_to: d.attached_to.clone(),
            node: d.node.clone(),
            node_name: d
                .node
                .as_deref()
                .and_then(|n| {
                    crate::node::NodeStore::new(self.db.clone())
                        .get(n)
                        .ok()
                        .flatten()
                })
                .map(|n| n.spec.name),
            pending_growpart: d.pending_growpart,
            status: status.to_string(),
            phase: d.phase,
            conditions: d.conditions.clone(),
            pending_size_bytes: d.resize.map(|r| r.size_bytes),
            owner: d.owner.clone(),
            deleting: d.deletion_requested_at.is_some(),
            busy_op: busy_op.map(str::to_string),
            path: path.to_string_lossy().into_owned(),
            created_at: d.created_at,
            info,
            partition_table: table,
            extend_root: None,
            warnings: Vec::new(),
            datastore: d.datastore.clone(),
            worker: d.worker.clone(),
            worker_name: d
                .worker
                .as_deref()
                .and_then(|n| {
                    crate::node::NodeStore::new(self.db.clone())
                        .get(n)
                        .ok()
                        .flatten()
                })
                .map(|n| n.spec.name),
            moving_to: d.moving.as_ref().map(|m| m.datastore.clone()),
            left_behind: d.left_behind.clone(),
            operation: d
                .operation
                .clone()
                .or_else(|| d.move_operation().map(str::to_string)),
        }
    }

    /// The cloud image catalog for `arch` (default: the host's).
    pub fn catalog(&self, arch: Option<Arch>) -> Vec<CatalogItem> {
        let Some(arch) = arch.or_else(Arch::host) else {
            return Vec::new();
        };
        let images = glidex_raftstore::wait::read(&self.images).unwrap();
        catalog::for_arch(arch)
            .map(|(e, img)| CatalogItem {
                key: e.key.to_string(),
                distro: e.distro.to_string(),
                release: e.release.to_string(),
                arch,
                url: img.url.to_string(),
                downloaded_image_id: images
                    .values()
                    .filter(|i| i.catalog_key() == Some(e.key) && i.arch == arch && i.usable())
                    .max_by_key(|i| i.created_at)
                    .map(|i| i.id.clone()),
            })
            .collect()
    }

    /// The firmware catalog for `arch` (default: the host's).
    pub fn firmware_catalog(&self, arch: Option<Arch>) -> Vec<FirmwareCatalogItem> {
        let Some(arch) = arch.or_else(Arch::host) else {
            return Vec::new();
        };
        let images = glidex_raftstore::wait::read(&self.images).unwrap();
        firmware::FIRMWARE_CATALOG
            .iter()
            .filter(|e| e.supports(arch))
            .map(|e| {
                let (source, url, hint) = match e.source {
                    firmware::FirmwareSource::Download { .. } => (
                        "download",
                        e.download_for(arch).map(|(u, _)| u.to_string()),
                        None,
                    ),
                    firmware::FirmwareSource::Deb { .. } => (
                        "debian",
                        e.download_for(arch).map(|(u, _)| u.to_string()),
                        None,
                    ),
                    firmware::FirmwareSource::Host { package, .. } => {
                        let file = e.host_file();
                        let hint = file
                            .is_none()
                            .then(|| format!("install the {} package", package));
                        ("host", file.map(|p| p.to_string_lossy().into_owned()), hint)
                    }
                };
                FirmwareCatalogItem {
                    key: e.key.to_string(),
                    name: e.name.to_string(),
                    hypervisor: e.hypervisor,
                    arch,
                    source,
                    available: hint.is_none(),
                    url,
                    hint,
                    version: e.version().to_string(),
                    downloaded_image_id: images
                        .values()
                        .filter(|i| i.firmware_key() == Some(e.key) && i.arch == arch && i.usable())
                        .max_by_key(|i| i.created_at)
                        .map(|i| i.id.clone()),
                }
            })
            .collect()
    }

    /// The firmware image a VM of `hypervisor` boots through when none is
    /// named: the newest usable one built for it, for `arch` when the VM
    /// has one (spec/14-clustering.md §9.2.1).
    pub fn default_firmware(
        &self,
        hypervisor: crate::hypervisor::HypervisorType,
        arch: Option<catalog::Arch>,
    ) -> Option<Image> {
        self.images
            .read()
            .unwrap()
            .values()
            .filter(|i| {
                let matches_hv = i.hypervisor == Some(hypervisor)
                    || (hypervisor == crate::hypervisor::HypervisorType::Pylon
                        && i.hypervisor
                            == Some(crate::hypervisor::HypervisorType::CloudHypervisor));
                i.is_firmware() && matches_hv && i.usable() && arch.is_none_or(|a| i.arch == a)
            })
            .max_by_key(|i| i.created_at)
            .cloned()
    }

    // ---- images ------------------------------------------------------------------

    /// Request an image's deletion (or a download's cancellation); the
    /// image controller finishes it (`finish_image_delete`). Refused while a
    /// disk depends on it: a linked disk (its backing file), a disk waiting
    /// for it, or a clone in progress.
    pub fn request_image_delete(&self, key: &str) -> Result<Image, ImageError> {
        self.request_image_delete_then(key, |_| Ok(()))
    }

    /// [`request_image_delete`](Self::request_image_delete), calling `before`
    /// once the delete is allowed, before it is written: a pull's operation
    /// is cancelled there (spec/34-operations.md D29), so a refused delete
    /// cancels nothing, and the image is never gone before its operation
    /// knows it was asked to stop.
    pub fn request_image_delete_then(
        &self,
        key: &str,
        before: impl FnOnce(&Image) -> Result<(), ImageError>,
    ) -> Result<Image, ImageError> {
        let img = self.get_image(key)?;
        if img.deletion_requested_at.is_some() {
            before(&img)?;
            return Ok(img);
        }
        // Held across the check and the write, so a clone that starts now
        // either sees the image deleting or blocks the delete.
        let holds = self.holds.lock().unwrap();
        if holds.contains_key(&img.id) {
            return Err(ImageError::InUse(format!(
                "image {} is being cloned into a new disk",
                img.name
            )));
        }
        let linked = self.linked_disks(&img.id);
        if !linked.is_empty() {
            return Err(ImageError::InUse(format!(
                "image {} is the backing file of linked disk(s): {}",
                img.name,
                linked
                    .iter()
                    .map(|d| d.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let waiting: Vec<String> = self
            .disks
            .read()
            .unwrap()
            .values()
            .filter(|d| {
                matches!(d.phase, DiskPhase::Pending | DiskPhase::Creating)
                    && matches!(&d.origin, DiskOrigin::Image { image_id, .. } if *image_id == img.id)
            })
            .map(|d| d.name.clone())
            .collect();
        if !waiting.is_empty() {
            return Err(ImageError::InUse(format!(
                "disk(s) waiting for image {}: {}",
                img.name,
                waiting.join(", ")
            )));
        }
        before(&img)?;
        let mut img = img;
        img.deletion_requested_at = Some(now());
        self.put_image(&img)?;
        drop(holds);
        Ok(img)
    }

    /// The image controller's half of a deletion: stop the download, then
    /// remove the record, then the files. A file that can't be removed is
    /// left as an orphan (spec/10-images.md §2) and logged.
    /// Remove the record and the files of an image being deleted. `false`
    /// when another round already did (a request's own round and the
    /// controller's can race to it).
    pub(crate) fn finish_image_delete(&self, id: &str) -> Result<bool, ImageError> {
        let img = match self.get_image(id) {
            Ok(img) => img,
            Err(ImageError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        if let Some(task) = self.tasks.lock().unwrap().remove(&img.id) {
            task.abort();
        }
        self.remove_image_record(&img.id)?;
        let files = self
            .image_files(&img)
            .into_iter()
            .map(|(_, p)| p)
            .chain([self.part_path(&img.id), self.initrd_part_path(&img.id)]);
        for p in files {
            match std::fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(path = %p.display(), "could not remove image file: {}", e),
            }
        }
        tracing::info!(image = %img.name, "image deleted");
        Ok(true)
    }
}

/// Write a disk record inside a caller's transaction, so it can commit
/// together with the VM that references it.
pub fn write_disk(txn: &crate::store::Tx<'_>, d: &Disk) -> Result<(), ImageError> {
    let bytes = serde_json::to_vec(d).map_err(storage)?;
    txn.open_table(DISKS_TABLE)
        .map_err(storage)?
        .insert(d.id.as_str(), bytes.as_slice())
        .map_err(storage)?;
    Ok(())
}

pub fn delete_disk_record(txn: &crate::store::Tx<'_>, id: &str) -> Result<(), ImageError> {
    txn.open_table(DISKS_TABLE)
        .map_err(storage)?
        .remove(id)
        .map_err(storage)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("64G"), Some(64 * GIB));
        assert_eq!(parse_size("512m"), Some(512 << 20));
        assert_eq!(parse_size("1000"), Some(1000));
        assert_eq!(parse_size("x"), None);
    }

    #[test]
    fn names() {
        assert!(validate_name("disk", "web-1_root.v2").is_ok());
        for bad in ["", ".hidden", "a/b", "../x", "a b", &"x".repeat(65)] {
            assert!(validate_name("disk", bad).is_err(), "{:?}", bad);
        }
    }

    /// A hyperstor disk's detail reads its partition table through
    /// hsctl: its path names a volume, not a file (issue #187).
    #[test]
    fn a_hyperstor_disk_shows_its_partition_table() {
        use crate::datastore::record::{Datastore, DriverSpec};
        let Some(sgdisk) = qemu_img::SGDISK.find() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        // The volume's bytes: a GPT with an ESP and a root.
        let img = dir.path().join("volume.raw");
        std::fs::File::create(&img)
            .unwrap()
            .set_len(64 << 20)
            .unwrap();
        let st = std::process::Command::new(sgdisk)
            .args([
                "-n",
                "1:2048:+8M",
                "-t",
                "1:ef00",
                "-n",
                "2:0:0",
                "-t",
                "2:8300",
            ])
            .arg(&img)
            .output()
            .unwrap();
        assert!(
            st.status.success(),
            "{}",
            String::from_utf8_lossy(&st.stderr)
        );
        // hsctl, standing in: `read-volume` copies the range asked.
        let log = dir.path().join("args");
        let ctl = dir.path().join("hsctl");
        crate::test_script::write_script(
            &ctl,
            &format!(
                "#!/bin/sh\necho \"$@\" >> {log}\n[ \"$3\" = read-volume ] || exit 1\ndd if={img} of=\"${{11}}\" bs=512 skip=$(($7 / 512)) count=$(($9 / 512)) 2>/dev/null\n",
                log = log.display(),
                img = img.display()
            ),
        );
        // SAFETY: test-only; no other test reads it.
        unsafe { std::env::set_var("GLIDEX_HYPERSTORCTL", &ctl) };

        let db = Arc::new(Db::create(dir.path().join("t.db")).unwrap());
        let ds = Datastore {
            id: "hs".into(),
            name: "hs".into(),
            driver: DriverSpec::Hyperstor {
                api: vec!["127.0.0.1:1".into()],
                map: "m:1".into(),
                pool: 1,
                identity: None,
                mgmt_url: None,
                addresses_checked: None,
                node_paths: Default::default(),
            },
            nodes: Vec::new(),
            default_for_disks: false,
            overcommit: true,
            created_at: 1,
        };
        db.write(
            crate::store::Origin::Api,
            |tx| -> Result<(), crate::store::StoreError> {
                tx.open_table(crate::store::TableId::Datastores.definition())?
                    .insert("hs", serde_json::to_vec(&ds).unwrap().as_slice())?;
                Ok(())
            },
        )
        .unwrap();
        let mgr = ImageManager::new(db, ImageSettings::from_env(dir.path())).unwrap();
        let d: Disk = serde_json::from_value(serde_json::json!({
            "id": "6f1c0d2e-9a4b-4c1d-8e2f-0123456789ab", "name": "root", "project": "p",
            "format": "raw", "size_bytes": 64u64 << 20, "origin": { "kind": "blank" },
            "created_at": 1, "phase": "ready", "datastore": "hs",
        }))
        .unwrap();

        let r = mgr.disk_response(&d, true);
        assert!(r.path.starts_with("hyperstor://m:1/"), "{}", r.path);
        let table = r.partition_table.expect("the volume's partition table");
        assert_eq!(table.partitions.len(), 2, "{table:?}");
        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(
            calls.contains("read-volume --id 6f1c0d2e9a4b4c1d8e2f0123456789ab --offset 0"),
            "{calls}"
        );
        // The list leaves the detail out.
        assert!(mgr.disk_response(&d, false).partition_table.is_none());
    }

    /// Names of project images (spec/36-image-service.md I2): a bare name
    /// is a cluster image's or the project's own, `<project>/<name>` names
    /// another project's, and a project image can't take a cluster
    /// image's name.
    #[test]
    fn project_image_names_mean_one_image() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("t.db")).unwrap());
        let mgr = ImageManager::new(db, ImageSettings::from_env(dir.path())).unwrap();
        let record = |id: &str, name: &str, project: Option<&str>| -> Image {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": name, "project": project,
                "source": {"kind": "url", "url": "https://example.com/x", "expected_sha256": null},
                "status": {"state": "ready"}, "format": "qcow2",
                "virtual_size_bytes": 1, "file_size_bytes": 1, "sha256": "",
                "arch": "x86_64", "created_at": 1,
            }))
            .unwrap()
        };
        mgr.insert_image(&record("c1", "base", None)).unwrap();
        mgr.insert_image(&record("a1", "mine", Some("pa"))).unwrap();
        mgr.insert_image(&record("b1", "mine", Some("pb"))).unwrap();
        let id = |k: &str, p: Option<&str>| mgr.get_image_in(k, p).map(|i| i.id).ok();
        assert_eq!(id("base", None).as_deref(), Some("c1"));
        assert_eq!(id("base", Some("pa")).as_deref(), Some("c1"));
        assert_eq!(id("mine", Some("pa")).as_deref(), Some("a1"));
        assert_eq!(id("mine", Some("pb")).as_deref(), Some("b1"));
        // Without a project, or from a third one, a bare name finds no
        // project's image.
        assert_eq!(id("mine", None), None);
        assert_eq!(id("mine", Some("pc")), None);
        assert_eq!(id("pb/mine", Some("pa")).as_deref(), Some("b1"));
        assert_eq!(
            id("b1", Some("pa")).as_deref(),
            Some("b1"),
            "by id: the caller checks"
        );
        assert_eq!(mgr.get_image("mine").ok().map(|i| i.id), None);

        assert!(matches!(
            mgr.project_image_name_free("pa", "base"),
            Err(ImageError::AlreadyExists(_))
        ));
        assert!(matches!(
            mgr.project_image_name_free("pa", "mine"),
            Err(ImageError::AlreadyExists(_))
        ));
        assert!(mgr.project_image_name_free("pc", "mine").is_ok());
    }

    #[test]
    fn image_cannot_be_deleted_while_a_clone_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("t.db")).unwrap());
        let mgr = ImageManager::new(db, ImageSettings::from_env(dir.path())).unwrap();
        let img = Image {
            id: "img-1".into(),
            name: "base".into(),
            kind: ImageKind::Disk,
            hypervisor: None,
            source: ImageSource::Url {
                url: "https://example.com/x.qcow2".into(),
                expected_sha256: None,
            },
            status: ImageStatus::Ready,
            format: DiskFormat::Qcow2,
            virtual_size_bytes: GIB,
            file_size_bytes: 0,
            sha256: String::new(),
            vars_sha256: None,
            arch: Arch::X86_64,
            created_at: 0,
            download: DownloadMeta::default(),
            retry_seq: 0,
            applied_retry_seq: 0,
            deletion_requested_at: None,
            pinned: Vec::new(),
            release: Vec::new(),
            linked_disks: Vec::new(),
            linked_disk_datastores: Default::default(),
            keep_server_copy: true,
            initrd: None,
            cmdline: None,
            kernel_release: None,
            for_image: None,
            owner: None,
            extract_node: None,
            operation: None,
            project: None,
            shared_with: Vec::new(),
            upload: None,
        };
        mgr.insert_image(&img).unwrap();
        let hold = mgr.hold_image("img-1");
        let second = mgr.hold_image("img-1");
        assert!(matches!(
            mgr.request_image_delete("base"),
            Err(ImageError::InUse(_))
        ));
        drop(hold);
        assert!(
            matches!(mgr.request_image_delete("base"), Err(ImageError::InUse(_))),
            "one hold left"
        );
        drop(second);
        let img = mgr.request_image_delete("base").unwrap();
        assert!(img.deletion_requested_at.is_some());
        // A writer holding an older copy keeps the deletion.
        let mut stale = img.clone();
        stale.deletion_requested_at = None;
        mgr.put_image(&stale).unwrap();
        assert!(
            mgr.get_image("base")
                .unwrap()
                .deletion_requested_at
                .is_some()
        );
        assert!(mgr.finish_image_delete("img-1").unwrap());
        assert!(
            !mgr.finish_image_delete("img-1").unwrap(),
            "a second round finds it done: no error (a request and the controller race to it)"
        );
        assert!(matches!(
            mgr.get_image("base"),
            Err(ImageError::NotFound(_))
        ));
        // ...and can't bring it back.
        mgr.put_image(&stale).unwrap();
        assert!(matches!(
            mgr.get_image("base"),
            Err(ImageError::NotFound(_))
        ));
    }

    #[test]
    fn record_json_shape() {
        let d = Disk::new(
            "i".into(),
            "n".into(),
            String::new(),
            DiskFormat::Qcow2,
            GIB,
            DiskOrigin::Image {
                image_id: "img".into(),
                mode: CloneMode::Linked,
            },
        );
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(
            v["origin"],
            serde_json::json!({"kind": "image", "image_id": "img", "mode": "linked"})
        );
        // Records from before the disk controller load as ready disks.
        let old: Disk = serde_json::from_value(serde_json::json!({
            "id": "i", "name": "n", "format": "qcow2", "size_bytes": 1, "origin": {"kind": "blank"}, "created_at": 0
        }))
        .unwrap();
        assert_eq!(
            (old.phase, old.applied_extend_root_seq),
            (DiskPhase::Ready, 0)
        );
        assert_eq!(v["format"], "qcow2");
        let s = serde_json::to_value(ImageStatus::Downloading {
            received_bytes: 1,
            total_bytes: None,
        })
        .unwrap();
        assert_eq!(s["state"], "downloading");
        assert_eq!(serde_json::to_value(ExtendMode::OnBoot).unwrap(), "on-boot");
    }

    /// Records written before datastores are `local`, and a `local` record
    /// is written as they were (spec/24-storage.md S3).
    #[test]
    fn disks_without_a_datastore_are_local_and_stay_so_written() {
        let old = serde_json::json!({ "id": "d", "name": "d", "project": "", "format": "qcow2", "size_bytes": 1048576,
            "origin": { "kind": "blank" }, "created_at": 1 });
        let d: Disk = serde_json::from_value(old).unwrap();
        assert_eq!(d.datastore, crate::datastore::LOCAL);
        let back = serde_json::to_value(&d).unwrap();
        assert!(back.get("datastore").is_none(), "{back}");
        let mut other = d;
        other.datastore = "nfs-1".into();
        assert_eq!(serde_json::to_value(&other).unwrap()["datastore"], "nfs-1");
    }
}
