//! The `hyperstor` driver (spec/24-storage.md §11.2): each disk is a volume of
//! a hyperstor cluster, served to its VM over vhost-user-blk by the node's
//! `hyperstor-vhost`.
//!
//! - **Managing volumes** (create, clone, expand, delete) goes to the
//!   cluster API over mutual TLS, as the `mgmt` identity glidex enrolled
//!   with a token (S20). Only servers hold it, so a hyperstor disk's worker
//!   is a server (S22).
//! - **Disk bytes** (filling a volume from an image, partition edits) go
//!   through `hsctl write-volume`/`read-volume`, straight to the map
//!   service, with no root and no block device (S21). For the partition
//!   code a volume is the path `hyperstor://<map>/<volume>`.
//! - **Staging** asks the node's `hyperstor-vhost` to attach the volume
//!   through its control socket and gives the hypervisor the socket it
//!   opens; a VM re-placed from a fenced node preempts (S23). Stopping the
//!   VM detaches.
//! - **Images**: one volume per image (its id derived from the image's),
//!   filled from the verified image file, with its snapshot `golden`; a
//!   linked disk is a clone of `golden`, instant and sharing its data.

use super::{Caps, Prepare, StorageDriver, VolumeBinding, VolumeSource};
use crate::images::qemu_img::{self, DiskFormat};
use crate::images::{Disk, DiskOrigin, ImageError};
use hyperstor_api::proto::hyperstor::v1 as pb;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The scheme of the paths that name volumes for the partition code.
pub const SCHEME: &str = "hyperstor://";
/// The snapshot of an image volume that disks are cloned from.
pub const GOLDEN: &str = "golden";
/// `hyperstor-vhost`'s directory, unless `GLIDEX_HYPERSTOR_VHOST_DIR` says
/// otherwise (hyperstor's default).
const VHOST_DIR: &str = "/run/hyperstor/vhost";
/// How long an API call may take.
const API_TIMEOUT: Duration = Duration::from_secs(30);

/// The certificate glidex enrolled with, opened (S20).
#[derive(Clone)]
pub struct Identity {
    pub cert: String,
    pub key: zeroize::Zeroizing<String>,
    pub root: String,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Identity(..)")
    }
}

#[derive(Debug)]
pub struct HyperstorDriver {
    /// The cluster API's addresses (`host:port`), tried in turn.
    api: Vec<String>,
    /// The map service's addresses, for `hsctl --map`.
    map: String,
    pool: u32,
    /// The datastore record's id: image volumes are named for it, so that
    /// another glidex cluster's in the same pool are told apart.
    datastore: String,
    /// Only on servers (S22).
    identity: Option<Identity>,
    vhost_dir: PathBuf,
    ctl: PathBuf,
    /// This node's id, named to `hyperstor-vhost` at attach so its lease
    /// says which node holds the volume (hyperstor D153).
    node: String,
}

/// The glidex project a disk's volume names to hyperstor (S33): its
/// project's id, which hyperstor resolves through the feed's link; none
/// for a disk an old record left without one.
fn project_of(disk: &Disk) -> Option<&str> {
    Some(disk.project.as_str()).filter(|p| !p.is_empty())
}

/// A disk whose project hyperstor hasn't linked waits (S34). Hyperstor
/// refuses it with `not_found`, "no project linked to directory project …"
/// (S33, hyperstor D311): the disk's tenant isn't admitted to the cluster
/// yet, or the directory's feed hasn't brought a new project yet, which
/// takes a minute or so. `NotReady` keeps the disk pending and retried
/// until it is linked, rather than making the volume in hyperstor's
/// `default` as S34's stopgap did (glidex#543).
fn unlinked_waits(e: ImageError) -> ImageError {
    match e {
        ImageError::Io(m) if m.contains("no project linked to directory project") => {
            ImageError::NotReady(format!(
                "{m}: waiting for hyperstor to link the disk's project (its tenant admitted to the hyperstor cluster, the project brought by the directory's feed)"
            ))
        }
        e => e,
    }
}

/// `CreateVolume` for volume `id`, in glidex project `project` when given
/// (`directory_project`, S33); without one hyperstor puts it in `default`.
fn create_request(
    pool: u32,
    id: &str,
    name: &str,
    size: u64,
    project: Option<&str>,
) -> pb::CreateVolumeRequest {
    pb::CreateVolumeRequest {
        pool,
        size,
        name: name.to_string(),
        id: id.to_string(),
        directory_project: project.unwrap_or_default().to_string(),
        ..Default::default()
    }
}

/// `CloneVolume` of `origin`'s snapshot `epoch` as `new_id`, in glidex
/// project `project` (S33).
fn clone_request(
    origin: &str,
    epoch: u64,
    name: &str,
    new_id: &str,
    project: Option<&str>,
) -> pb::CloneVolumeRequest {
    pb::CloneVolumeRequest {
        id: origin.to_string(),
        epoch,
        name: name.to_string(),
        new_id: new_id.to_string(),
        directory_project: project.unwrap_or_default().to_string(),
        ..Default::default()
    }
}

/// `CreateGroupSnapshot` of `disks`' volumes, as group `name`
/// (spec/33-agent-sandboxes.md D2).
fn group_request(disks: &[&Disk], name: &str) -> pb::CreateGroupSnapshotRequest {
    pb::CreateGroupSnapshotRequest {
        ids: disks.iter().map(|d| volume_id(d)).collect(),
        name: name.to_string(),
        ..Default::default()
    }
}

/// The group and each volume's epoch from hyperstor's answer, checking that
/// every volume asked for has a snapshot in it.
fn group_of(
    disks: &[&Disk],
    group: String,
    members: Vec<(String, Option<u64>)>,
) -> Result<super::GroupSnapshot, ImageError> {
    let epochs: std::collections::BTreeMap<String, u64> = members
        .into_iter()
        .filter_map(|(id, epoch)| Some((id, epoch?)))
        .collect();
    if let Some(d) = disks.iter().find(|d| !epochs.contains_key(&volume_id(d))) {
        return Err(ImageError::Io(format!(
            "hyperstor's snapshot group {group} has no snapshot of disk {}",
            d.name
        )));
    }
    Ok(super::GroupSnapshot { group, epochs })
}

/// `hyperstor-vhost`'s directory on this node.
pub fn vhost_dir() -> PathBuf {
    std::env::var_os("GLIDEX_HYPERSTOR_VHOST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(VHOST_DIR))
}

/// Hyperstor's `hsctl`, unless `GLIDEX_HSCTL` (or `GLIDEX_HYPERSTORCTL`,
/// its name before) names another. A server with a hyperstor release
/// from before v0.0.9 has it as `hyperstorctl`, which is run when no
/// `hsctl` is on `PATH`; later releases install that name as a link to
/// `hsctl`.
pub fn ctl_path() -> PathBuf {
    ctl_from(
        std::env::var_os("GLIDEX_HSCTL").or_else(|| std::env::var_os("GLIDEX_HYPERSTORCTL")),
        std::env::var_os("PATH"),
    )
}

/// Tests' `hsctl`s by the map address their datastores name
/// (`hyperstor_fake::fake_ctl`): drivers of those run it.
#[cfg(test)]
pub(crate) static TEST_CTL: std::sync::Mutex<std::collections::BTreeMap<String, PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The `hsctl` a driver for map service `map` runs.
fn ctl_for(_map: &str) -> PathBuf {
    #[cfg(test)]
    if let Some(p) = TEST_CTL.lock().unwrap().get(_map) {
        return p.clone();
    }
    ctl_path()
}

/// [`ctl_path`] from the variable's value and `PATH`.
fn ctl_from(named: Option<std::ffi::OsString>, path: Option<std::ffi::OsString>) -> PathBuf {
    if let Some(p) = named {
        return PathBuf::from(p);
    }
    let on_path = |name: &str| {
        path.as_ref()
            .is_some_and(|p| std::env::split_paths(p).any(|d| d.join(name).is_file()))
    };
    if !on_path("hsctl") && on_path("hyperstorctl") {
        return PathBuf::from("hyperstorctl");
    }
    PathBuf::from("hsctl")
}

/// A disk's volume id: its UUID's 32 hex digits, or a hash of its id.
pub fn volume_id(disk: &Disk) -> String {
    id_of(&disk.id, "glidex-disk:")
}

/// A refused `hyperstor-vhost` request: the error, and for `held` the
/// label of the lease that holds the volume (hyperstor D153).
#[derive(Debug)]
struct VhostRefusal {
    error: Box<ImageError>,
    holder: Option<String>,
    /// `busy`: a client is connected to the disk, or the service is taking
    /// it back after a restart.
    busy: bool,
}

impl From<ImageError> for VhostRefusal {
    fn from(error: ImageError) -> Self {
        VhostRefusal {
            error: Box::new(error),
            holder: None,
            busy: false,
        }
    }
}

/// Whether a hold labelled `holder` is stale for a VM starting on node
/// `me` (S26): another node's `hyperstor-vhost` (`vhost:<node>`), or this
/// node's own when its `hyperstor-vhost` doesn't have the volume
/// (`attached_here`, asked only then): a hold left from before a reboot
/// or a restart of the service. A tool's (`hsctl`) and an unnamed
/// service's (`vhost`) are not.
pub fn stale_hold(holder: &str, me: &str, attached_here: impl FnOnce() -> bool) -> bool {
    match holder.strip_prefix("vhost:") {
        Some("") => false,
        Some(n) if n == me => !attached_here(),
        Some(_) => true,
        None => false,
    }
}

/// The volumes attached here (`attached`) that this node should let go
/// (S26): each a glidex disk's (`disks`: volume and the node its VM is
/// placed on, if any) whose VM is placed on another node. A disk whose VM
/// is placed nowhere, or isn't known, keeps its hold: a VM starting here
/// is placed nowhere while its disks attach, and a VM not loaded yet may
/// be running here. Volumes glidex doesn't know are left alone.
pub fn stale_here(
    attached: &[String],
    disks: &[(String, Option<String>)],
    me: &str,
) -> Vec<String> {
    attached
        .iter()
        .filter(|v| {
            disks
                .iter()
                .find(|(d, _)| d == *v)
                .is_some_and(|(_, node)| node.as_deref().is_some_and(|n| n != me))
        })
        .cloned()
        .collect()
}

/// Whether a `hello` answer offers live migration (protocol 3's
/// `live_migration` feature).
fn has_live_migration(hello: &serde_json::Value) -> bool {
    has_feature(hello, "live_migration")
}

/// Whether a `hello` answer says a standby volume's requests are held
/// until its promotion (`standby_hold`, CMKL-APEX/hyperstor#444), not
/// failed as before hyperstor#438 (spec/32-live-migration.md §7).
fn has_standby_hold(hello: &serde_json::Value) -> bool {
    has_feature(hello, "standby_hold")
}

fn has_feature(hello: &serde_json::Value, feature: &str) -> bool {
    hello["features"]
        .as_array()
        .is_some_and(|f| f.iter().any(|f| f == feature))
}

/// An image's volume id, derived from the image's (one per datastore: the
/// datastore is another cluster, or another pool).
pub fn image_volume_id(image_id: &str, datastore: &str) -> String {
    hyperstor_pki::sha256_hex(format!("glidex-image:{image_id}:on:{datastore}").as_bytes())[..32]
        .to_string()
}

/// The id image volumes had before they were per datastore: one per image,
/// so two datastores on one hyperstor cluster wanted the same id, and the
/// second, listing only its own pool, retried "exists" for ever.
fn legacy_image_volume_id(image_id: &str) -> String {
    hyperstor_pki::sha256_hex(format!("glidex-image:{image_id}").as_bytes())[..32].to_string()
}

/// Which id `image_id`'s volume on `datastore` has, from the volumes of its
/// pool (`(id, name)`): one made before ids were per datastore, named for
/// this datastore, is kept (its disks are clones of it); else the
/// datastore's own (spec/24-storage.md S28).
fn pick_image_volume_id<'a>(
    image_id: &str,
    datastore: &str,
    listed: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> String {
    let legacy = legacy_image_volume_id(image_id);
    let name = image_volume_name(image_id, datastore);
    if listed.into_iter().any(|(id, n)| id == legacy && n == name) {
        legacy
    } else {
        image_volume_id(image_id, datastore)
    }
}

fn image_volume_name(image_id: &str, datastore: &str) -> String {
    format!("glidex image {image_id} on {datastore}")
}

/// `id` as a volume id: a UUID as it is, anything else hashed under
/// `domain` (so a disk and an image named alike get different ids).
fn id_of(id: &str, domain: &str) -> String {
    match uuid::Uuid::parse_str(id) {
        Ok(u) => u.simple().to_string(),
        Err(_) => hyperstor_pki::sha256_hex(format!("{domain}{id}").as_bytes())[..32].to_string(),
    }
}

/// The sha256 of raw image `file` as a `size`-byte volume holds it: its
/// bytes, then zeros to `size` (a volume is never shorter than the image;
/// a file is never longer than its volume). Blocks.
pub fn raw_digest(file: &Path, size: u64) -> Result<String, ImageError> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(file)
        .map_err(|e| ImageError::Io(format!("{}: {e}", file.display())))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n: u64 = 0;
    while n < size {
        let want = buf.len().min((size - n) as usize);
        let got = f
            .read(&mut buf[..want])
            .map_err(|e| ImageError::Io(format!("{}: {e}", file.display())))?;
        if got == 0 {
            break;
        }
        h.update(&buf[..got]);
        n += got as u64;
    }
    buf.fill(0);
    while n < size {
        let want = buf.len().min((size - n) as usize);
        h.update(&buf[..want]);
        n += want as u64;
    }
    Ok(crate::cluster::pki::hex(&h.finalize()))
}

/// The path the partition code reads and writes `volume` through.
pub fn tool_path(map: &str, volume: &str) -> String {
    format!("{SCHEME}{map}/{volume}")
}

/// `(map, volume)` of a path [`tool_path`] made.
pub fn parse_tool_path(p: &Path) -> Option<(String, String)> {
    let s = p.to_str()?.strip_prefix(SCHEME)?;
    let (map, vol) = s.rsplit_once('/')?;
    (!map.is_empty() && vol.len() == 32).then(|| (map.to_string(), vol.to_string()))
}

/// The disk's serial number as its guest sees it (frontends.md §11.1):
/// the first 20 characters of its id without dashes.
pub fn serial(disk: &Disk) -> String {
    disk.id.replace('-', "").chars().take(20).collect()
}

fn ctl_err(what: &str, e: std::io::Error) -> ImageError {
    ImageError::NotReady(format!("hsctl ({what}): {e}"))
}

/// Reads `len` bytes of `path`'s volume at `offset` into `out`.
pub fn read_region(path: &Path, offset: u64, len: u64, out: &Path) -> Result<(), ImageError> {
    read_region_with(&ctl_path(), path, offset, len, out)
}

fn read_region_with(
    ctl: &Path,
    path: &Path,
    offset: u64,
    len: u64,
    out: &Path,
) -> Result<(), ImageError> {
    let (map, vol) = parse_tool_path(path)
        .ok_or_else(|| ImageError::Io(format!("{}: not a volume", path.display())))?;
    run_ctl(
        ctl,
        &[
            "--map",
            &map,
            "read-volume",
            "--id",
            &vol,
            "--offset",
            &offset.to_string(),
            "--size",
            &len.to_string(),
            "--out",
            &out.to_string_lossy(),
        ],
    )
}

/// Writes `file` into `path`'s volume at `offset`, holding its lease.
pub fn write_region(path: &Path, file: &Path, offset: u64, sparse: bool) -> Result<(), ImageError> {
    write_region_with(&ctl_path(), path, file, offset, sparse)
}

fn write_region_with(
    ctl: &Path,
    path: &Path,
    file: &Path,
    offset: u64,
    sparse: bool,
) -> Result<(), ImageError> {
    let (map, vol) = parse_tool_path(path)
        .ok_or_else(|| ImageError::Io(format!("{}: not a volume", path.display())))?;
    let off = offset.to_string();
    let f = file.to_string_lossy();
    let mut args = vec![
        "--map",
        &map,
        "write-volume",
        "--id",
        &vol,
        "--offset",
        &off,
        "--file",
        &f,
    ];
    if sparse {
        args.push("--sparse");
    }
    run_ctl(ctl, &args)
}

fn run_ctl(ctl: &Path, args: &[&str]) -> Result<(), ImageError> {
    let out = std::process::Command::new(ctl)
        .args(args)
        .output()
        .map_err(|e| ctl_err(&ctl.to_string_lossy(), e))?;
    if out.status.success() {
        return Ok(());
    }
    let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
    // Another client has the volume (its VM runs elsewhere).
    if msg.contains("attached by") {
        return Err(ImageError::Busy(msg));
    }
    Err(ImageError::Tool {
        tool: "hsctl".into(),
        stderr: msg,
    })
}

/// Runs `f` on a runtime of its own, on a thread of its own: the driver's
/// methods block, and may be called from inside another runtime. A Tokio
/// worker waits for it in `block_in_place` (up to the API's timeout per
/// address), so the worker's runtime keeps driving its I/O.
fn block_on<T: Send>(f: impl std::future::Future<Output = T> + Send) -> T {
    glidex_raftstore::wait::blocking(|| {
        std::thread::scope(|s| {
            s.spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime")
                    .block_on(f)
            })
            .join()
            .expect("the API call's thread")
        })
    })
}

/// An API error as the image code's.
/// Whether hyperstor's answer says the volume isn't there (any more).
/// Purge deleted disk `id`'s volume, all of it, from the trash
/// (spec/33-agent-sandboxes.md D24).
fn purge_request(id: &str) -> pb::PurgeFromTrashRequest {
    pb::PurgeFromTrashRequest {
        id: id_of(id, "glidex-disk:"),
        epoch: None,
        ..Default::default()
    }
}

/// What a server's work on a moving disk's volume ends with once it isn't
/// its to do any more.
fn changed() -> ImageError {
    ImageError::Stopped("the disk's move changed meanwhile".into())
}

fn is_gone(m: &str) -> bool {
    m.contains("no such volume") || m.contains("not found") || m.contains("no volume ")
}

fn api_err(e: connectrpc::ConnectError) -> ImageError {
    use connectrpc::ErrorCode as C;
    let msg = e.message.clone().unwrap_or_else(|| "request failed".into());
    match e.code {
        C::Unavailable | C::DeadlineExceeded => ImageError::NotReady(format!("hyperstor: {msg}")),
        C::FailedPrecondition => ImageError::Busy(format!("hyperstor: {msg}")),
        C::InvalidArgument | C::OutOfRange => ImageError::invalid_disk(format!("hyperstor: {msg}")),
        // `pool_full` (hyperstor D182): no new volume until space is freed.
        C::ResourceExhausted => ImageError::InsufficientStorage {
            message: format!("hyperstor: {msg}"),
            details: serde_json::json!({ "reason": "pool_full" }),
        },
        _ => ImageError::Io(format!("hyperstor: {msg}")),
    }
}

/// How a hyperstor operation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HsState {
    Running,
    Done,
    Failed,
    Cancelled,
}

/// A hyperstor operation (its `OperationService`), as the mover of a move
/// between two pools follows it (spec/24-storage.md S41).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HsOperation {
    pub id: String,
    pub state: HsState,
    /// How far it has got, of `total`: for a move, MiB of the volume gone
    /// through, of its size.
    pub done: u32,
    pub total: u32,
    pub message: String,
}

impl HsOperation {
    fn of(o: &pb::Operation) -> Self {
        let state = match o.state.as_known() {
            Some(pb::OperationState::OPERATION_STATE_DONE) => HsState::Done,
            Some(pb::OperationState::OPERATION_STATE_FAILED) => HsState::Failed,
            Some(pb::OperationState::OPERATION_STATE_CANCELLED) => HsState::Cancelled,
            _ => HsState::Running,
        };
        HsOperation {
            id: o.id.clone(),
            state,
            done: o.done,
            total: o.total,
            message: o.message.clone(),
        }
    }

    /// The bytes a move has gone through, for a disk of `size` bytes:
    /// hyperstor counts MiB, capped at the disk's size.
    pub fn bytes(&self, size: u64) -> u64 {
        (u64::from(self.done) << 20).min(size)
    }
}

/// What hyperstor names a move's operation's target (`MoveVolume`).
pub fn move_target(volume: &str, pool: u32) -> String {
    format!("volume {volume} to pool {pool}")
}

/// The hyperstor cluster a hyperstor datastore is a pool of: the cluster
/// its identity names (`hyperstor://<cluster>/mgmt/<name>`). `None` for
/// another driver, or a record without an identity.
pub fn cluster_of(driver: &super::record::DriverSpec) -> Option<String> {
    let super::record::DriverSpec::Hyperstor {
        identity: Some(id), ..
    } = driver
    else {
        return None;
    };
    hyperstor_pki::Identity::parse(&id.name).map(|i| i.cluster)
}

impl HyperstorDriver {
    pub fn new(
        api: Vec<String>,
        map: String,
        pool: u32,
        datastore: String,
        identity: Option<Identity>,
    ) -> Self {
        Self {
            ctl: ctl_for(&map),
            api,
            map,
            pool,
            datastore,
            identity,
            vhost_dir: vhost_dir(),
            node: String::new(),
        }
    }

    /// The driver as node `node` uses it: its attaches name the node.
    pub fn on_node(mut self, node: &str) -> Self {
        self.node = node.to_string();
        self
    }

    /// `ds`'s driver, if it is a hyperstor datastore.
    pub fn of(ds: &super::record::Datastore, identity: Option<Identity>) -> Option<Self> {
        let super::record::DriverSpec::Hyperstor { api, map, pool, .. } = &ds.driver else {
            return None;
        };
        Some(Self::new(
            api.clone(),
            map.clone(),
            *pool,
            ds.id.clone(),
            identity,
        ))
    }

    /// What image `image_id`'s volume is called.
    fn image_volume_name(&self, image_id: &str) -> String {
        image_volume_name(image_id, &self.datastore)
    }

    /// The id `image_id`'s volume has on this datastore ([`pick_image_volume_id`]).
    fn image_volume_of(&self, image_id: &str) -> Result<String, ImageError> {
        let vols = self.volumes()?;
        Ok(pick_image_volume_id(
            image_id,
            &self.datastore,
            vols.iter().map(|v| (v.id.as_str(), v.name.as_str())),
        ))
    }

    /// Deletes this datastore's image volumes whose image `live` says is
    /// gone: those a disk's clone kept (in hyperstor's trash) when the
    /// image went, once the clone is purged (spec/24-storage.md S24).
    /// Returns how many went.
    pub fn collect_image_volumes(&self, live: impl Fn(&str) -> bool) -> Result<usize, ImageError> {
        let suffix = format!(" on {}", self.datastore);
        let mut gone = 0;
        for v in self.volumes()? {
            let Some(image) = v
                .name
                .strip_prefix("glidex image ")
                .and_then(|n| n.strip_suffix(&suffix))
            else {
                continue;
            };
            // One being purged is on its way already.
            let ours = v.id == image_volume_id(image, &self.datastore)
                || v.id == legacy_image_volume_id(image);
            if live(image) || !ours || v.state != "active" {
                continue;
            }
            match self.delete(&v.id) {
                Ok(()) => gone += 1,
                // Clones still need it.
                Err(ImageError::Busy(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(gone)
    }

    /// TLS as glidex's identity.
    fn tls(&self) -> Result<std::sync::Arc<connectrpc::rustls::ClientConfig>, ImageError> {
        let id = self.identity.as_ref().ok_or_else(|| {
            ImageError::NotReady(
                "hyperstor volumes are managed from glidex's servers, which hold its identity"
                    .into(),
            )
        })?;
        let tls = hyperstor_pki::client_config(&id.cert, &id.key, &id.root)
            .map_err(|e| ImageError::Io(format!("hyperstor identity: {e}")))?;
        Ok(std::sync::Arc::new(tls))
    }

    /// The pool's usable total and free bytes (hyperstor D156) and how full
    /// it is (hyperstor D27), from the first address whose member knows
    /// them: only the map service's leader hears the devices' reports.
    /// `None` when none does (an older hyperstor, or a device yet to
    /// report).
    pub fn space(&self) -> Result<Option<PoolSpace>, ImageError> {
        let tls = self.tls()?;
        block_on(async {
            let (mut answered, mut last) = (false, None);
            for a in &self.api {
                let Ok(uri) = format!("https://{a}").parse::<http::Uri>() else {
                    continue;
                };
                let client = hyperstor_api::ClusterServiceClient::new(
                    connectrpc::client::HttpClient::with_tls(tls.clone()),
                    connectrpc::client::ClientConfig::new(uri).with_default_timeout(API_TIMEOUT),
                );
                match client.get_status(pb::GetStatusRequest::default()).await {
                    Ok(s) => {
                        answered = true;
                        if let Some(space) = pool_space(&s.into_owned().pools, self.pool) {
                            return Ok(Some(space));
                        }
                    }
                    Err(e) => last = Some(e),
                }
            }
            match last {
                Some(e) if !answered => Err(api_err(e)),
                _ => Ok(None),
            }
        })
    }

    /// Calls the cluster API through each address in turn while one is
    /// unreachable.
    fn call<T, F, Fut>(&self, f: F) -> Result<T, ImageError>
    where
        T: Send,
        F: Fn(hyperstor_api::ClusterServiceClient<connectrpc::client::HttpClient>) -> Fut + Sync,
        Fut: std::future::Future<Output = Result<T, connectrpc::ConnectError>> + Send,
    {
        self.call_on(hyperstor_api::ClusterServiceClient::new, f)
    }

    /// [`Self::call`] on the trash's service.
    fn trash<T, F, Fut>(&self, f: F) -> Result<T, ImageError>
    where
        T: Send,
        F: Fn(hyperstor_api::TrashServiceClient<connectrpc::client::HttpClient>) -> Fut + Sync,
        Fut: std::future::Future<Output = Result<T, connectrpc::ConnectError>> + Send,
    {
        self.call_on(hyperstor_api::TrashServiceClient::new, f)
    }

    fn call_on<C, T, F, Fut>(
        &self,
        make: fn(connectrpc::client::HttpClient, connectrpc::client::ClientConfig) -> C,
        f: F,
    ) -> Result<T, ImageError>
    where
        T: Send,
        F: Fn(C) -> Fut + Sync,
        Fut: std::future::Future<Output = Result<T, connectrpc::ConnectError>> + Send,
    {
        let tls = self.tls()?;
        block_on(async {
            let mut last = None;
            for a in &self.api {
                let Ok(uri) = format!("https://{a}").parse::<http::Uri>() else {
                    continue;
                };
                let config =
                    connectrpc::client::ClientConfig::new(uri).with_default_timeout(API_TIMEOUT);
                let client = make(
                    connectrpc::client::HttpClient::with_tls(tls.clone()),
                    config,
                );
                match f(client).await {
                    Err(e) if e.code == connectrpc::ErrorCode::Unavailable => last = Some(e),
                    r => return r.map_err(api_err),
                }
            }
            Err(last.map_or_else(
                || ImageError::NotReady("no hyperstor API address".into()),
                api_err,
            ))
        })
    }

    fn volumes(&self) -> Result<Vec<pb::Volume>, ImageError> {
        let pool = self.pool;
        self.call(|c| async move {
            c.list_volumes(pb::ListVolumesRequest {
                pool,
                ..Default::default()
            })
            .await
            .map(|r| r.into_owned().volumes)
        })
    }

    fn volume(&self, id: &str) -> Result<Option<pb::Volume>, ImageError> {
        Ok(self.volumes()?.into_iter().find(|v| v.id == id))
    }

    /// This datastore's pool.
    pub fn pool(&self) -> u32 {
        self.pool
    }

    /// Whether volume `id` is in this datastore's pool: where a move to it
    /// has put it once hyperstor switched it (S41).
    pub fn holds_volume(&self, id: &str) -> Result<bool, ImageError> {
        Ok(self.volume(id)?.is_some())
    }

    /// [`Self::call`] on the operations' service.
    fn operations<T, F, Fut>(&self, f: F) -> Result<T, ImageError>
    where
        T: Send,
        F: Fn(hyperstor_api::OperationServiceClient<connectrpc::client::HttpClient>) -> Fut + Sync,
        Fut: std::future::Future<Output = Result<T, connectrpc::ConnectError>> + Send,
    {
        self.call_on(hyperstor_api::OperationServiceClient::new, f)
    }

    /// `MoveVolume(id, pool)` (S41): hyperstor moves the detached volume to
    /// `pool`, keeping its id, as its operation, which this answers. A
    /// refusal (attached, snapshots, a pool outside the tenant's realm) is
    /// hyperstor's, with its message.
    pub fn move_volume_to(&self, id: &str, pool: u32) -> Result<HsOperation, ImageError> {
        let id = id.to_string();
        let r = self.call(|c| {
            let id = id.clone();
            async move {
                c.move_volume(pb::MoveVolumeRequest {
                    id,
                    pool,
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned().operation.into_option())
            }
        })?;
        r.map(|o| HsOperation::of(&o)).ok_or_else(|| {
            ImageError::Io("hyperstor: MoveVolume answered without its operation".into())
        })
    }

    /// Hyperstor's operation `id`.
    pub fn operation(&self, id: &str) -> Result<HsOperation, ImageError> {
        let id = id.to_string();
        self.operations(|c| {
            let id = id.clone();
            async move {
                c.get_operation(pb::GetOperationRequest {
                    id,
                    ..Default::default()
                })
                .await
                .map(|r| HsOperation::of(&r.into_owned()))
            }
        })
    }

    /// The running move of volume `id` to pool `pool`, if hyperstor has one
    /// (`ListOperations`, which lists every operation the caller sees): a
    /// mover that restarted follows it rather than starting another (S41).
    pub fn running_move(&self, id: &str, pool: u32) -> Result<Option<HsOperation>, ImageError> {
        let ops = self.operations(|c| async move {
            c.list_operations(pb::ListOperationsRequest::default())
                .await
                .map(|r| r.into_owned().operations)
        })?;
        let target = move_target(id, pool);
        Ok(ops
            .iter()
            .filter(|o| o.kind == "move" && o.target.eq_ignore_ascii_case(&target))
            .map(HsOperation::of)
            .find(|o| o.state == HsState::Running))
    }

    /// `CancelOperation(id)`: hyperstor stops a move before its switch, and
    /// finishes one past it. The operation as it is then.
    pub fn cancel_operation(&self, id: &str) -> Result<HsOperation, ImageError> {
        let id = id.to_string();
        self.operations(|c| {
            let id = id.clone();
            async move {
                c.cancel_operation(pb::CancelOperationRequest {
                    id,
                    ..Default::default()
                })
                .await
                .map(|r| HsOperation::of(&r.into_owned()))
            }
        })
    }

    /// Make volume `id`; a disk's names its glidex project (S33), an
    /// image's names none.
    fn create(
        &self,
        id: &str,
        name: &str,
        size: u64,
        project: Option<&str>,
    ) -> Result<(), ImageError> {
        let req = create_request(self.pool, id, name, size, project);
        self.call(|c| {
            let req = req.clone();
            async move { c.create_volume(req).await.map(|_| ()) }
        })
        .map_err(unlinked_waits)
    }

    fn delete(&self, id: &str) -> Result<(), ImageError> {
        let id = id.to_string();
        let r = self.call(|c| {
            let id = id.clone();
            async move {
                c.delete_volume(pb::DeleteVolumeRequest {
                    id,
                    ..Default::default()
                })
                .await
                .map(|_| ())
            }
        });
        match r {
            // Gone already.
            Err(ImageError::Io(m)) if is_gone(&m) => Ok(()),
            r => r,
        }
    }

    /// Whether volume `id` is in hyperstor's trash, where its id stays
    /// taken until it is purged.
    fn in_trash(&self, id: &str) -> Result<bool, ImageError> {
        let pool = self.pool;
        let items = self.trash(|c| async move {
            c.list_trash(pb::ListTrashRequest {
                pool,
                ..Default::default()
            })
            .await
            .map(|r| r.into_owned().items)
        })?;
        Ok(items.iter().any(|i| i.kind == "volume" && i.id == id))
    }

    /// Purges volume `id` from the trash; it goes in the background.
    fn purge(&self, id: &str) -> Result<(), ImageError> {
        let id = id.to_string();
        let r = self.trash(|c| {
            let id = id.clone();
            async move {
                c.purge_from_trash(pb::PurgeFromTrashRequest {
                    id,
                    ..Default::default()
                })
                .await
                .map(|_| ())
            }
        });
        match r {
            // Not in the trash (purged already, or never deleted).
            Err(ImageError::Busy(_)) => Ok(()),
            Err(ImageError::Io(m)) if is_gone(&m) => Ok(()),
            r => r,
        }
    }

    /// Removes a volume a creation left (it never held a disk's data) for
    /// good, so that its id can be made again (spec/24-storage.md S25):
    /// deleted, it would stay in hyperstor's trash, and its id with it.
    fn discard(&self, id: &str) -> Result<(), ImageError> {
        self.delete(id)?;
        self.purge(id)
    }

    /// Makes the empty volume, of `size` bytes, that `disk` moves onto
    /// (§8.6), anew whatever is there, for as long as `still` says the move
    /// is this server's to prepare.
    pub fn make_for_move(
        &self,
        disk: &Disk,
        size: u64,
        still: &dyn Fn() -> bool,
    ) -> Result<(), ImageError> {
        let id = volume_id(disk);
        self.free_id_while(&id, still)?;
        if !still() {
            return Err(changed());
        }
        match self.create(&id, &disk.name, size, project_of(disk)) {
            // Another server's, which had the lead a moment ago: again.
            Err(ImageError::Io(m)) if m.contains("exists") => Err(ImageError::Busy(m)),
            r => r,
        }
    }

    /// Removes for good the volume of a move of `disk` that won't happen
    /// (S25), for as long as `still` says it is this server's to remove.
    pub fn discard_for_move(
        &self,
        disk: &Disk,
        still: &dyn Fn() -> bool,
    ) -> Result<(), ImageError> {
        let id = volume_id(disk);
        if !still() {
            return Err(changed());
        }
        self.delete(&id)?;
        // There may have been none.
        if self.in_trash(&id)? {
            if !still() {
                return Err(changed());
            }
            self.purge(&id)?;
        }
        Ok(())
    }

    /// Makes `id` free to create (S25), or a deleted disk's volume gone for
    /// good (S46): a volume under it is deleted and purged, and the purge
    /// waited for, up to 2 min. A volume being
    /// purged (`deleting`) still holds the id, out of the trash.
    fn free_id(&self, id: &str) -> Result<(), ImageError> {
        self.free_id_while(id, &|| true)
    }

    /// [`Self::free_id`], asking `still` right before each thing it removes:
    /// a server that lost the lead meanwhile must not take a volume that is
    /// a disk's by now.
    fn free_id_while(&self, id: &str, still: &dyn Fn() -> bool) -> Result<(), ImageError> {
        let (mut deleted, mut purged) = (false, false);
        for _ in 0..120 {
            let found = self.volume(id)?;
            if !still() {
                return Err(changed());
            }
            match found {
                Some(v) if v.state == "active" && !deleted => {
                    self.delete(id)?;
                    deleted = true;
                    continue;
                }
                // Being purged (or a delete still landing): wait.
                Some(_) => {}
                None if !self.in_trash(id)? => return Ok(()),
                None if !purged => {
                    if !still() {
                        return Err(changed());
                    }
                    self.purge(id)?;
                    purged = true;
                }
                None => {}
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Err(ImageError::NotReady(format!(
            "hyperstor volume {id} is still being deleted; its id is taken until then"
        )))
    }

    fn expand(&self, id: &str, size: u64) -> Result<(), ImageError> {
        let id = id.to_string();
        self.call(|c| {
            let id = id.clone();
            async move {
                c.expand_volume(pb::ExpandVolumeRequest {
                    id,
                    size,
                    ..Default::default()
                })
                .await
                .map(|_| ())
            }
        })
    }

    fn golden(&self, id: &str) -> Result<Option<u64>, ImageError> {
        let id = id.to_string();
        let snaps = self.call(|c| {
            let id = id.clone();
            async move {
                c.list_snapshots(pb::ListSnapshotsRequest {
                    id,
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned().snapshots)
            }
        })?;
        Ok(snaps
            .into_iter()
            .find(|s| s.name == GOLDEN && s.state != "deleting")
            .map(|s| s.epoch))
    }

    /// A `size`-byte volume `id` holding image `file` (any format qemu-img
    /// reads), written with zero blocks skipped. Returns the sha256 of the
    /// raw content written (spec/36-image-service.md I13).
    fn fill_from_image(
        &self,
        id: &str,
        name: &str,
        file: &Path,
        size: u64,
        project: Option<&str>,
    ) -> Result<String, ImageError> {
        // Converted first, so that the volume exists only while it is
        // written (holding its lease: another worker sees it filling).
        let tmp = tempfile::Builder::new()
            .prefix(".gx-hyperstor")
            .tempdir()
            .map_err(|e| ImageError::Io(format!("temporary directory: {e}")))?;
        let raw = tmp.path().join("image.raw");
        qemu_img::convert(file, DiskFormat::Qcow2, &raw, DiskFormat::Raw)?;
        let digest = raw_digest(&raw, size)?;
        self.create(id, name, size, project)?;
        let r = write_region_with(
            &self.ctl,
            Path::new(&tool_path(&self.map, id)),
            &raw,
            0,
            true,
        );
        if r.is_err() {
            let _ = self.discard(id);
        }
        r.map(|()| digest)
    }

    /// The image volume for `image_id`, with its `golden` snapshot, made
    /// from `file` when there is none yet. Two workers making it at once
    /// is settled by the volume's id: the second waits for the first's
    /// snapshot, or redoes a volume the first left unfinished.
    fn image_volume(
        &self,
        image_id: &str,
        file: &Path,
        size: u64,
    ) -> Result<(String, u64), ImageError> {
        self.image_volume_made(image_id, file, size)
            .map(|(id, epoch, _)| (id, epoch))
    }

    /// [`Self::image_volume`], with the raw content's sha256 when this
    /// call wrote it.
    fn image_volume_made(
        &self,
        image_id: &str,
        file: &Path,
        size: u64,
    ) -> Result<(String, u64, Option<String>), ImageError> {
        let id = self.image_volume_of(image_id)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(30 * 60);
        // Each round makes progress or waits; a few rounds of another
        // worker's volume coming and going, and it's that worker's error.
        let mut rounds = 0;
        loop {
            rounds += 1;
            if rounds > 20 {
                return Err(ImageError::Busy(format!(
                    "image {image_id}'s volume keeps changing under this worker"
                )));
            }
            match self.volume(&id)? {
                Some(_) => {
                    if let Some(epoch) = self.golden(&id)? {
                        return Ok((id, epoch, None));
                    }
                    let v = self.volume(&id)?;
                    let filling = v.as_ref().is_some_and(|v| !v.attached_by.is_empty());
                    if !filling {
                        // Left unfinished by a worker that stopped: redo it.
                        self.free_id(&id)?;
                        continue;
                    }
                    // Waiting doesn't count as a round.
                    rounds -= 1;
                    if std::time::Instant::now() > deadline {
                        return Err(ImageError::Busy(format!(
                            "image {image_id}'s volume is still being filled"
                        )));
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
                None => {
                    // Free if a deleted one is still in the trash.
                    self.free_id(&id)?;
                    // Shared by every project's disks: in hyperstor's
                    // `default` (S33).
                    let digest = match self.fill_from_image(
                        &id,
                        &self.image_volume_name(image_id),
                        file,
                        size,
                        None,
                    ) {
                        Ok(d) => d,
                        // Another worker made it first.
                        Err(ImageError::Io(m)) if m.contains("exists") => continue,
                        Err(e) => return Err(e),
                    };
                    let (vid, name) = (id.clone(), GOLDEN.to_string());
                    let snap = self.call(|c| {
                        let (id, name) = (vid.clone(), name.clone());
                        async move {
                            c.create_snapshot(pb::CreateSnapshotRequest {
                                id,
                                name,
                                ..Default::default()
                            })
                            .await
                            .map(|r| r.into_owned().snapshot.into_option().map(|s| s.epoch))
                        }
                    })?;
                    let epoch =
                        snap.ok_or_else(|| ImageError::Io("no snapshot in the answer".into()))?;
                    return Ok((id, epoch, Some(digest)));
                }
            }
        }
    }

    /// The images' home copy of image `image_id` (spec/36-image-service.md
    /// I12, I13): its volume, made from `file` (the checked image, any
    /// format qemu-img reads) when there is none, and the sha256 of its
    /// raw content. A volume made before (for a linked disk) is read back
    /// and must hold what `file` converts to. Returns `(volume, raw sha256)`.
    pub fn home_volume(
        &self,
        image_id: &str,
        file: &Path,
        size: u64,
    ) -> Result<(String, String), ImageError> {
        let (id, _, made) = self.image_volume_made(image_id, file, size)?;
        if let Some(digest) = made {
            return Ok((id, digest));
        }
        let tmp = tempfile::Builder::new()
            .prefix(".gx-hyperstor")
            .tempdir()
            .map_err(|e| ImageError::Io(format!("temporary directory: {e}")))?;
        let raw = tmp.path().join("image.raw");
        qemu_img::convert(file, DiskFormat::Qcow2, &raw, DiskFormat::Raw)?;
        let want = raw_digest(&raw, size)?;
        let _ = std::fs::remove_file(&raw);
        let back = tmp.path().join("volume.raw");
        self.read_volume(&id, size, &back)?;
        let have = raw_digest(&back, size)?;
        if have != want {
            return Err(ImageError::Io(format!(
                "image {image_id}'s volume {id} doesn't hold the image"
            )));
        }
        Ok((id, want))
    }

    /// The first `size` bytes of volume `id` into file `out`.
    pub fn read_volume(&self, id: &str, size: u64, out: &Path) -> Result<(), ImageError> {
        read_region_with(
            &self.ctl,
            Path::new(&tool_path(&self.map, id)),
            0,
            size,
            out,
        )
    }

    /// Delete image `image_id`'s volume (its golden snapshot with it); one
    /// gone already is fine, one that disks still clone from is refused.
    pub fn delete_image_volume(&self, image_id: &str) -> Result<(), ImageError> {
        self.delete(&self.image_volume_of(image_id)?)
    }

    /// The binding the partition code works on, for `id`.
    fn tool_binding_of(&self, id: &str) -> VolumeBinding {
        VolumeBinding::VhostUserBlk {
            socket: String::new(),
            volume: id.to_string(),
            map: self.map.clone(),
        }
    }

    /// One request to the node's `hyperstor-vhost` (hyperstor D117).
    fn vhost(&self, req: serde_json::Value) -> Result<serde_json::Value, ImageError> {
        self.vhost_call(req).map_err(|e| *e.error)
    }

    /// [`Self::vhost`], keeping a `held` answer's holder: the label of the
    /// lease that holds the volume (hyperstor D153).
    fn vhost_call(&self, req: serde_json::Value) -> Result<serde_json::Value, VhostRefusal> {
        // Up to a minute: off the worker on a Tokio runtime's.
        glidex_raftstore::wait::blocking(|| self.vhost_call_now(req))
    }

    fn vhost_call_now(&self, req: serde_json::Value) -> Result<serde_json::Value, VhostRefusal> {
        let path = self.vhost_dir.join("control.sock");
        let unavailable = |e: std::io::Error| {
            VhostRefusal::from(ImageError::NotReady(format!(
                "hyperstor-vhost ({}): {e}",
                path.display()
            )))
        };
        let mut s = std::os::unix::net::UnixStream::connect(&path).map_err(unavailable)?;
        s.set_read_timeout(Some(Duration::from_secs(60)))
            .map_err(unavailable)?;
        writeln!(s, "{req}").map_err(unavailable)?;
        let mut line = String::new();
        BufReader::new(s)
            .read_line(&mut line)
            .map_err(unavailable)?;
        let v: serde_json::Value = serde_json::from_str(&line)
            .map_err(|e| ImageError::Io(format!("hyperstor-vhost's answer: {e}")))?;
        if let Some(e) = v.get("error") {
            let code = e["code"].as_str().unwrap_or("");
            let msg = format!("hyperstor-vhost: {}", e["message"].as_str().unwrap_or(""));
            return Err(VhostRefusal {
                holder: (code == "held").then(|| e["holder"].as_str().unwrap_or("").to_string()),
                busy: code == "busy",
                error: Box::new(match code {
                    "held" => ImageError::Busy(msg),
                    "unavailable" => ImageError::NotReady(msg),
                    "not_found" => ImageError::Io(msg),
                    _ => ImageError::Io(msg),
                }),
            });
        }
        Ok(v["ok"].clone())
    }

    /// Attaches `disk`'s volume on this node, preempting its holder when
    /// `preempt` (a VM re-placed from a fenced node, S23).
    pub fn attach(&self, disk: &Disk, preempt: bool) -> Result<VolumeBinding, ImageError> {
        self.attach_take(disk, if preempt { "preempt" } else { "attach" })
            .map_err(|e| *e.error)
    }

    /// Attaches `disk`'s volume for a VM starting here, which glidex
    /// records as running nowhere (S26): a hold by another node's
    /// `hyperstor-vhost` is one left by a crash or a failed detach, and so
    /// is this node's own when its `hyperstor-vhost` doesn't have the
    /// volume (left from before a reboot); either is preempted, which cuts
    /// off that volume's lease only (hyperstor D150, D153). A tool's hold
    /// (a disk operation on a server) is waited for.
    pub fn attach_starting(&self, disk: &Disk, preempt: bool) -> Result<VolumeBinding, ImageError> {
        if preempt {
            return self.attach(disk, true);
        }
        match self.attach_take(disk, "attach") {
            Err(VhostRefusal {
                holder: Some(h), ..
            }) if stale_hold(&h, &self.node, || {
                // Can't tell: not taken.
                self.attached_volumes()
                    .map_or(true, |v| v.contains(&volume_id(disk)))
            }) =>
            {
                tracing::warn!(
                    disk = %disk.name,
                    holder = %h,
                    "a VM's disk has a stale hyperstor-vhost hold: preempting it (S26)"
                );
                self.attach(disk, true)
            }
            r => r.map_err(|e| *e.error),
        }
    }

    /// Attaches `disk`'s volume for a move's copy (spec/24-storage.md S52).
    /// Only this node's own hold is taken over, one its `hyperstor-vhost`
    /// no longer has (S31): what anyone else holds is waited for.
    pub fn attach_moving(&self, disk: &Disk) -> Result<VolumeBinding, ImageError> {
        let refused = match self.attach_take(disk, "attach") {
            Ok(b) => return Ok(b),
            Err(r) => r,
        };
        let own = format!("vhost:{}", self.node);
        if !self.node.is_empty()
            && refused.holder.as_deref() == Some(own.as_str())
            && self
                .attached_volumes()
                .is_ok_and(|v| !v.contains(&volume_id(disk)))
        {
            tracing::warn!(disk = %disk.name, "a moving disk's volume has a stale hold of this node's: preempting it (S31)");
            return self.attach(disk, true);
        }
        Err(match (refused.busy, *refused.error) {
            (true, ImageError::Io(m)) => ImageError::Busy(m),
            (_, e) => e,
        })
    }

    fn attach_take(&self, disk: &Disk, take: &str) -> Result<VolumeBinding, VhostRefusal> {
        let volume = volume_id(disk);
        let mut args = serde_json::json!({
            "volume": volume,
            "serial": serial(disk),
            "take": take,
        });
        if !self.node.is_empty() {
            args["holder"] = self.node.clone().into();
        }
        let ok = self.vhost_call(serde_json::json!({
            "id": 1,
            "op": "attach",
            "args": args,
        }))?;
        let socket = ok["socket"].as_str().ok_or_else(|| {
            VhostRefusal::from(ImageError::Io("hyperstor-vhost gave no socket".into()))
        })?;
        Ok(VolumeBinding::VhostUserBlk {
            socket: socket.to_string(),
            volume,
            map: self.map.clone(),
        })
    }

    /// Detaches `disk`'s volume from this node; one not attached here is
    /// fine.
    pub fn detach(&self, disk: &Disk) -> Result<(), ImageError> {
        match self.vhost(serde_json::json!({
            "id": 1,
            "op": "detach",
            "args": { "volume": volume_id(disk) },
        })) {
            Ok(_) => Ok(()),
            Err(ImageError::Io(m)) if m.contains("isn't attached") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The volumes attached to this node's `hyperstor-vhost`.
    pub fn attached_volumes(&self) -> Result<Vec<String>, ImageError> {
        self.listed(|_| true)
    }

    /// The volumes this node's `hyperstor-vhost` holds the lease of: those
    /// attached here but a migration's target standing by as a delegate
    /// (`"role": "delegate"`, spec/32-live-migration.md §7), whose VM is
    /// still placed on the source. Older services list no role: all holds.
    pub fn held_volumes(&self) -> Result<Vec<String>, ImageError> {
        self.listed(|d| d["role"] != "delegate")
    }

    fn listed(&self, keep: impl Fn(&serde_json::Value) -> bool) -> Result<Vec<String>, ImageError> {
        let ok = self.vhost(serde_json::json!({"id": 1, "op": "list"}))?;
        Ok(ok["disks"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|d| keep(d))
                    .filter_map(|d| d["volume"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Whether this node's `hyperstor-vhost` can take part in a live
    /// migration (`live_migration` in `hello`'s features, protocol 3): the
    /// dirty log, the drain and the delegate (spec/32-live-migration.md
    /// §7). Whether the storage nodes can hand a lease over is checked by
    /// the target's [`Self::attach_delegate`], before any memory is copied.
    pub fn live_migration(&self) -> Result<bool, ImageError> {
        Ok(has_live_migration(&self.hello()?))
    }

    /// `hyperstor-vhost`'s answer to `hello`: its protocol, features and
    /// (hyperstor#440) the identity it presents.
    pub fn hello(&self) -> Result<serde_json::Value, ImageError> {
        self.vhost(serde_json::json!({"id": 1, "op": "hello"}))
    }

    /// On a migration's source: adds a delegate to the lease of `disk`'s
    /// volume, attached here, and returns its identity for the target.
    pub fn delegate(&self, disk: &Disk) -> Result<String, ImageError> {
        let ok = self.vhost(serde_json::json!({
            "id": 1,
            "op": "delegate",
            "args": { "volume": volume_id(disk) },
        }))?;
        ok["delegate"]
            .as_str()
            .filter(|d| !d.is_empty())
            .map(str::to_string)
            .ok_or_else(|| ImageError::Io("hyperstor-vhost gave no delegate".into()))
    }

    /// On a migration's target: attaches `disk`'s volume as the source's
    /// delegate `delegate`, standing by. The receiving hypervisor connects
    /// to the socket and reads; writes are refused until
    /// [`Self::promote`]. A cluster whose storage nodes can't hand the
    /// lease over refuses it (`invalid`).
    pub fn attach_delegate(
        &self,
        disk: &Disk,
        delegate: &str,
    ) -> Result<VolumeBinding, ImageError> {
        let volume = volume_id(disk);
        let mut args = serde_json::json!({
            "volume": volume,
            "serial": serial(disk),
            "delegate": delegate,
        });
        if !self.node.is_empty() {
            args["holder"] = self.node.clone().into();
        }
        let ok = self.vhost(serde_json::json!({"id": 1, "op": "attach", "args": args}))?;
        let socket = ok["socket"]
            .as_str()
            .ok_or_else(|| ImageError::Io("hyperstor-vhost gave no socket".into()))?;
        Ok(VolumeBinding::VhostUserBlk {
            socket: socket.to_string(),
            volume,
            map: self.map.clone(),
        })
    }

    /// On a migration's target, at the switch: makes the delegate attached
    /// here the holder of `disk`'s volume. Returns the leases being fenced
    /// (the source's), which happens in the background. Sending it again
    /// after a lost answer succeeds.
    pub fn promote(&self, disk: &Disk) -> Result<Vec<String>, ImageError> {
        let ok = self.vhost(serde_json::json!({
            "id": 1,
            "op": "promote",
            "args": { "volume": volume_id(disk) },
        }))?;
        Ok(ok["fencing"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|f| f.as_str().map_or_else(|| f.to_string(), str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// On the source of a cancelled migration: removes delegate `delegate`
    /// from `disk`'s lease and fences it. Detach the target first
    /// ([`Self::detach_forced`]).
    pub fn release_delegate(&self, disk: &Disk, delegate: &str) -> Result<(), ImageError> {
        self.vhost(serde_json::json!({
            "id": 1,
            "op": "undelegate",
            "args": { "volume": volume_id(disk), "delegate": delegate },
        }))
        .map(|_| ())
    }

    /// Detaches `disk`'s volume though a hypervisor is connected: a
    /// cancelled migration's target, whose receiving hypervisor holds the
    /// socket. One not attached here is fine.
    pub fn detach_forced(&self, disk: &Disk) -> Result<(), ImageError> {
        match self.vhost(serde_json::json!({
            "id": 1,
            "op": "detach",
            "args": { "volume": volume_id(disk), "force": true },
        })) {
            Ok(_) => Ok(()),
            Err(ImageError::Io(m)) if m.contains("isn't attached") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Detaches volume `volume` from this node; one not attached here is
    /// fine.
    pub fn detach_volume(&self, volume: &str) -> Result<(), ImageError> {
        match self.vhost(serde_json::json!({
            "id": 1,
            "op": "detach",
            "args": { "volume": volume },
        })) {
            Ok(_) => Ok(()),
            Err(ImageError::Io(m)) if m.contains("isn't attached") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Whether this node's `hyperstor-vhost` answers.
    pub fn vhost_answers(&self) -> Result<(), ImageError> {
        self.vhost(serde_json::json!({"id": 1, "op": "hello"}))
            .map(|_| ())
    }

    /// Whether the cluster API answers to the identity (servers only).
    pub fn api_answers(&self) -> Result<(), ImageError> {
        self.volumes().map(|_| ())
    }

    pub fn has_identity(&self) -> bool {
        self.identity.is_some()
    }

    pub fn ctl(&self) -> &Path {
        &self.ctl
    }

    /// Where `hyperstor-vhost`'s sockets are, and which `hsctl`
    /// runs (tests).
    pub fn with_paths(mut self, vhost_dir: PathBuf, ctl: PathBuf) -> Self {
        self.vhost_dir = vhost_dir;
        self.ctl = ctl;
        self
    }
}

impl StorageDriver for HyperstorDriver {
    fn capabilities(&self) -> Caps {
        Caps {
            linked_clones: true,
            shrink: false,
        }
    }

    fn binding(&self, disk: &Disk) -> VolumeBinding {
        let volume = volume_id(disk);
        VolumeBinding::VhostUserBlk {
            socket: self
                .vhost_dir
                .join(format!("{volume}.sock"))
                .to_string_lossy()
                .into_owned(),
            volume,
            map: self.map.clone(),
        }
    }

    fn exists(&self, disk: &Disk) -> Result<bool, ImageError> {
        Ok(self.volume(&volume_id(disk))?.is_some())
    }

    fn create_volume(
        &self,
        disk: &Disk,
        size: u64,
        source: VolumeSource<'_>,
        prepare: Prepare<'_>,
    ) -> Result<(), ImageError> {
        let id = volume_id(disk);
        // Left by an attempt that didn't finish: there is no rename to
        // build it aside (a volume under the disk's id is not yet the
        // disk's until this returns).
        self.free_id(&id)?;
        let made = match source {
            VolumeSource::Blank => self.create(&id, &disk.name, size, project_of(disk)),
            VolumeSource::Snapshot { volume, epoch } => {
                let req = clone_request(volume, epoch, &disk.name, &id, project_of(disk));
                self.call(|c| {
                    let req = req.clone();
                    async move { c.clone_volume(req).await.map(|_| ()) }
                })
                .map_err(unlinked_waits)
            }
            VolumeSource::Image {
                path,
                size_bytes,
                linked: false,
            } => self
                .fill_from_image(
                    &id,
                    &disk.name,
                    path,
                    size.max(size_bytes),
                    project_of(disk),
                )
                .map(|_| ()),
            VolumeSource::Image {
                path,
                size_bytes,
                linked: true,
            } => {
                let DiskOrigin::Image { image_id, .. } = &disk.origin else {
                    return Err(ImageError::invalid_disk("a linked disk names its image"));
                };
                let (origin, epoch) = self.image_volume(image_id, path, size_bytes)?;
                let req = clone_request(&origin, epoch, &disk.name, &id, project_of(disk));
                self.call(|c| {
                    let req = req.clone();
                    async move { c.clone_volume(req).await.map(|_| ()) }
                })
                .map_err(unlinked_waits)
                .and_then(|()| {
                    if size > size_bytes {
                        self.expand(&id, size)
                    } else {
                        Ok(())
                    }
                })
            }
        };
        let r = made.and_then(|()| prepare(&self.tool_binding_of(&id)));
        if r.is_err() {
            let _ = self.discard(&id);
        }
        r
    }

    fn copy_in(
        &self,
        disk: &Disk,
        _from: &Path,
        _from_format: DiskFormat,
        _flatten: bool,
        _prepare: Prepare<'_>,
    ) -> Result<(), ImageError> {
        Err(ImageError::invalid_disk(format!(
            "disk {} can't be moved onto a hyperstor datastore yet",
            disk.name
        )))
    }

    fn delete_volume(&self, disk: &Disk) -> Result<(), ImageError> {
        self.delete(&volume_id(disk))
    }

    fn snapshot_group(
        &self,
        disks: &[&Disk],
        name: &str,
    ) -> Result<super::GroupSnapshot, ImageError> {
        let req = group_request(disks, name);
        let (group, members) = self.call(|c| {
            let req = req.clone();
            async move {
                c.create_group_snapshot(req).await.map(|r| {
                    let r = r.into_owned();
                    let members = r
                        .members
                        .into_iter()
                        .map(|m| (m.id, m.snapshot.into_option().map(|s| s.epoch)))
                        .collect::<Vec<_>>();
                    (r.group, members)
                })
            }
        })?;
        group_of(disks, group, members)
    }

    fn clone_volume_at(&self, origin: &Disk, epoch: u64, fork: &Disk) -> Result<(), ImageError> {
        let id = volume_id(fork);
        // Left by an attempt that didn't finish.
        self.free_id(&id)?;
        let req = clone_request(&volume_id(origin), epoch, &fork.name, &id, project_of(fork));
        self.call(|c| {
            let req = req.clone();
            async move { c.clone_volume(req).await.map(|_| ()) }
        })
        .map_err(unlinked_waits)
    }

    fn delete_snapshot_group(&self, group: &str) -> Result<(), ImageError> {
        let group = group.to_string();
        match self.call(|c| {
            let group = group.clone();
            async move {
                c.delete_group_snapshot(pb::DeleteGroupSnapshotRequest {
                    group,
                    ..Default::default()
                })
                .await
                .map(|_| ())
            }
        }) {
            // Gone already: deleting twice is fine.
            Err(ImageError::Io(m)) if is_gone(&m) => Ok(()),
            other => other,
        }
    }

    fn purge_volume(&self, disk: &Disk) -> Result<(), ImageError> {
        self.free_id(&volume_id(disk))
    }

    fn purge_from_trash(&self, id: &str) -> Result<(), ImageError> {
        let req = purge_request(id);
        match self.trash(|c| {
            let req = req.clone();
            async move { c.purge_from_trash(req).await.map(|_| ()) }
        }) {
            // Purged already.
            Err(ImageError::Io(m)) if is_gone(&m) => Ok(()),
            other => other,
        }
    }

    fn expand_volume(&self, disk: &Disk, size: u64) -> Result<(), ImageError> {
        self.expand(&volume_id(disk), size)
    }

    fn shrink_volume(&self, disk: &Disk, _: u64, _: Prepare<'_>) -> Result<(), ImageError> {
        Err(ImageError::invalid_disk(format!(
            "disk {} is a hyperstor volume, which can't be made smaller",
            disk.name
        )))
    }

    fn volume_size(&self, disk: &Disk) -> Option<u64> {
        self.volume(&volume_id(disk)).ok().flatten().map(|v| v.size)
    }

    fn stored_bytes(&self, _disk: &Disk) -> Option<u64> {
        // hyperstor doesn't report a volume's allocated bytes yet.
        None
    }

    fn stage(&self, disk: &Disk) -> Result<VolumeBinding, ImageError> {
        self.attach(disk, false)
    }

    fn tool_binding(&self, disk: &Disk) -> Result<VolumeBinding, ImageError> {
        Ok(self.tool_binding_of(&volume_id(disk)))
    }

    fn attach_for_vm(&self, disk: &Disk, preempt: bool) -> Result<VolumeBinding, ImageError> {
        self.attach_starting(disk, preempt)
    }

    fn unstage(&self, disk: &Disk) -> Result<(), ImageError> {
        self.detach(disk)
    }
}

/// What enrolling with a `mgmt` token gave (S20).
pub struct Enrolled {
    pub identity: super::record::HyperstorIdentity,
    pub key: zeroize::Zeroizing<String>,
    /// The map service's addresses.
    pub map: String,
}

fn identity_record(cert: &str, root: &str) -> Result<super::record::HyperstorIdentity, String> {
    let name = hyperstor_pki::identity_in(cert)
        .map(|i| i.uri())
        .ok_or("the certificate names no hyperstor identity")?;
    let not_after = hyperstor_pki::not_after(cert)?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    Ok(super::record::HyperstorIdentity {
        cert: cert.to_string(),
        root: root.to_string(),
        name,
        not_after,
    })
}

/// Enrolls with `token` through the first of `api` that answers: a key made
/// here (it never leaves glidex), the API checked against the root the
/// token names.
pub async fn enroll(api: &[String], token: &str) -> Result<Enrolled, String> {
    let (pin, _) = hyperstor_pki::parse_join_token(token)
        .ok_or("not a hyperstor token (hsj1-…): make one with hsctl token create --role mgmt")?;
    let (key, csr) = hyperstor_pki::new_request()?;
    let tls = std::sync::Arc::new(hyperstor_pki::pinned_client_config(pin)?);
    let mut last = String::from("no hyperstor API address");
    for a in api {
        let Ok(uri) = format!("https://{a}").parse::<http::Uri>() else {
            last = format!("{a}: not host:port");
            continue;
        };
        let config = connectrpc::client::ClientConfig::new(uri).with_default_timeout(API_TIMEOUT);
        let client = hyperstor_api::TokenServiceClient::new(
            connectrpc::client::HttpClient::with_tls(tls.clone()),
            config,
        );
        let r = client
            .join(pb::JoinRequest {
                token: token.trim().to_string(),
                csr: csr.clone(),
                ..Default::default()
            })
            .await;
        match r {
            Ok(r) => {
                let r = r.into_owned();
                return Ok(Enrolled {
                    identity: identity_record(&r.certificate, &r.root)?,
                    key: zeroize::Zeroizing::new(key),
                    map: r.map_addresses,
                });
            }
            Err(e) if e.code == connectrpc::ErrorCode::Unavailable => {
                last = format!("{a}: {}", e.message.unwrap_or_default());
            }
            Err(e) => {
                return Err(format!(
                    "{a}: {}",
                    e.message.unwrap_or_else(|| "refused".into())
                ));
            }
        }
    }
    Err(last)
}

/// The longest `ttl_seconds` hyperstor takes for a token: a week.
pub const HOST_TOKEN_MAX_TTL: u32 = 7 * 24 * 3600;

/// A `host` token for a host that runs VMs (S36), as hyperstor answers it.
/// The token is a secret: shown once, never logged or kept.
pub struct HostToken {
    pub token: zeroize::Zeroizing<String>,
    /// The cluster API address a joining host may use.
    pub api_address: String,
    pub expires_unix: u64,
}

/// Why hyperstor wouldn't make a host token.
#[derive(Debug, PartialEq, Eq)]
pub enum HostTokenError {
    /// It refused: glidex's identity may not (S39), or the name is bad.
    Refused(String),
    /// No API address answered.
    Unavailable(String),
}

/// hyperstor's rule for a host's name (S37): 1–253 bytes of letters,
/// digits, `-`, `.` and `_`, not starting with `-` or `.`.
pub fn check_host_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 253
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{name:?} isn't a host name hyperstor takes: 1-253 of letters, digits, -, . and _, not starting with - or ."
        ))
    }
}

/// What to run on the node with the token in `token_file` (S36).
pub fn host_join_command(api_address: &str, token_file: &str) -> String {
    format!(
        "sudo hyperstor-install install --role vhost --join {api_address} --token-file {token_file} --vhost-user glidex"
    )
}

/// Explains hyperstor's refusal of a host token (S39): a realm-bound
/// identity needs a grant, whose command hyperstor's message names; and
/// the way that needs no glidex.
fn host_token_refusal(message: &str, host: &str) -> String {
    format!(
        "hyperstor refused to make a host token as glidex's identity: {message}. Without glidex: on a map service host, `hsctl token create --role host --name {host}`"
    )
}

/// Asks the cluster for a `host` token named `host`, valid `ttl` seconds,
/// as `id` (S36). Only the leader makes tokens: a member that isn't says
/// so, and the next address is tried (S35 puts the leader's first).
pub async fn create_host_token(
    api: &[String],
    id: &Identity,
    host: &str,
    ttl: u32,
) -> Result<HostToken, HostTokenError> {
    let tls = std::sync::Arc::new(
        hyperstor_pki::client_config(&id.cert, &id.key, &id.root)
            .map_err(HostTokenError::Unavailable)?,
    );
    let mut last = String::from("no hyperstor API address");
    for a in api {
        let Ok(uri) = format!("https://{a}").parse::<http::Uri>() else {
            last = format!("{a}: not host:port");
            continue;
        };
        let client = hyperstor_api::TokenServiceClient::new(
            connectrpc::client::HttpClient::with_tls(tls.clone()),
            connectrpc::client::ClientConfig::new(uri).with_default_timeout(API_TIMEOUT),
        );
        let r = client
            .create_token(pb::CreateTokenRequest {
                role: "host".into(),
                name: host.into(),
                ttl_seconds: ttl,
                ..Default::default()
            })
            .await;
        match r {
            Ok(r) => {
                let r = r.into_owned();
                return Ok(HostToken {
                    expires_unix: r.info.as_option().map_or(0, |i| i.expires_unix),
                    api_address: if r.api_address.is_empty() {
                        a.clone()
                    } else {
                        r.api_address
                    },
                    token: zeroize::Zeroizing::new(r.token),
                });
            }
            // Not the leader, or not answering: the next one.
            Err(e) if e.code == connectrpc::ErrorCode::Unavailable => {
                last = format!("{a}: {}", e.message.unwrap_or_default());
            }
            Err(e) => {
                let m = e.message.unwrap_or_else(|| "refused".into());
                return Err(HostTokenError::Refused(host_token_refusal(&m, host)));
            }
        }
    }
    Err(HostTokenError::Unavailable(last))
}

fn cluster_client(
    a: &str,
    id: &Identity,
) -> Result<hyperstor_api::ClusterServiceClient<connectrpc::client::HttpClient>, String> {
    let tls = std::sync::Arc::new(hyperstor_pki::client_config(&id.cert, &id.key, &id.root)?);
    let uri = format!("https://{a}")
        .parse::<http::Uri>()
        .map_err(|_| format!("{a}: not host:port"))?;
    Ok(hyperstor_api::ClusterServiceClient::new(
        connectrpc::client::HttpClient::with_tls(tls),
        connectrpc::client::ClientConfig::new(uri).with_default_timeout(API_TIMEOUT),
    ))
}

/// Whether `pool` is one of the cluster's data pools, asked as `id`.
pub async fn check_pool(api: &[String], id: &Identity, pool: u32) -> Result<(), String> {
    let mut last = String::from("no hyperstor API address");
    for a in api {
        let r = cluster_client(a, id)?
            .get_status(pb::GetStatusRequest::default())
            .await;
        match r {
            Ok(s) => {
                let s = s.into_owned();
                return if s.pools.iter().any(|p| p.id == pool && p.id != 0) {
                    Ok(())
                } else {
                    Err(format!(
                        "pool {pool} isn't a data pool of the cluster (it has {})",
                        s.pools
                            .iter()
                            .filter(|p| p.id != 0)
                            .map(|p| format!("{} ({})", p.id, p.name))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                };
            }
            Err(e) => last = format!("{a}: {}", e.message.unwrap_or_default()),
        }
    }
    Err(last)
}

/// A hyperstor cluster's addresses as its members list them (S35).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Addresses {
    /// The voters' cluster APIs, the leader's first; empty when no voter
    /// has recorded one (members older than hyperstor's `api_address`).
    pub api: Vec<String>,
    /// The voters' map services, separated by commas, as the join gives
    /// them.
    pub map: String,
}

/// The voters' addresses in `members`; `None` when no voter names a map
/// address. Learners are left out until they vote: they may yet be
/// removed, and a voter answers whatever a learner would.
fn addresses_of(members: &[pb::Member]) -> Option<Addresses> {
    let mut voters: Vec<&pb::Member> = members
        .iter()
        .filter(|m| m.voter && !m.map_address.is_empty())
        .collect();
    if voters.is_empty() {
        return None;
    }
    voters.sort_by_key(|m| (!m.leader, m.id));
    let mut api: Vec<String> = Vec::new();
    for m in &voters {
        if !m.api_address.is_empty() && !api.contains(&m.api_address) {
            api.push(m.api_address.clone());
        }
    }
    let mut map: Vec<&str> = voters.iter().map(|m| m.map_address.as_str()).collect();
    map.sort_unstable();
    map.dedup();
    Some(Addresses {
        api,
        map: map.join(","),
    })
}

fn member_client(
    a: &str,
    tls: &std::sync::Arc<connectrpc::rustls::ClientConfig>,
) -> Result<hyperstor_api::MemberServiceClient<connectrpc::client::HttpClient>, String> {
    let uri = format!("https://{a}")
        .parse::<http::Uri>()
        .map_err(|_| format!("{a}: not host:port"))?;
    Ok(hyperstor_api::MemberServiceClient::new(
        connectrpc::client::HttpClient::with_tls(tls.clone()),
        connectrpc::client::ClientConfig::new(uri).with_default_timeout(API_TIMEOUT),
    ))
}

/// The cluster's addresses now, from the member list of the first of `api`
/// that answers as `id` (its root pinned by the TLS). Blocks.
pub fn addresses(api: &[String], id: &Identity) -> Result<Addresses, String> {
    let tls = std::sync::Arc::new(hyperstor_pki::client_config(&id.cert, &id.key, &id.root)?);
    block_on(async {
        let mut last = String::from("no hyperstor API address");
        for a in api {
            let r = match member_client(a, &tls) {
                Ok(c) => c.list_members(pb::ListMembersRequest::default()).await,
                Err(e) => {
                    last = e;
                    continue;
                }
            };
            match r {
                Ok(r) => {
                    return addresses_of(&r.into_owned().members)
                        .ok_or_else(|| format!("{a}: the member list names no voter"));
                }
                Err(e) => last = format!("{a}: {}", e.message.unwrap_or_default()),
            }
        }
        Err(last)
    })
}

/// Checks addresses an operator gives for the cluster API (S35): every one
/// answers, under the cluster's pinned root, as the cluster `id` names;
/// then the map service's addresses, from the member list.
pub async fn check_addresses(api: &[String], id: &Identity) -> Result<Addresses, String> {
    if api.is_empty() {
        return Err("give the cluster API's addresses (host:port)".into());
    }
    let cluster = hyperstor_pki::identity_in(&id.cert)
        .map(|i| i.cluster)
        .ok_or("the certificate names no hyperstor identity")?;
    let tls = std::sync::Arc::new(hyperstor_pki::client_config(&id.cert, &id.key, &id.root)?);
    let mut found = None;
    for a in api {
        let status = cluster_client(a, id)?
            .get_status(pb::GetStatusRequest::default())
            .await
            .map_err(|e| format!("{a}: {}", e.message.unwrap_or_default()))?
            .into_owned();
        if status.cluster_id != cluster {
            return Err(format!(
                "{a} is hyperstor cluster {}, not this datastore's {cluster}",
                status.cluster_id
            ));
        }
        if found.is_none() {
            let members = member_client(a, &tls)?
                .list_members(pb::ListMembersRequest::default())
                .await
                .map_err(|e| format!("{a}: {}", e.message.unwrap_or_default()))?
                .into_owned()
                .members;
            found = Some(
                addresses_of(&members)
                    .ok_or_else(|| format!("{a}: the member list names no voter"))?,
            );
        }
    }
    found.ok_or_else(|| "no hyperstor API address".into())
}

/// A renewed certificate for `id`, with a new key (S20); `None` when it
/// isn't due yet (a third of its life left).
pub fn renew(api: &[String], id: &Identity) -> Result<Option<Enrolled>, String> {
    if !hyperstor_pki::due_for_renewal(&id.cert, 30) {
        return Ok(None);
    }
    let (key, csr) = hyperstor_pki::new_request()?;
    let tls = std::sync::Arc::new(hyperstor_pki::client_config(&id.cert, &id.key, &id.root)?);
    block_on(async {
        let mut last = String::from("no hyperstor API address");
        for a in api {
            let Ok(uri) = format!("https://{a}").parse::<http::Uri>() else {
                continue;
            };
            let client = hyperstor_api::CaServiceClient::new(
                connectrpc::client::HttpClient::with_tls(tls.clone()),
                connectrpc::client::ClientConfig::new(uri).with_default_timeout(API_TIMEOUT),
            );
            match client
                .renew_certificate(pb::RenewCertificateRequest {
                    csr: csr.clone(),
                    ..Default::default()
                })
                .await
            {
                Ok(r) => {
                    let r = r.into_owned();
                    return Ok(Some(Enrolled {
                        identity: identity_record(&r.certificate, &r.root)?,
                        key: zeroize::Zeroizing::new(key.clone()),
                        map: String::new(),
                    }));
                }
                Err(e) => last = format!("{a}: {}", e.message.unwrap_or_default()),
            }
        }
        Err(last)
    })
}

/// `pool`'s usable total and free bytes in a status answer, when the member
/// that gave it knows them (hyperstor D156).
/// A hyperstor pool's space as its map service reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSpace {
    pub total: u64,
    pub free: u64,
    /// `ok`, `nearfull` or `full` (hyperstor D27); empty from a hyperstor
    /// before it, or until every device has reported.
    pub fullness: String,
}

fn pool_space(pools: &[pb::Pool], pool: u32) -> Option<PoolSpace> {
    let p = pools.iter().find(|p| p.id == pool)?;
    Some(PoolSpace {
        total: p.total_bytes?,
        free: p.free_bytes?,
        fullness: p.fullness.clone(),
    })
}

/// What this node finds of a hyperstor datastore (§4.1): its
/// `hyperstor-vhost` answers (`VhostUnavailable` if not), and, on a server,
/// the cluster API answers to glidex's identity (`ApiUnavailable`) and
/// gives the pool's space (S27). Other nodes, and a cluster that doesn't
/// report it, show 0.
/// What `hyperstor-vhost` presents on hyperstor's data path, as its `hello`
/// says (spec/24-storage.md S40).
#[derive(Debug, PartialEq, Eq)]
pub enum VhostIdentity {
    /// An older `hyperstor-vhost`, which doesn't say.
    Unknown,
    /// It runs without `--identity`.
    Missing,
    /// `hyperstor://<cluster>/<role>/<id>`: a host, node or map service
    /// member's certificate; any of them will do.
    Present(String),
}

pub fn vhost_identity(hello: &serde_json::Value) -> VhostIdentity {
    match hello.get("identity") {
        None => VhostIdentity::Unknown,
        Some(serde_json::Value::String(s)) if !s.is_empty() => VhostIdentity::Present(s.clone()),
        Some(_) => VhostIdentity::Missing,
    }
}

/// The warning for a node whose `hyperstor-vhost` presents no identity (S40).
pub fn no_identity_warning(datastore: &str) -> String {
    format!(
        "hyperstor-vhost here runs without a hyperstor certificate: this node loses {datastore}'s disks once the cluster's data-path TLS mode is `require`. Give it one: `gxctl datastore host-token {datastore} --node <this node>`, then hyperstor-install's `--join` on the node"
    )
}

pub fn probe(
    driver: &HyperstorDriver,
    datastore: &str,
    map: &str,
    now: u64,
) -> super::record::NodeRow {
    let mut row = super::record::NodeRow {
        reachable: true,
        path: map.to_string(),
        checked_at: now,
        ..Default::default()
    };
    match driver.hello() {
        Ok(hello) => {
            row.live_migration = has_live_migration(&hello);
            row.standby_hold = has_standby_hold(&hello);
            if vhost_identity(&hello) == VhostIdentity::Missing {
                row.warnings.push(no_identity_warning(datastore));
            }
        }
        Err(e) => {
            row.reachable = false;
            row.reason = "VhostUnavailable".into();
            row.message = e.to_string();
            return row;
        }
    }
    if driver.has_identity()
        && let Err(e) = driver.api_answers()
    {
        row.reachable = false;
        row.reason = "ApiUnavailable".into();
        row.message = e.to_string();
        return row;
    }
    if driver.has_identity() {
        match driver.space() {
            Ok(Some(space)) => {
                (row.total_bytes, row.free_bytes) = (space.total, space.free);
                // Hyperstor refuses new volumes in a full pool (its D182),
                // so the datastore refuses new disks (S30).
                row.full = space.fullness == "full";
                match space.fullness.as_str() {
                    "full" => row.warnings.push(format!(
                        "hyperstor pool {} is full: new disks are refused until space is freed",
                        driver.pool
                    )),
                    "nearfull" => row
                        .warnings
                        .push(format!("hyperstor pool {} is nearly full", driver.pool)),
                    _ => {}
                }
            }
            Ok(None) => {}
            Err(e) => tracing::debug!("hyperstor pool space: {e}"),
        }
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    /// S40, hyperstor#440: `hello`'s `identity` is a URI, null without
    /// `--identity`, or absent from an older `hyperstor-vhost`; only null
    /// warns, and any role's certificate will do.
    /// Hyperstor's `hsctl`, or `hyperstorctl` where only a release from
    /// before v0.0.9 is installed; a name given wins.
    #[test]
    fn hsctl_is_run_and_hyperstorctl_where_only_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("hyperstorctl"), "").unwrap();
        std::fs::write(new.join("hsctl"), "").unwrap();
        std::fs::write(new.join("hyperstorctl"), "").unwrap();
        let path = |d: &std::path::Path| Some(d.as_os_str().to_owned());
        assert_eq!(ctl_from(None, path(&old)), PathBuf::from("hyperstorctl"));
        assert_eq!(ctl_from(None, path(&new)), PathBuf::from("hsctl"));
        assert_eq!(ctl_from(None, None), PathBuf::from("hsctl"));
        assert_eq!(
            ctl_from(Some("/opt/hsctl".into()), path(&old)),
            PathBuf::from("/opt/hsctl")
        );
    }

    #[test]
    fn only_a_vhost_that_says_it_has_no_identity_is_warned_about() {
        use serde_json::json;
        let h = |v: serde_json::Value| vhost_identity(&v);
        assert_eq!(
            h(json!({"protocol": 4, "features": []})),
            VhostIdentity::Unknown
        );
        assert_eq!(
            h(json!({"protocol": 4, "identity": null})),
            VhostIdentity::Missing
        );
        for uri in [
            "hyperstor://7311402/host/node-a",
            "hyperstor://7311402/node/3",
            "hyperstor://7311402/meta/1",
        ] {
            assert_eq!(
                h(json!({"protocol": 4, "identity": uri})),
                VhostIdentity::Present(uri.into())
            );
        }
        let w = no_identity_warning("hs1");
        assert!(w.contains("gxctl datastore host-token hs1 --node"), "{w}");
        assert!(w.contains("`require`"), "{w}");
    }

    /// S37: hyperstor's rule for a host's name, checked before asking.
    #[test]
    fn host_names_follow_hyperstors_rule() {
        for ok in [
            "node-a",
            "hv_1",
            "a",
            "node-a.example.com",
            &"a".repeat(253),
        ] {
            assert!(check_host_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-node",
            ".node",
            "node a",
            "node/a",
            "nöde",
            &"a".repeat(254),
        ] {
            assert!(check_host_name(bad).is_err(), "{bad:?}");
        }
    }

    /// S36, S39: what the operator is told to run, and a refusal that keeps
    /// hyperstor's message (which names the grant) and the way without glidex.
    #[test]
    fn the_join_command_and_a_refusal_say_what_to_do() {
        assert_eq!(
            host_join_command("192.0.2.10:8850", "host.token"),
            "sudo hyperstor-install install --role vhost --join 192.0.2.10:8850 --token-file host.token --vhost-user glidex"
        );
        let m = host_token_refusal(
            "outside_realm: grant it with hsctl realm client-tokens --client glidex --role host",
            "node-a",
        );
        assert!(
            m.contains("realm client-tokens --client glidex --role host"),
            "{m}"
        );
        assert!(
            m.contains("hsctl token create --role host --name node-a"),
            "{m}"
        );
    }
    use crate::images::{DiskOrigin, DiskPhase};
    use std::os::unix::net::UnixListener;

    fn disk(id: &str) -> Disk {
        let mut d = Disk::new(
            id.into(),
            "data".into(),
            String::new(),
            DiskFormat::Raw,
            1 << 30,
            DiskOrigin::Blank,
        );
        d.phase = DiskPhase::Pending;
        d
    }

    /// A fork's disk is stored with its checkpoint, origin disk, volume and
    /// epoch, and cloned from that volume's snapshot into the fork's own
    /// project (spec/33-agent-sandboxes.md §6).
    #[test]
    fn a_fork_disk_is_a_clone_of_its_origins_snapshot() {
        let origin = DiskOrigin::Fork {
            checkpoint: "c1".into(),
            disk: "d-parent".into(),
            volume: "vol-parent".into(),
            epoch: 4,
        };
        let v = serde_json::to_value(&origin).unwrap();
        assert_eq!(
            v,
            serde_json::json!({ "kind": "fork", "checkpoint": "c1", "disk": "d-parent", "volume": "vol-parent", "epoch": 4 })
        );
        assert_eq!(serde_json::from_value::<DiskOrigin>(v).unwrap(), origin);
        let mut fork = disk("d-fork");
        fork.project = "p-sandbox".into();
        let req = clone_request(
            "vol-parent",
            4,
            &fork.name,
            &volume_id(&fork),
            project_of(&fork),
        );
        assert_eq!((req.id.as_str(), req.epoch), ("vol-parent", 4));
        assert_eq!(req.new_id, volume_id(&fork));
        assert_eq!(req.directory_project, "p-sandbox");
    }

    /// A fork's deleted disk is purged as the volume it was cloned as,
    /// whole: its snapshots go with it (D24).
    #[test]
    fn a_forks_trashed_clone_is_purged_whole() {
        let fork = disk("d-fork");
        let req = purge_request(&fork.id);
        assert_eq!(req.id, volume_id(&fork));
        assert_eq!(req.epoch, None);
    }

    /// A checkpoint's group names each disk's volume; hyperstor's answer
    /// gives each one's epoch, and one it left out is an error, not a fork
    /// restored onto a disk that wasn't snapshotted (spec/33 D2, D18).
    #[test]
    fn a_snapshot_group_covers_every_disk() {
        let (a, b) = (disk("d1"), disk("d2"));
        let req = group_request(&[&a, &b], "ckpt-1");
        assert_eq!(req.ids, vec![volume_id(&a), volume_id(&b)]);
        assert_eq!(req.name, "ckpt-1");
        let g = group_of(
            &[&a, &b],
            "g1".into(),
            vec![(volume_id(&a), Some(3)), (volume_id(&b), Some(5))],
        )
        .unwrap();
        assert_eq!(g.group, "g1");
        assert_eq!(g.epochs[&volume_id(&a)], 3);
        assert_eq!(g.epochs[&volume_id(&b)], 5);
        let e = group_of(
            &[&a, &b],
            "g2".into(),
            vec![(volume_id(&a), Some(3)), (volume_id(&b), None)],
        )
        .unwrap_err();
        assert!(e.to_string().contains("no snapshot of disk"), "{e}");
    }

    /// Only hyperstor can snapshot groups and clone: another datastore's
    /// disk is refused, naming it (spec/33 D1).
    #[test]
    fn other_datastores_cant_checkpoint() {
        let d = disk("d1");
        let local = super::super::file::FileDriver::new(std::path::PathBuf::from("/nonexistent"));
        let e = local.snapshot_group(&[&d], "c").unwrap_err();
        assert!(
            e.to_string().contains("isn't on a hyperstor datastore"),
            "{e}"
        );
        assert!(local.clone_volume_at(&d, 1, &d).is_err());
        assert!(local.delete_snapshot_group("g").is_err());
    }

    /// A disk's volume names its glidex project to hyperstor, made or
    /// cloned (S33); an image's shared volume, and a disk an old record
    /// left without a project, name none.
    #[test]
    fn disks_name_their_project_and_image_volumes_none() {
        let mut d = disk("d1");
        d.project = "p-web".into();
        let made = create_request(4, &volume_id(&d), &d.name, 1 << 30, project_of(&d));
        assert_eq!(made.directory_project, "p-web");
        assert_eq!((made.pool, made.project, made.tenant), (4, 0, 0));
        let cloned = clone_request("img-vol", 7, &d.name, &volume_id(&d), project_of(&d));
        assert_eq!(cloned.directory_project, "p-web");
        assert_eq!(
            (cloned.id.as_str(), cloned.epoch, cloned.project),
            ("img-vol", 7, 0)
        );
        let image = create_request(4, "img-vol", "image", 1 << 30, None);
        assert!(image.directory_project.is_empty());
        let old = disk("d2");
        assert_eq!(project_of(&old), None);
        assert!(
            create_request(4, "v", "old", 1, project_of(&old))
                .directory_project
                .is_empty()
        );
    }

    /// Two datastores on one hyperstor cluster each have their own image
    /// volume; one made before ids were per datastore stays its maker's.
    #[test]
    fn image_volumes_are_per_datastore_and_old_ones_stay() {
        let (a, b) = ("ds-a", "ds-b");
        assert_ne!(image_volume_id("img", a), image_volume_id("img", b));
        assert_ne!(image_volume_id("img", a), legacy_image_volume_id("img"));
        // None yet: each datastore's own.
        assert_eq!(
            pick_image_volume_id("img", a, []),
            image_volume_id("img", a)
        );
        // ds-a made one under the old id: ds-a keeps it, ds-b makes its own.
        let old = legacy_image_volume_id("img");
        let name = image_volume_name("img", a);
        let listed = [(old.as_str(), name.as_str())];
        assert_eq!(pick_image_volume_id("img", a, listed), old);
        assert_eq!(
            pick_image_volume_id("img", b, listed),
            image_volume_id("img", b)
        );
    }

    #[test]
    fn volumes_are_named_from_disks_and_images() {
        let d = disk("6f1c0d2e-9a4b-4c1d-8e2f-0123456789ab");
        assert_eq!(volume_id(&d), "6f1c0d2e9a4b4c1d8e2f0123456789ab");
        assert_eq!(serial(&d), "6f1c0d2e9a4b4c1d8e2f");
        // Not a UUID: a hash, still 32 hex digits, still the same each time.
        let odd = volume_id(&disk("legacy-disk"));
        assert_eq!(odd.len(), 32);
        assert_eq!(odd, volume_id(&disk("legacy-disk")));
        assert_ne!(
            image_volume_id("img-1", "ds"),
            image_volume_id("img-2", "ds")
        );
        assert_eq!(image_volume_id("img-1", "ds").len(), 32);
        let p = tool_path("10.0.0.5:8849,10.0.0.6:8849", &odd);
        assert_eq!(
            parse_tool_path(Path::new(&p)),
            Some(("10.0.0.5:8849,10.0.0.6:8849".into(), odd.clone()))
        );
        assert_eq!(parse_tool_path(Path::new("/disks/root.qcow2")), None);
        assert_eq!(parse_tool_path(Path::new("hyperstor://map/short")), None);
        let b = VolumeBinding::VhostUserBlk {
            socket: String::new(),
            volume: odd.clone(),
            map: "m:1".into(),
        };
        assert_eq!(b.path().to_str().unwrap(), format!("hyperstor://m:1/{odd}"));
        assert_eq!(b.vhost_socket(), None, "not staged");
    }

    fn member(id: u64, map: &str, api: &str, voter: bool, leader: bool) -> pb::Member {
        pb::Member {
            id,
            map_address: map.into(),
            api_address: api.into(),
            voter,
            leader,
            ..Default::default()
        }
    }

    /// #582: member 3 removed, member 4 added on another host.
    #[test]
    fn addresses_are_the_voters_with_the_leaders_api_first() {
        let a = addresses_of(&[
            member(1, "192.0.2.11:8849", "192.0.2.11:8850", true, false),
            member(2, "192.0.2.12:8849", "192.0.2.12:8850", true, true),
            member(4, "198.51.100.14:8849", "198.51.100.14:8850", true, false),
            member(5, "198.51.100.15:8849", "198.51.100.15:8850", false, false),
        ])
        .unwrap();
        assert_eq!(
            a.api,
            ["192.0.2.12:8850", "192.0.2.11:8850", "198.51.100.14:8850"]
        );
        assert_eq!(a.map, "192.0.2.11:8849,192.0.2.12:8849,198.51.100.14:8849");
        // Members that never led have recorded no API: the map only.
        let a = addresses_of(&[member(1, "192.0.2.11:8849", "", true, true)]).unwrap();
        assert!(a.api.is_empty());
        assert_eq!(a.map, "192.0.2.11:8849");
        // No voter: nothing to go by.
        assert_eq!(addresses_of(&[member(5, "x:1", "x:2", false, false)]), None);
        assert_eq!(addresses_of(&[]), None);
    }

    #[test]
    fn pool_space_is_the_pools_when_the_member_knows_it() {
        let pool = |id, space: Option<(u64, u64)>| pb::Pool {
            id,
            total_bytes: space.map(|s| s.0),
            free_bytes: space.map(|s| s.1),
            ..Default::default()
        };
        let pools = [
            pool(0, Some((9, 9))),
            pool(1, Some((100, 40))),
            pool(2, None),
        ];
        assert_eq!(
            pool_space(&pools, 1),
            Some(PoolSpace {
                total: 100,
                free: 40,
                fullness: String::new()
            })
        );
        // Not the leader, or a device yet to report.
        assert_eq!(pool_space(&pools, 2), None);
        assert_eq!(pool_space(&pools, 3), None, "no such pool");
    }

    #[test]
    fn a_full_pool_is_insufficient_storage() {
        use connectrpc::{ConnectError, ErrorCode};
        // hyperstor D182: `pool_full` comes as resource exhausted.
        let e = api_err(ConnectError::new(
            ErrorCode::ResourceExhausted,
            "pool 3 is full (device 2 at 96 %)",
        ));
        assert!(
            matches!(&e, ImageError::InsufficientStorage { message, .. } if message.contains("pool 3 is full")),
            "{e:?}"
        );
        assert!(matches!(
            api_err(ConnectError::new(ErrorCode::Unavailable, "no leader")),
            ImageError::NotReady(_)
        ));
    }

    /// A stand-in hyperstor-vhost: answers each request line with what
    /// `answer` makes of it, and records the requests.
    fn fake_vhost(
        dir: &Path,
        answer: impl Fn(&serde_json::Value) -> serde_json::Value + Send + 'static,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> {
        let l = UnixListener::bind(dir.join("control.sock")).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = seen.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { return };
                let mut line = String::new();
                BufReader::new(c.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let reply = answer(&req);
                s2.lock().unwrap().push(req);
                writeln!(c, "{reply}").unwrap();
            }
        });
        seen
    }

    #[test]
    fn staging_attaches_through_hyperstor_vhost_and_preempts_only_when_told() {
        let tmp = tempfile::tempdir().unwrap();
        let seen = fake_vhost(tmp.path(), |r| match r["op"].as_str().unwrap() {
            "hello" => serde_json::json!({"id": 1, "ok": {"protocol": 1}}),
            // Held by a tool: always.
            "attach" if r["args"]["volume"] == "00000000000000000000000000000bad" => {
                serde_json::json!({"id": 1, "error": {
                    "code": "held", "message": "attached by 1", "holder": "hsctl"}})
            }
            // Held by another node's hyperstor-vhost, until preempted.
            "attach"
                if r["args"]["volume"] == "000000000000000000000000000000b0"
                    && r["args"]["take"] == "attach" =>
            {
                serde_json::json!({"id": 1, "error": {
                    "code": "held", "message": "attached by 2", "holder": "vhost:node-b"}})
            }
            // Held by this node's own hyperstor-vhost, until preempted: b1
            // from before it restarted, b2 still attached to it.
            "attach"
                if (r["args"]["volume"] == "000000000000000000000000000000b1"
                    || r["args"]["volume"] == "000000000000000000000000000000b2")
                    && r["args"]["take"] == "attach" =>
            {
                serde_json::json!({"id": 1, "error": {
                    "code": "held", "message": "attached by 3", "holder": "vhost:node-a"}})
            }
            "list" => serde_json::json!({"id": 1, "ok": {"disks": [
                {"volume": "000000000000000000000000000000b0"},
                {"volume": "000000000000000000000000000000b2"},
                {"volume": "ffff"},
            ]}}),
            "attach" => serde_json::json!({"id": 1, "ok": {
                "socket": format!("/run/hyperstor/vhost/{}.sock", r["args"]["volume"].as_str().unwrap()),
                "size": 1}}),
            "detach" => {
                serde_json::json!({"id": 1, "error": {"code": "not_attached", "message": "volume x isn't attached here"}})
            }
            _ => serde_json::json!({"id": 1, "error": {"code": "invalid", "message": "?"}}),
        });
        let drv = HyperstorDriver::new(
            vec!["127.0.0.1:1".into()],
            "m:1".into(),
            1,
            "ds".into(),
            None,
        )
        .with_paths(tmp.path().to_path_buf(), PathBuf::from("/nonexistent"))
        .on_node("node-a");
        drv.vhost_answers().unwrap();
        let d = disk("6f1c0d2e-9a4b-4c1d-8e2f-0123456789ab");
        let b = drv.stage(&d).unwrap();
        assert_eq!(
            b.vhost_socket(),
            Some("/run/hyperstor/vhost/6f1c0d2e9a4b4c1d8e2f0123456789ab.sock")
        );
        drv.attach_for_vm(&d, true).unwrap();
        // Held by a tool: busy, not a failure of the disk, even for a VM
        // starting.
        let held = disk("00000000-0000-0000-0000-000000000bad");
        assert!(matches!(drv.stage(&held), Err(ImageError::Busy(_))));
        assert!(matches!(
            drv.attach_for_vm(&held, false),
            Err(ImageError::Busy(_))
        ));
        // Held by another node's hyperstor-vhost: busy to stage, but a VM
        // starting here preempts the stale hold (S26).
        let stale = disk("00000000-0000-0000-0000-0000000000b0");
        assert!(matches!(drv.stage(&stale), Err(ImageError::Busy(_))));
        drv.attach_for_vm(&stale, false).unwrap();
        // Held by this node's own hyperstor-vhost, which no longer has it
        // (a reboot): stale too (S31). One it still has is a VM's here.
        let rebooted = disk("00000000-0000-0000-0000-0000000000b1");
        drv.attach_for_vm(&rebooted, false).unwrap();
        let running = disk("00000000-0000-0000-0000-0000000000b2");
        assert!(matches!(
            drv.attach_for_vm(&running, false),
            Err(ImageError::Busy(_))
        ));
        // Detaching one not attached here is fine.
        drv.unstage(&d).unwrap();
        assert_eq!(
            drv.attached_volumes().unwrap(),
            [
                "000000000000000000000000000000b0",
                "000000000000000000000000000000b2",
                "ffff"
            ]
        );
        let reqs = seen.lock().unwrap();
        let takes: Vec<&str> = reqs
            .iter()
            .filter(|r| r["op"] == "attach")
            .map(|r| r["args"]["take"].as_str().unwrap())
            .collect();
        assert_eq!(
            takes,
            [
                "attach", "preempt", "attach", "attach", "attach", "attach", "preempt", "attach",
                "preempt", "attach"
            ]
        );
        assert_eq!(reqs[1]["args"]["serial"], "6f1c0d2e9a4b4c1d8e2f");
        // Every attach names this node, for whoever finds the volume held.
        assert!(
            reqs.iter()
                .filter(|r| r["op"] == "attach")
                .all(|r| r["args"]["holder"] == "node-a")
        );
        // Without hyperstor-vhost: not ready (the node can't run it now).
        let none = HyperstorDriver::new(vec![], "m:1".into(), 1, "ds".into(), None)
            .with_paths(tmp.path().join("absent"), PathBuf::from("/nonexistent"));
        assert!(matches!(none.stage(&d), Err(ImageError::NotReady(_))));
        // Without the identity (an agent, or a server before it has its
        // key): API calls aren't made, and whether a volume exists can't
        // be told, which isn't "missing" (S32).
        assert!(matches!(none.api_answers(), Err(ImageError::NotReady(_))));
        assert!(none.exists(&d).is_err());
    }

    /// S40 through the probe: a node whose hyperstor-vhost runs without an
    /// identity gets the warning on its row; one with any identity, or an
    /// older service that doesn't say, gets none.
    #[test]
    fn the_probe_warns_about_a_vhost_without_an_identity() {
        let row_for = |hello: serde_json::Value| {
            let tmp = tempfile::tempdir().unwrap();
            let _seen = fake_vhost(tmp.path(), move |r| match r["op"].as_str().unwrap() {
                "hello" => serde_json::json!({"id": 1, "ok": hello.clone()}),
                _ => serde_json::json!({"id": 1, "error": {"code": "invalid", "message": "?"}}),
            });
            let drv = HyperstorDriver::new(vec![], "m:1".into(), 1, "ds".into(), None)
                .with_paths(tmp.path().to_path_buf(), PathBuf::from("/nonexistent"));
            probe(&drv, "hs1", "m:1", 7)
        };
        let none = row_for(serde_json::json!({"protocol": 4, "features": [], "identity": null}));
        assert!(none.reachable, "{none:?}");
        assert_eq!(none.warnings, [no_identity_warning("hs1")]);
        let host = row_for(
            serde_json::json!({"protocol": 4, "features": [], "identity": "hyperstor://7311402/host/node-a"}),
        );
        assert!(host.warnings.is_empty(), "{host:?}");
        let older = row_for(serde_json::json!({"protocol": 3, "features": []}));
        assert!(older.warnings.is_empty(), "{older:?}");
    }

    /// A live migration's disk handover through hyperstor-vhost's control
    /// socket (spec/32-live-migration.md §7): the source's delegate, the
    /// target's standby attach, the promotion and a cancel; the target's
    /// standby isn't a hold, and `hello` says whether it can take part.
    #[test]
    fn a_migrations_disk_is_handed_over_through_hyperstor_vhost() {
        let tmp = tempfile::tempdir().unwrap();
        let vol = "6f1c0d2e9a4b4c1d8e2f0123456789ab";
        let seen = fake_vhost(tmp.path(), move |r| match r["op"].as_str().unwrap() {
            "hello" => {
                serde_json::json!({"id": 1, "ok": {"protocol": 4, "features": ["live_migration", "standby_hold"]}})
            }
            "delegate" => serde_json::json!({"id": 1, "ok": {"delegate": "00000000000000a1"}}),
            "attach" => serde_json::json!({"id": 1, "ok": {
                "socket": format!("/run/hyperstor/vhost/{vol}.sock"), "size": 1}}),
            "promote" => serde_json::json!({"id": 1, "ok": {"fencing": ["vhost:node-a"]}}),
            "undelegate" | "detach" => serde_json::json!({"id": 1, "ok": {}}),
            "list" => serde_json::json!({"id": 1, "ok": {"disks": [
                {"volume": "v1", "role": "holder"},
                {"volume": "v2", "role": "delegate"},
                {"volume": "v3"},
            ]}}),
            _ => serde_json::json!({"id": 1, "error": {"code": "invalid", "message": "?"}}),
        });
        let drv = HyperstorDriver::new(
            vec!["127.0.0.1:1".into()],
            "m:1".into(),
            1,
            "ds".into(),
            None,
        )
        .with_paths(tmp.path().to_path_buf(), PathBuf::from("/nonexistent"))
        .on_node("node-b");
        let d = disk("6f1c0d2e-9a4b-4c1d-8e2f-0123456789ab");
        assert!(drv.live_migration().unwrap());
        let row = probe(&drv, "hs", "m:1", 7);
        assert!(
            row.reachable && row.live_migration && row.standby_hold,
            "{row:?}"
        );

        let delegate = drv.delegate(&d).unwrap();
        assert_eq!(delegate, "00000000000000a1");
        let b = drv.attach_delegate(&d, &delegate).unwrap();
        assert_eq!(
            b.vhost_socket(),
            Some("/run/hyperstor/vhost/6f1c0d2e9a4b4c1d8e2f0123456789ab.sock")
        );
        assert_eq!(drv.promote(&d).unwrap(), ["vhost:node-a"]);
        drv.detach_forced(&d).unwrap();
        drv.release_delegate(&d, &delegate).unwrap();
        // The target standing by is attached, but not a hold (S26).
        assert_eq!(drv.attached_volumes().unwrap(), ["v1", "v2", "v3"]);
        assert_eq!(drv.held_volumes().unwrap(), ["v1", "v3"]);

        let reqs = seen.lock().unwrap();
        let by = |op: &str| reqs.iter().find(|r| r["op"] == op).unwrap().clone();
        assert_eq!(by("delegate")["args"], serde_json::json!({"volume": vol}));
        assert_eq!(
            by("attach")["args"],
            serde_json::json!({"volume": vol, "serial": "6f1c0d2e9a4b4c1d8e2f",
                               "delegate": "00000000000000a1", "holder": "node-b"})
        );
        assert_eq!(by("promote")["args"], serde_json::json!({"volume": vol}));
        assert_eq!(
            by("detach")["args"],
            serde_json::json!({"volume": vol, "force": true})
        );
        assert_eq!(
            by("undelegate")["args"],
            serde_json::json!({"volume": vol, "delegate": "00000000000000a1"})
        );
    }

    /// An older hyperstor-vhost (protocol 1 or 2) offers no live migration.
    #[test]
    fn only_a_hello_with_the_feature_offers_live_migration() {
        use serde_json::json;
        assert!(has_live_migration(
            &json!({"protocol": 3, "features": ["live_migration"]})
        ));
        assert!(!has_live_migration(&json!({"protocol": 3, "features": []})));
        assert!(!has_live_migration(&json!({"protocol": 2})));
    }

    /// Only a hyperstor-vhost that says so holds a standby volume's
    /// requests: protocol 4 with `live_migration` alone may fail them.
    #[test]
    fn only_a_hello_with_standby_hold_holds_a_standby_volumes_requests() {
        use serde_json::json;
        assert!(has_standby_hold(
            &json!({"protocol": 4, "features": ["live_migration", "standby_hold"]})
        ));
        assert!(!has_standby_hold(
            &json!({"protocol": 4, "features": ["live_migration"]})
        ));
        assert!(!has_standby_hold(&json!({"protocol": 2})));
    }

    /// Which holds are stale (S26, S31): another node's hyperstor-vhost's
    /// for a VM starting here, or this node's own that it no longer has;
    /// and, on the node holding them, those of disks
    /// whose VM is placed on another node. A VM placed nowhere or unknown
    /// keeps its disks' holds (#322).
    #[test]
    fn stale_holds_are_another_nodes_vhost_and_disks_placed_elsewhere() {
        let here = || true;
        assert!(stale_hold("vhost:node-b", "node-a", here));
        assert!(
            !stale_hold("vhost:node-a", "node-a", here),
            "this node's own, attached here"
        );
        assert!(
            stale_hold("vhost:node-a", "node-a", || false),
            "this node's own, from before its hyperstor-vhost restarted"
        );
        assert!(!stale_hold("vhost", "node-a", || false), "unnamed");
        assert!(!stale_hold("vhost:", "node-a", || false));
        assert!(!stale_hold("hsctl", "node-a", || false), "a tool's");
        assert!(!stale_hold("", "node-a", || false));
        let attached: Vec<String> = ["v1", "v2", "v3", "v4"].map(String::from).to_vec();
        let disks = vec![
            ("v1".to_string(), Some("node-a".to_string())),
            ("v2".to_string(), Some("node-b".to_string())),
            ("v3".to_string(), None),
        ];
        assert_eq!(stale_here(&attached, &disks, "node-a"), ["v2"]);
    }

    /// The partition code's reads and writes of a volume go to hsctl
    /// with the volume, the range and the map service; a held volume is
    /// busy.
    #[test]
    fn regions_go_through_hsctl() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("args");
        let ctl = tmp.path().join("hsctl");
        crate::test_script::write_script(
            &ctl,
            &format!(
                "#!/bin/sh\necho \"$@\" >> {log}\ncase \"$*\" in *read-volume*) shift 11; head -c 8 /dev/zero > \"$1\";; esac\ncase \"$*\" in *busy*) echo 'the volume is attached by client instance 1' >&2; exit 1;; esac\n",
                log = log.display()
            ),
        );
        let vol = "0123456789abcdef0123456789abcdef";
        let p = PathBuf::from(tool_path("m:1", vol));
        let out = tmp.path().join("out");
        read_region_with(&ctl, &p, 4096, 8192, &out).unwrap();
        write_region_with(&ctl, &p, &out, 512, false).unwrap();
        let busy = PathBuf::from(tool_path("busy", vol));
        assert!(matches!(
            write_region_with(&ctl, &busy, &out, 0, true),
            Err(ImageError::Busy(_))
        ));
        let args = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = args.lines().collect();
        assert_eq!(
            lines[0],
            format!(
                "--map m:1 read-volume --id {vol} --offset 4096 --size 8192 --out {}",
                out.display()
            )
        );
        assert_eq!(
            lines[1],
            format!(
                "--map m:1 write-volume --id {vol} --offset 512 --file {}",
                out.display()
            )
        );
        assert!(lines[2].ends_with("--sparse"), "{}", lines[2]);
    }

    /// S34: a disk of a project hyperstor hasn't linked waits (`NotReady`,
    /// so its controller retries), never lands in hyperstor's `default`;
    /// other refusals stand.
    #[test]
    fn a_disk_of_an_unlinked_project_waits_for_it_to_be_linked() {
        let unlinked = ImageError::Io(
            "hyperstor: no project linked to directory project \"p-web\" that this call reaches"
                .into(),
        );
        match unlinked_waits(unlinked) {
            ImageError::NotReady(m) => {
                assert!(
                    m.contains("no project linked") && m.contains("waiting"),
                    "{m}"
                )
            }
            e => panic!("not waiting: {e:?}"),
        }
        assert!(matches!(
            unlinked_waits(ImageError::Io("hyperstor: outside_realm".into())),
            ImageError::Io(_)
        ));
        assert!(matches!(
            unlinked_waits(ImageError::NotFound("v".into())),
            ImageError::NotFound(_)
        ));
    }
}
