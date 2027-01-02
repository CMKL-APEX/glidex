//! `VmManager`: admission over the store (spec/12-reconciliation.md D5).
//!
//! The API writes desired state here: validation, authorization-adjacent
//! checks, quotas and exclusivity claims happen synchronously and still
//! fail the request; a write that passes changes `spec`, bumps the VM's
//! `generation` and queues it for the VM controller (`controller::vm`),
//! which does everything that touches the host. Nothing here holds a
//! hypervisor handle or talks to a hypervisor.
//!
//! The in-memory map is a cache of the `vms` table: every write goes
//! through it under its lock and is persisted before the cache changes.

use crate::controller::Settings;
use crate::controller::queue::{Key, WorkQueue};
use crate::credentials::{
    CreateCredentialRequest, Credential, CredentialError, CredentialStore, UpdateCredentialRequest,
};
use crate::hypervisor::{
    HypervisorError, HypervisorType, check_command_line_path, check_kernel_args,
};
use crate::images::{
    self, CatalogItem, CreateDiskRequest, Disk, DiskResponse, ExtendMode, ImageError, ImageManager,
    ImageResponse, ImageSettings, PullImageRequest, ResizeDiskRequest, disk::requested_size,
};
use crate::instance::runner::Runner;
use crate::models::{
    DiskSelection, HostBootPolicy, MAX_STOP_GRACE_SECS, NetworkAttachment, PowerState,
    RestartPolicy, Vm, VmConfig, VmPhase, VmState, VolumeBinding,
};
use crate::network::{
    self, CreateNetworkRequest, NetError, Netd, Network, NetworkMode, NetworkStore,
};
use crate::store::{Commit, Event, EventKind, PersistenceError, VmStore, event_key};
use crate::tenancy::{self, Delta, ProjectStore, QuotaMode, QuotaOverrun, TenancyError, Usage};
use arc_swap::ArcSwap;
use glidex_netd::proto::{BridgeRecord, NatInfo, Op};
use glidex_ovs::bridge::{BridgeSpec, Datapath};
use glidex_ovs::nat::NatSpec;
use glidex_ovs::vm_port::VmPortKind;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::RwLock;

#[derive(Debug)]
pub enum VmManagerError {
    VmNotFound(String),
    VmAlreadyExists(String),
    InvalidState {
        current: VmState,
        operation: String,
    },
    HypervisorError(HypervisorError),
    PersistenceError(String),
    HypervisorNotAvailable(HypervisorType),
    Credential(CredentialError),
    CredentialInUse {
        username: String,
        vms: Vec<String>,
    },
    Network(NetError),
    Image(ImageError),
    Datastore(crate::datastore::record::DatastoreError),
    /// A VM's folder can't be used here now (spec/39-vm-folders.md §3).
    FolderUnreachable(String),
    /// The request would go over these project quotas.
    QuotaExceeded(Vec<QuotaOverrun>),
    /// The request would go over the tenant's cap on this cluster
    /// (spec/19-tenancy.md D19).
    TenantQuotaExceeded(Vec<QuotaOverrun>),
    Tenancy(TenancyError),
    /// The VM is being deleted: its spec no longer changes (§6.3).
    Deleting(String),
    /// `If-Match` named another resource version (§12.1).
    PreconditionFailed {
        expected: u64,
        actual: u64,
    },
    /// The VM is migrating: it can't be stopped, moved or deleted until
    /// the migration ends or is cancelled (spec/32-live-migration.md,
    /// decision 16). `operation`: the `migrate` operation that follows it,
    /// if it has one (spec/34-operations.md D7, D22), which the API answers
    /// as `details.operation`. Made with [`VmManagerError::migrating`].
    Migrating {
        vm: String,
        operation: Option<String>,
    },
    /// A cancel for a VM with no migration in progress.
    NotMigrating(String),
    /// The disk is moving to another datastore (spec/24-storage.md §8.3):
    /// what can't act on it while it moves (attach, launch, resize,
    /// extend-root, extract-kernel, another move, delete) is refused.
    /// `operation`: the `move-disk` operation that follows the move, if it
    /// has one (spec/34-operations.md D7, D25), which the API answers as
    /// `details.operation`, with `409 conflict`. Made with
    /// [`VmManager::disk_moving`].
    DiskMoving {
        disk: String,
        datastore: String,
        operation: Option<String>,
    },
    /// What waits for an image's pull is refused while the pull runs (a VM
    /// booting a kernel or firmware still being pulled, a retry while the
    /// last pull's operation hasn't ended):
    /// `message` says what. `operation`: the `import-image` operation of the
    /// pull, if it has one (spec/34-operations.md D7, D29), which the API
    /// answers as `details.operation`, with `409 conflict`. Made with
    /// [`VmManager::image_pulling`].
    ImagePulling {
        message: String,
        operation: Option<String>,
    },
}

pub(crate) fn router_err(e: crate::router::RouterError) -> VmManagerError {
    use crate::router::RouterError as R;
    VmManagerError::Network(match e {
        R::NotFound(m) => NetError::NotFound(m),
        R::Invalid(m) => NetError::Invalid(m),
        R::Conflict(m) => NetError::Conflict(m),
        R::PoolExhausted => NetError::ExternalPoolExhausted,
        R::NoZone => NetError::Conflict(e.to_string()),
        R::Storage(m) => NetError::Storage(m),
    })
}

impl From<crate::store::StoreError> for VmManagerError {
    fn from(e: crate::store::StoreError) -> Self {
        VmManagerError::PersistenceError(e.to_string())
    }
}

impl std::fmt::Display for VmManagerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VmManagerError::VmNotFound(id) => write!(f, "VM not found: {}", id),
            VmManagerError::VmAlreadyExists(name) => write!(f, "VM already exists: {}", name),
            VmManagerError::InvalidState { current, operation } => {
                write!(f, "Invalid state {} for operation: {}", current, operation)
            }
            VmManagerError::HypervisorError(e) => write!(f, "Hypervisor error: {}", e),
            VmManagerError::PersistenceError(e) => write!(f, "Persistence error: {}", e),
            VmManagerError::HypervisorNotAvailable(h) => {
                write!(f, "Hypervisor not available: {:?}", h)
            }
            VmManagerError::Credential(e) => write!(f, "{}", e),
            VmManagerError::Network(e) => write!(f, "{}", e),
            VmManagerError::Image(e) => write!(f, "{}", e),
            VmManagerError::Datastore(e) => write!(f, "{}", e),
            VmManagerError::FolderUnreachable(m) => write!(f, "{}", m),
            VmManagerError::QuotaExceeded(o) => {
                write!(
                    f,
                    "{}",
                    o.iter()
                        .map(|o| o.to_string())
                        .collect::<Vec<_>>()
                        .join("; ")
                )
            }
            VmManagerError::TenantQuotaExceeded(o) => {
                write!(
                    f,
                    "tenant cap on this cluster: {}",
                    o.iter()
                        .map(|o| o.to_string())
                        .collect::<Vec<_>>()
                        .join("; ")
                )
            }
            VmManagerError::Tenancy(e) => write!(f, "{}", e),
            VmManagerError::CredentialInUse { username, vms } => {
                write!(
                    f,
                    "credential {} is used by VM(s): {}",
                    username,
                    vms.join(", ")
                )
            }
            VmManagerError::Deleting(name) => write!(f, "VM {} is being deleted", name),
            VmManagerError::Migrating {
                vm,
                operation: Some(op),
            } => write!(
                f,
                "VM {vm} is migrating (operation {op}); cancel the migration first"
            ),
            VmManagerError::Migrating {
                vm,
                operation: None,
            } => write!(f, "VM {vm} is migrating; cancel the migration first"),
            VmManagerError::NotMigrating(name) => write!(f, "VM {name} isn't migrating"),
            VmManagerError::DiskMoving {
                disk,
                datastore,
                operation: Some(op),
            } => write!(
                f,
                "disk {disk} is moving to datastore {datastore} (operation {op}); wait for the move to end"
            ),
            VmManagerError::DiskMoving {
                disk,
                datastore,
                operation: None,
            } => write!(
                f,
                "disk {disk} is moving to datastore {datastore}; wait for the move to end"
            ),
            VmManagerError::ImagePulling {
                message,
                operation: Some(op),
            } => write!(f, "{message} (operation {op})"),
            VmManagerError::ImagePulling {
                message,
                operation: None,
            } => write!(f, "{message}"),
            VmManagerError::PreconditionFailed { expected, actual } => {
                write!(f, "resource version is {}, not {}", actual, expected)
            }
        }
    }
}

impl VmManagerError {
    /// `409 migrating` for `vm`, whose migration is in progress, with the
    /// operation that follows it (the VM's `status.operation`, else its
    /// record's): none for a migration from before operations (D23).
    pub fn migrating(vm: &Vm) -> Self {
        VmManagerError::Migrating {
            vm: vm.name.clone(),
            operation: vm.status.operation.clone().or_else(|| {
                vm.status
                    .migration
                    .as_ref()
                    .and_then(|m| m.operation.clone())
            }),
        }
    }
}

impl From<HypervisorError> for VmManagerError {
    fn from(e: HypervisorError) -> Self {
        VmManagerError::HypervisorError(e)
    }
}

impl From<NetError> for VmManagerError {
    fn from(e: NetError) -> Self {
        VmManagerError::Network(e)
    }
}

impl From<ImageError> for VmManagerError {
    fn from(e: ImageError) -> Self {
        VmManagerError::Image(e)
    }
}

impl From<crate::datastore::record::DatastoreError> for VmManagerError {
    fn from(e: crate::datastore::record::DatastoreError) -> Self {
        VmManagerError::Datastore(e)
    }
}

impl From<TenancyError> for VmManagerError {
    fn from(e: TenancyError) -> Self {
        VmManagerError::Tenancy(e)
    }
}

impl From<CredentialError> for VmManagerError {
    fn from(e: CredentialError) -> Self {
        VmManagerError::Credential(e)
    }
}

impl From<PersistenceError> for VmManagerError {
    fn from(e: PersistenceError) -> Self {
        match e {
            PersistenceError::Disk(e) => VmManagerError::Image(e),
            PersistenceError::MacInUse(m) => VmManagerError::Network(NetError::Conflict(m)),
            e => VmManagerError::PersistenceError(e.to_string()),
        }
    }
}

/// Which projects may use a host network (spec/19-tenancy.md D25), set
/// on its record before the record is first written.
#[derive(Debug, Clone, Default)]
pub struct NetworkAccess {
    pub grants: Vec<String>,
    pub tenant_grants: Vec<String>,
    pub all_projects: bool,
}

impl NetworkAccess {
    fn apply(self, net: &mut Network) {
        net.grants = self.grants;
        net.tenant_grants = self.tenant_grants;
        net.all_projects = self.all_projects;
    }
}

/// An orphan found at startup (§9.4, D17): reported, never touched.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Orphan {
    pub kind: &'static str,
    pub id: String,
}

/// How [`VmManager::wait_converged`] ended.
#[derive(Debug)]
pub enum Waited {
    /// Converged, or failed (see its `Ready` condition).
    Decided(Box<Vm>),
    /// The VM is gone (a deletion finished).
    Gone,
    TimedOut(Option<Box<Vm>>),
}

/// Desired-state options of a new VM (§7.1).
#[derive(Debug, Clone, Default)]
pub struct VmOptions {
    pub power: Option<PowerState>,
    pub restart_policy: Option<RestartPolicy>,
    pub on_host_boot: Option<HostBootPolicy>,
    pub stop_grace_secs: Option<u32>,
    /// Pin the VM to a node (id or name).
    pub node: Option<String>,
    /// `VmSpec::device_nodes`, from the caller's grants.
    pub device_nodes: Option<Vec<String>>,
    /// A fork of a checkpoint (spec/33-agent-sandboxes.md §5.4): its root
    /// and data disks are clones of the checkpoint's, made with it.
    pub fork: Option<NewFork>,
    /// Its own cloud-init seed, uploaded (spec/39-vm-folders.md D14).
    pub seed: Option<Arc<Vec<u8>>>,
}

/// What makes a new VM a fork: its lineage (D23), and the checkpoint's
/// disks it gets a clone of, each with its snapshot, the root disk first.
#[derive(Debug, Clone)]
pub struct NewFork {
    pub of: crate::models::ForkOf,
    pub disks: Vec<(Disk, crate::sandbox::checkpoint::CheckpointDisk)>,
}

/// `PATCH /vms/{id}`: a JSON merge patch of `spec` (§12.1). Immutable
/// fields are accepted by the parser only to be refused with a clear
/// error.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmPatch {
    /// A new name (spec/12-reconciliation.md §7.7): `meta`, not `spec`.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub power: Option<PowerState>,
    #[serde(default)]
    pub restart_policy: Option<RestartPolicy>,
    #[serde(default)]
    pub on_host_boot: Option<HostBootPolicy>,
    #[serde(default)]
    pub stop_grace_secs: Option<u32>,
    #[serde(default)]
    pub config: Option<ConfigPatch>,
    /// `VmSpec::device_nodes` again, set by the service with new
    /// `vfio_devices`; never from the request body.
    #[serde(skip)]
    pub device_nodes: Option<Option<Vec<String>>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigPatch {
    #[serde(default)]
    pub vcpu_count: Option<u8>,
    #[serde(default)]
    pub min_vcpus: Option<Option<u8>>,
    #[serde(default)]
    pub max_vcpus: Option<Option<u8>>,
    #[serde(default)]
    pub cpu_weight: Option<Option<u32>>,
    #[serde(default)]
    pub mem_size_mib: Option<u32>,
    #[serde(default)]
    pub kernel_args: Option<String>,
    /// `null` removes the credential.
    #[serde(default)]
    pub credential: Option<serde_json::Value>,
    /// A token id, or `null` to remove the service account.
    #[serde(default)]
    pub service_account: Option<serde_json::Value>,
    #[serde(default)]
    pub hugepages: Option<bool>,
    /// `2M`, `1G`, or `null` for the node's default size.
    #[serde(default)]
    pub hugepage_size: Option<serde_json::Value>,
    #[serde(default)]
    pub numa_policy: Option<crate::models::NumaPolicy>,
    #[serde(default)]
    pub cpu_policy: Option<crate::models::CpuPolicy>,
    /// Pool requests, replacing the list.
    #[serde(default)]
    pub devices: Option<Vec<crate::models::DeviceRequest>>,
    #[serde(default)]
    pub vfio_devices: Option<Vec<String>>,
    /// Disk ids or names, replacing the list.
    #[serde(default)]
    pub data_disks: Option<Vec<String>>,
    #[serde(default)]
    pub networks: Option<Vec<NetworkAttachment>>,
    /// Kernel image id or name (spec/23-kernel-boot.md K6); next launch.
    #[serde(default)]
    pub kernel: Option<String>,
    /// Follow the guest's kernels (K11); next launch. A `kernel` change
    /// without it turns it off.
    #[serde(default)]
    pub kernel_from_disk: Option<bool>,
    // Immutable (§7.3): present only to be refused.
    #[serde(default)]
    pub hypervisor: Option<serde_json::Value>,
    #[serde(default)]
    pub kernel_image_path: Option<serde_json::Value>,
    #[serde(default)]
    pub initrd_path: Option<serde_json::Value>,
    #[serde(default)]
    pub generate_seed: Option<serde_json::Value>,
    #[serde(default)]
    pub firmware_path: Option<serde_json::Value>,
    #[serde(default)]
    pub firmware: Option<serde_json::Value>,
    #[serde(default)]
    pub rootfs_path: Option<serde_json::Value>,
    #[serde(default)]
    pub cloud_init_path: Option<serde_json::Value>,
    #[serde(default)]
    pub root_disk: Option<serde_json::Value>,
    #[serde(default)]
    pub image: Option<serde_json::Value>,
}

impl ConfigPatch {
    pub fn immutable_fields(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        for (name, present) in [
            ("hypervisor", self.hypervisor.is_some()),
            ("kernel_image_path", self.kernel_image_path.is_some()),
            ("initrd_path", self.initrd_path.is_some()),
            ("generate_seed", self.generate_seed.is_some()),
            ("firmware_path", self.firmware_path.is_some()),
            ("firmware", self.firmware.is_some()),
            ("rootfs_path", self.rootfs_path.is_some()),
            ("cloud_init_path", self.cloud_init_path.is_some()),
            ("root_disk", self.root_disk.is_some()),
            ("image", self.image.is_some()),
        ] {
            if present {
                v.push(name);
            }
        }
        v
    }
}

pub struct VmManager {
    pub(crate) vms: RwLock<HashMap<String, Vm>>,
    pub(crate) store: VmStore,
    pub(crate) credentials: CredentialStore,
    pub(crate) networks: NetworkStore,
    pub(crate) projects: ProjectStore,
    pub(crate) tenants: crate::tenants::TenantStore,
    pub(crate) netd: Netd,
    pub(crate) images: Arc<ImageManager>,
    /// Where per-VM state outside the database lives (next to it).
    pub(crate) data_dir: PathBuf,
    pub(crate) settings: ArcSwap<Settings>,
    pub(crate) runner: ArcSwap<Runner>,
    pub(crate) queue: Arc<WorkQueue>,
    /// Bumped on every VM write; `?wait` and tests watch it.
    /// Rung after every write to a VM, disk, image or network.
    pub(crate) changed: crate::store::Bell,
    /// Serializes "write `status.nics` + attach a port" with `sync_vms`, so
    /// a sync never detaches a port a reconcile is adding (D16).
    pub(crate) ports_lock: tokio::sync::Mutex<()>,
    /// The live migrations this node is sending, and those whose cancel it
    /// has asked of Cloud Hypervisor or whose delegates it has dropped
    /// (spec/32-live-migration.md §4).
    pub(crate) migration_sends: std::sync::Mutex<crate::controller::migration_source::Sends>,
    /// `(vm id, pid)` pairs with an exit watch running.
    pub(crate) watched: std::sync::Mutex<std::collections::HashSet<(String, u32)>>,
    /// VM id → the generation its folder's `vm.json` has, as written here
    /// (spec/39-vm-folders.md D3).
    pub(crate) folders_written: std::sync::Mutex<HashMap<String, u64>>,
    /// Held while a `vm.json` is written.
    pub(crate) folder_writes: tokio::sync::Mutex<()>,
    pub(crate) orphans: std::sync::Mutex<Vec<Orphan>>,
    /// netd's socket identity at the last port sync (restart detection).
    pub(crate) netd_seen: std::sync::Mutex<Option<(u64, u64)>>,
    /// The RoCE peers netd has from us (spec/09-networking.md §8.7.3).
    pub(crate) roce_sent: std::sync::Mutex<crate::controller::roce::Sent>,
    /// This node's VMs' guest agents: when each last asked, and forks'
    /// reports (spec/33-agent-sandboxes.md D27).
    pub(crate) agents: crate::sandbox::post_fork::Agents,
    /// The leader's `ovn-nbctl` daemon (spec/14-clustering.md §11.1).
    pub(crate) nb_daemon: std::sync::Mutex<glidex_ovn::daemon::NbDaemon>,
    pub(crate) controllers_started: std::sync::atomic::AtomicBool,
    /// `initialize` has loaded the VMs into `vms`. Before that every VM is
    /// unknown, and the probe keeps every hold (S26).
    pub(crate) vms_loaded: std::sync::atomic::AtomicBool,
    sched: ArcSwap<crate::cluster::config::SchedulerConfig>,
    reserved: ArcSwap<crate::cluster::config::NodeReserved>,
    /// This host's web UI address, as a server publishes it
    /// (spec/28-host-page.md W3).
    ui_url: ArcSwap<Option<String>>,
    /// The pins of the API certificate served, and of a renewed one held
    /// (spec/19-tenancy.md D90): `(serving, pending)`.
    api_pins: ArcSwap<(Option<String>, Option<String>)>,
    /// The device pools and grants in force: the cluster setting if
    /// written, else this host's file (spec/22-host-topology.md H20).
    pci_pools: ArcSwap<Vec<crate::config::PciPool>>,
    /// `pci_pools` and the discovered pools over the nodes' summaries
    /// (spec/22-host-topology.md H21): what requests resolve against.
    pools_in_force: ArcSwap<Vec<crate::config::PciPool>>,
    pci_grants: ArcSwap<Vec<crate::config::PciGrant>>,
    /// `pci` as this host's file has it.
    pci_file: ArcSwap<crate::config::PciConfig>,
    /// The file's pools and grants were reported as ignored.
    pci_file_warned: std::sync::atomic::AtomicBool,
    /// What this host runs OVN with: the cluster setting (if written) over
    /// the file's per-host part (spec/16-clustering-ui.md §8a).
    pub(crate) ovn: ArcSwap<crate::cluster::config::OvnConfig>,
    /// `cluster.ovn` as this host's file has it.
    ovn_file: ArcSwap<crate::cluster::config::OvnConfig>,
    /// The file's cluster-wide OVN fields were reported as ignored.
    ovn_file_warned: std::sync::atomic::AtomicBool,
    /// Held while a probe round does the leader's hyperstor upkeep, so
    /// rounds that overlap don't each renew, refresh and collect.
    hyperstor_upkeep: std::sync::Mutex<()>,
    /// When each waiting disk's next create attempt may run, and the wait
    /// that set it (the disk controller's own writes would otherwise run
    /// it again at once).
    pub(crate) disk_retry: std::sync::Mutex<HashMap<String, (std::time::Instant, Duration)>>,
    /// Since when nothing on this node has needed each image copy it holds
    /// (spec/36-image-service.md I17): in memory, so a restart starts the
    /// count again.
    pub(crate) image_unneeded: std::sync::Mutex<HashMap<String, std::time::Instant>>,
    nodes: crate::node::NodeStore,
    /// Long operations (spec/34-operations.md).
    operations: Arc<crate::operations::Operations>,
    roles: std::sync::Mutex<crate::node::Roles>,
    db_path: PathBuf,
    /// This host's cluster membership, once it has one (spec/14-clustering.md).
    cluster: arc_swap::ArcSwapOption<crate::cluster::Cluster>,
    /// The API router, handed to the cluster for forwarded requests.
    api_router: std::sync::OnceLock<axum::Router>,
    api_app: std::sync::OnceLock<Arc<crate::api::App>>,
    secrets_key: std::sync::OnceLock<Arc<dyn crate::cluster::runtime::SecretsKey>>,
    node_link: std::sync::OnceLock<Arc<crate::cluster::agent::NodeLink>>,
    /// The controllers' tasks, aborted by `stop_controllers`.
    pub(crate) tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Resource usage metering (spec/13-metering.md), once started.
    pub(crate) meter: arc_swap::ArcSwapOption<crate::metering::Meter>,
    pub(crate) meter_tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    pub(crate) metering_cfg: std::sync::Mutex<Option<crate::config::MeteringConfig>>,
    /// `GET /metrics`'s last body and when it was rendered (spec/37-metrics.md D10).
    pub(crate) metrics_body: std::sync::Mutex<Option<(std::time::Instant, Arc<String>)>>,
    /// The leader's last OVN probe for `/metrics` (spec/37-metrics.md D9).
    pub(crate) ovn_probe: std::sync::Mutex<Option<crate::metrics::OvnProbe>>,
    /// The vsock CIDs this node's QEMU launches took, by VM, until their
    /// instance records hold them or the VM is gone (`vsock::assign`).
    pub(crate) vsock_cids: std::sync::Mutex<HashMap<String, u32>>,
    pub(crate) me: Weak<VmManager>,
    /// A test's PCI tree, read in place of this host's sysfs when planning
    /// switch-local P2P.
    #[cfg(test)]
    pub(crate) switch_p2p_tree: std::sync::OnceLock<crate::topology::TopologyTree>,
}

type RootBinding = (VolumeBinding, Disk);

/// A disk name derived from a VM name (`<vm>-root`), made valid.
fn root_disk_name(vm_name: &str) -> String {
    let base: String = vm_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let base = base.trim_start_matches('.');
    let base = if base.is_empty() { "vm" } else { base };
    let mut name = format!("{}-root", base);
    name.truncate(64);
    name
}

/// `kernel_from_disk` (spec/23-kernel-boot.md K11) needs a kernel image to
/// start from and fall back to, and a managed root disk to extract from.
fn check_kernel_from_disk(c: &VmConfig) -> Result<(), VmManagerError> {
    if c.kernel_image.is_none() || c.root_disk.is_none() {
        return Err(invalid(
            "kernel_from_disk needs a kernel image (kernel) and a managed root disk (image or root_disk)",
        ));
    }
    Ok(())
}

pub(crate) fn invalid(msg: impl Into<String>) -> VmManagerError {
    HypervisorError::InvalidConfig(msg.into()).into()
}

impl VmManager {
    /// Create a new VmManager with persistence at the default location
    pub fn new() -> Result<Arc<Self>, VmManagerError> {
        Self::with_db_path(Self::default_db_path())
    }

    /// Create a new VmManager with persistence at a custom path
    pub fn with_db_path(db_path: PathBuf) -> Result<Arc<Self>, VmManagerError> {
        Self::with_db_path_and_netd(db_path, Netd::from_env())
    }

    /// As `with_db_path`, talking to the glidex-netd at `netd`.
    pub fn with_db_path_and_netd(
        db_path: PathBuf,
        netd: Netd,
    ) -> Result<Arc<Self>, VmManagerError> {
        // The cluster files live beside it (paths::file_in).
        crate::paths::checked_path(&db_path).map_err(VmManagerError::PersistenceError)?;
        let store = VmStore::open(&db_path)?;
        Self::build(db_path, store, netd, None)
    }

    /// As [`with_db_path_and_netd`](Self::with_db_path_and_netd), for a host
    /// that may be in a cluster: if it has a cluster identity, its Raft
    /// member is started before anything touches the store, so no write ever
    /// bypasses the log (spec/14-clustering.md §6.1).
    pub async fn open(
        db_path: PathBuf,
        netd: Netd,
        cfg: &crate::config::Config,
    ) -> Result<Arc<Self>, VmManagerError> {
        crate::paths::checked_path(&db_path).map_err(VmManagerError::PersistenceError)?;
        // A departure that committed before the last restart finishes first (§5.8.2).
        match crate::cluster::departure::finish_pending(&db_path) {
            Ok(true) => tracing::warn!(
                "finished leaving the cluster: this host is standalone and owns its VMs"
            ),
            Ok(false) => {}
            Err(e) => tracing::error!("a pending departure could not be finished: {}", e),
        }
        let store = VmStore::open(&db_path)?;
        let files = crate::cluster::identity::Files::beside(&db_path);
        let cluster = match files
            .load_identity()
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?
        {
            Some(identity) => {
                crate::authz::set_identity(&identity.cluster_id, &identity.node_id);
                crate::authz::set_local_account_scope(
                    (!cfg.cluster.shared_local_accounts).then(|| identity.node_id.clone()),
                );
                let listen = cfg.cluster.listen;
                let c = crate::cluster::Cluster::start(
                    store.database(),
                    files,
                    identity,
                    cfg.cluster.clone(),
                    listen,
                )
                .await
                .map_err(|e| VmManagerError::PersistenceError(format!("cluster: {e}")))?;
                // A restarting node waits briefly for a leader; without one the
                // control plane still comes up and serves stale reads.
                if c.wait_for_leader(std::time::Duration::from_secs(10))
                    .await
                    .is_none()
                {
                    tracing::warn!(
                        "no cluster leader yet: serving local, possibly stale, state until a quorum is back"
                    );
                }
                Some(c)
            }
            None => None,
        };
        Self::build(db_path, store, netd, cluster)
    }

    fn build(
        db_path: PathBuf,
        store: VmStore,
        netd: Netd,
        cluster: Option<Arc<crate::cluster::Cluster>>,
    ) -> Result<Arc<Self>, VmManagerError> {
        let base = db_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let changed = store.database().bell();
        let images = ImageManager::new(store.database(), ImageSettings::from_env(&base))?;
        for ty in [
            HypervisorType::CloudHypervisor,
            HypervisorType::Qemu,
            HypervisorType::Pylon,
        ] {
            if !crate::hypervisor::driver(ty).is_available() {
                tracing::warn!(
                    "Hypervisor {} binary {:?} not found — VMs configured for it will fail to start",
                    ty,
                    ty.binary_name()
                );
            }
        }
        let settings = Settings::default();
        let runner = Runner::new(settings.runner);
        let credentials = CredentialStore::new(store.database())?;
        let networks = NetworkStore::new(store.database())?;
        let projects = ProjectStore::new(store.database())?;
        let tenants = crate::tenants::TenantStore::new(store.database())
            .map_err(|e| VmManagerError::Tenancy(TenancyError::Storage(e.to_string())))?;
        let nodes = crate::node::NodeStore::new(store.database());
        let operations = Arc::new(crate::operations::Operations::new(store.database()));
        let mgr = Arc::new_cyclic(|me| Self {
            vms: RwLock::new(HashMap::new()),
            credentials,
            networks,
            projects,
            tenants,
            netd,
            images,
            store,
            data_dir: base,
            settings: ArcSwap::from_pointee(settings),
            runner: ArcSwap::from_pointee(runner),
            queue: Arc::new(WorkQueue::new()),
            changed,
            ports_lock: tokio::sync::Mutex::new(()),
            migration_sends: Default::default(),
            watched: std::sync::Mutex::new(Default::default()),
            folders_written: std::sync::Mutex::new(Default::default()),
            folder_writes: Default::default(),
            orphans: std::sync::Mutex::new(Vec::new()),
            netd_seen: std::sync::Mutex::new(None),
            roce_sent: Default::default(),
            agents: Default::default(),
            metrics_body: std::sync::Mutex::new(None),
            ovn_probe: std::sync::Mutex::new(None),
            vsock_cids: std::sync::Mutex::new(HashMap::new()),
            nb_daemon: std::sync::Mutex::new(glidex_ovn::daemon::NbDaemon::new(
                crate::paths::run_dir().join("ovn"),
            )),
            controllers_started: std::sync::atomic::AtomicBool::new(false),
            vms_loaded: std::sync::atomic::AtomicBool::new(false),
            sched: ArcSwap::from_pointee(Default::default()),
            reserved: ArcSwap::from_pointee(Default::default()),
            ui_url: ArcSwap::from_pointee(None),
            api_pins: ArcSwap::from_pointee((None, None)),
            pci_pools: ArcSwap::from_pointee(Vec::new()),
            pools_in_force: ArcSwap::from_pointee(Vec::new()),
            pci_grants: ArcSwap::from_pointee(Vec::new()),
            pci_file: ArcSwap::from_pointee(Default::default()),
            pci_file_warned: std::sync::atomic::AtomicBool::new(false),
            ovn: ArcSwap::from_pointee(Default::default()),
            ovn_file: ArcSwap::from_pointee(Default::default()),
            ovn_file_warned: std::sync::atomic::AtomicBool::new(false),
            hyperstor_upkeep: std::sync::Mutex::new(()),
            disk_retry: std::sync::Mutex::new(HashMap::new()),
            image_unneeded: std::sync::Mutex::new(HashMap::new()),
            nodes,
            operations,
            roles: std::sync::Mutex::new(crate::node::Roles::STANDALONE),
            db_path,
            cluster: arc_swap::ArcSwapOption::empty(),
            api_router: std::sync::OnceLock::new(),
            api_app: std::sync::OnceLock::new(),
            secrets_key: std::sync::OnceLock::new(),
            node_link: std::sync::OnceLock::new(),
            tasks: std::sync::Mutex::new(Vec::new()),
            meter: arc_swap::ArcSwapOption::empty(),
            meter_tasks: std::sync::Mutex::new(Vec::new()),
            metering_cfg: std::sync::Mutex::new(None),
            me: me.clone(),
            #[cfg(test)]
            switch_p2p_tree: std::sync::OnceLock::new(),
        });
        if let Some(c) = cluster {
            mgr.attach_cluster(c);
        }
        Ok(mgr)
    }

    /// Apply `control-plane.json`'s `reconcile` and `console` sections.
    /// Call before [`Self::initialize`].
    pub fn configure(&self, cfg: &crate::config::Config) {
        let s = Settings::from_config(cfg);
        self.runner.store(Arc::new(Runner::new(s.runner)));
        self.settings.store(Arc::new(s));
        self.sched.store(Arc::new(cfg.cluster.scheduler.clone()));
        self.reserved
            .store(Arc::new(cfg.cluster.node_reserved.clone()));
        self.pci_file.store(Arc::new(cfg.pci.clone()));
        self.ovn_file.store(Arc::new(cfg.cluster.ovn.clone()));
        self.apply_ovn_settings();
        self.apply_pci_settings();
    }

    /// Recompute the pools and grants in force from the cluster setting and
    /// the file (at start, and whenever the setting changes).
    pub fn apply_pci_settings(&self) {
        let file = self.pci_file.load_full();
        let next = match self.pci_settings() {
            Some(s) => {
                let file_says_something = !file.pools.is_empty() || !file.allow.is_empty();
                if file_says_something
                    && !s.same_as(&file)
                    && !self
                        .pci_file_warned
                        .swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    tracing::warn!(
                        "control-plane.json's pci.pools and pci.allow are ignored: the cluster's device setting decides (spec/22-host-topology.md H20)"
                    );
                }
                s.config()
            }
            None => (*file).clone(),
        };
        if **self.pci_pools.load() != next.pools {
            for name in file.overrides.keys() {
                if !next.pools.iter().any(|p| p.name == *name) {
                    tracing::warn!(
                        "control-plane.json's pci.overrides names {name}, which is no pool (spec/22-host-topology.md H23)"
                    );
                }
            }
            self.pci_pools.store(Arc::new(next.pools));
        }
        if **self.pci_grants.load() != next.allow {
            for (name, n) in self.ambiguous_grant_names(&next.allow) {
                tracing::warn!(
                    "pci.allow names project {name}, which {n} projects have: it grants none of them until it is named as <tenant>/{name} or by id (spec/22-host-topology.md H26)"
                );
            }
            self.pci_grants.store(Arc::new(next.allow));
        }
        self.refresh_pools();
    }

    /// The bare project names in `grants` that several projects have
    /// (spec/22-host-topology.md H26).
    pub fn ambiguous_grant_names(
        &self,
        grants: &[crate::config::PciGrant],
    ) -> Vec<(String, usize)> {
        self.projects()
            .ambiguous_names(
                grants
                    .iter()
                    .flat_map(|g| g.projects.iter().map(String::as_str)),
            )
            .unwrap_or_default()
    }

    /// At start, when `control-plane.json`'s `pci.allow` is in force: an
    /// error if it names a project by a bare name that several projects
    /// have (spec/22-host-topology.md H26). Once the cluster's setting
    /// decides, the file is ignored and a write of the setting is checked
    /// instead.
    pub fn check_pci_grant_names(&self) -> Result<(), String> {
        if self.pci_settings().is_some() {
            return Ok(());
        }
        let bad = self.ambiguous_grant_names(&self.pci_file.load().allow);
        if bad.is_empty() {
            return Ok(());
        }
        Err(ambiguous_grant_message(
            "control-plane.json's pci.allow",
            &bad,
        ))
    }

    /// Recompute the pools in force: the defined ones and those discovered
    /// over the nodes' summaries (at start, when the setting changes, and
    /// when a node's record does).
    pub fn refresh_pools(&self) {
        let defined = self.pci_pools.load_full();
        let nodes = self.nodes.list().unwrap_or_default();
        let mut all = (*defined).clone();
        all.extend(crate::pci_discovery::discover(&defined, &nodes));
        if **self.pools_in_force.load() != all {
            self.pools_in_force.store(Arc::new(all));
        }
    }

    /// The cluster's device pools and grants, if a setting was written.
    pub fn pci_settings(&self) -> Option<crate::pci_settings::PciSettings> {
        crate::pci_settings::read(&self.store.database())
    }

    /// On the leader (or a standalone host) whose pools are in the file,
    /// write the setting from the file once, so every server resolves the
    /// same pools and joining a cluster changes nothing about where they
    /// live.
    pub fn migrate_pci_settings(&self) {
        if !self.store.database().can_write() || self.pci_settings().is_some() {
            return;
        }
        let file = self.pci_file.load_full();
        if file.pools.is_empty() && file.allow.is_empty() {
            return;
        }
        let by = format!("migrate:{}", self.local_node_id());
        let s = crate::pci_settings::PciSettings::from_file(&file, &by, crate::auth::store::now());
        match crate::pci_settings::write(&self.store.database(), &s) {
            Ok(()) => {
                tracing::info!(
                    "wrote the cluster's device pools and grants from this server's control-plane.json"
                );
                self.apply_pci_settings();
            }
            Err(e) => tracing::warn!("writing the cluster's device setting: {}", e),
        }
    }

    /// Recompute the OVN configuration from the cluster setting and the
    /// file (at start, and whenever the setting changes).
    pub fn apply_ovn_settings(&self) {
        let file = self.ovn_file.load_full();
        let next = match crate::ovn_settings::read(&self.store.database()) {
            Some(s) => {
                let from_file = crate::ovn_settings::OvnSettings::from_file(&file);
                let file_says_something = from_file.enabled
                    || from_file.edge.is_some()
                    || from_file.nat_supernet.is_some()
                    || !from_file.dns_servers.is_empty();
                if file_says_something
                    && !s.same_options(&from_file)
                    && !self
                        .ovn_file_warned
                        .swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    tracing::warn!(
                        "control-plane.json's cluster.ovn options are ignored: the cluster's OVN setting decides (spec/16-clustering-ui.md §8a); only bridge_mappings is read from the file"
                    );
                }
                s.effective(&file)
            }
            None => (*file).clone(),
        };
        if *self.ovn.load_full() != next {
            if self.ovn.load().enabled != next.enabled {
                tracing::info!(enabled = next.enabled, "OVN setting changed");
            }
            self.ovn.store(Arc::new(next));
        }
    }

    /// The cluster's OVN setting, if one was written.
    pub fn ovn_settings(&self) -> Option<crate::ovn_settings::OvnSettings> {
        crate::ovn_settings::read(&self.store.database())
    }

    /// On the leader of a cluster enabled the old way (the file), write the
    /// setting from the file once, so every node follows it.
    pub fn migrate_ovn_settings(&self) {
        if self.cluster().is_none()
            || !self.store.database().can_write()
            || self.ovn_settings().is_some()
        {
            return;
        }
        let file = self.ovn_file.load_full();
        if !file.enabled {
            return;
        }
        let s = crate::ovn_settings::OvnSettings::from_file(&file);
        match crate::ovn_settings::write(&self.store.database(), &s) {
            Ok(()) => tracing::info!(
                "wrote the cluster's OVN setting from this server's control-plane.json"
            ),
            Err(e) => tracing::warn!("writing the cluster's OVN setting: {}", e),
        }
    }

    /// Where `req` goes, from the nodes' records and what each already carries.
    /// Every node's answer for `req`, `except` VM `except`'s own load
    /// (spec/32-live-migration.md §5: a migration's targets).
    pub(crate) fn evaluate_nodes(
        &self,
        vms: &HashMap<String, Vm>,
        except: &str,
        req: &crate::scheduler::Request,
    ) -> Vec<crate::scheduler::NodeFit> {
        crate::scheduler::evaluate(
            req,
            &self.node_loads_except(vms, Some(except)),
            &self.sched.load(),
        )
    }

    pub(crate) fn pick_node(
        &self,
        vms: &HashMap<String, Vm>,
        req: &crate::scheduler::Request,
    ) -> Result<crate::scheduler::Choice, Vec<(String, String)>> {
        crate::scheduler::schedule(req, &self.node_loads(vms), &self.sched.load())
    }

    /// The page size `vm`'s RAM is counted in on its node: what the
    /// scheduler recorded, else (placed before it counted) hugepages of the
    /// asked-for or default size when asked for, ordinary memory otherwise.
    fn counted_page_kib(vm: &Vm) -> u64 {
        if let Some(k) = vm.status.placement.as_ref().and_then(|p| p.page_kib) {
            return k;
        }
        let c = vm.config();
        if c.wants_hugepages() {
            c.hugepage_size
                .as_deref()
                .and_then(crate::models::hugepage_size_kib)
                .unwrap_or(2048)
        } else {
            crate::models::SMALL_PAGE_KIB
        }
    }

    /// The page size to record for a VM of `config` on a standalone host,
    /// which runs no scheduler: asked-for hugepages in their size (the
    /// start check enforces that they are there); otherwise `None`, so the
    /// node decides implicit hugepages at start from what is free.
    fn standalone_page_kib(&self, config: &VmConfig) -> Option<u64> {
        if !config.wants_hugepages() {
            return None;
        }
        config
            .hugepage_size
            .as_deref()
            .and_then(crate::models::hugepage_size_kib)
            .or_else(|| {
                self.nodes
                    .get(&self.local_node_id())
                    .ok()
                    .flatten()
                    .map(|n| n.status.features.hugepage_kib)
                    .filter(|k| *k > 0)
            })
            .or(Some(2048))
    }

    /// The device pools in force: defined and discovered
    /// (spec/22-host-topology.md §9, H20, H21).
    pub fn pci_pools(&self) -> Arc<Vec<crate::config::PciPool>> {
        self.pools_in_force.load_full()
    }

    /// The defined pools only: the setting's, else this host's file.
    pub fn defined_pools(&self) -> Arc<Vec<crate::config::PciPool>> {
        self.pci_pools.load_full()
    }

    /// The device grants in force (`pci.allow`; spec/22-host-topology.md H20).
    pub fn pci_grants(&self) -> Arc<Vec<crate::config::PciGrant>> {
        self.pci_grants.load_full()
    }

    /// Every node with what is placed on it, for the pool listing.
    pub(crate) async fn loads_by_node(&self) -> Vec<(crate::node::Node, crate::scheduler::Load)> {
        let vms = self.vms.read().await;
        self.node_loads(&vms)
    }

    /// The CPUs shared VMs on this node run on: all but the reserved and
    /// those the dedicated VMs placed here hold; empty while none are
    /// (spec/22-host-topology.md §8.1).
    /// The vsock device for `vm`'s launch (spec/29-workload-identity.md
    /// §7.2): Cloud Hypervisor's fixed CID and the socket in the VM's
    /// directory, or under QEMU a CID no other instance holds. `None`
    /// where this host's VMs can't open `/dev/vhost-vsock`.
    pub(crate) async fn vsock_binding(&self, vm: &Vm) -> Option<crate::models::VsockBinding> {
        use crate::hypervisor::HypervisorType;
        use crate::models::VsockBinding;
        match vm.hypervisor() {
            HypervisorType::CloudHypervisor | HypervisorType::Pylon => Some(VsockBinding {
                cid: crate::vsock::HYBRID_GUEST_CID,
                socket: Some(vm.paths().vsock_socket),
            }),
            HypervisorType::Qemu => {
                if !crate::devaccess::vm_can_open(std::path::Path::new(crate::vsock::VHOST_VSOCK)) {
                    return None;
                }
                // Every recorded instance's CID, other nodes' too: a few
                // numbers fewer to choose from, and no question of where
                // an instance runs.
                let vms = self.vms.read().await;
                let recorded = vms
                    .values()
                    .map(|v| {
                        let cid = v.status.instance.as_ref().and_then(|i| i.vsock_cid);
                        (v.id.as_str(), cid)
                    })
                    .collect();
                let mut taken = self.vsock_cids.lock().unwrap_or_else(|e| e.into_inner());
                let cid = crate::vsock::assign(&vm.id, &recorded, &mut taken)?;
                Some(VsockBinding { cid, socket: None })
            }
        }
    }

    pub(crate) async fn local_shared_pool(&self) -> Vec<u32> {
        let local = self.local_node_id();
        let Ok(Some(n)) = self.nodes.get(&local) else {
            return Vec::new();
        };
        let held: std::collections::BTreeSet<u32> = self
            .vms
            .read()
            .await
            .values()
            .filter_map(|v| v.status.placement.as_ref())
            .filter(|p| p.node == local)
            .flat_map(|p| p.cpus.iter().copied())
            .collect();
        crate::scheduler::shared_pool(&n, &held)
    }

    /// Where on this standalone host a VM goes (spec/22-host-topology.md H8):
    /// asked-for hugepages in their size and, under a NUMA or CPU policy,
    /// the NUMA node and CPUs the scheduler's fit picks against what the
    /// other VMs here hold. A `strict` VM that fits no NUMA node is refused.
    fn standalone_fit(
        &self,
        vms: &HashMap<String, Vm>,
        vm: &Vm,
        disks: &[Disk],
    ) -> Result<crate::scheduler::Fit, VmManagerError> {
        let page = self.standalone_page_kib(vm.config());
        let c = vm.config();
        let fit = crate::scheduler::Fit {
            page_kib: page.unwrap_or(crate::models::SMALL_PAGE_KIB),
            numa_aligned: true,
            ..Default::default()
        };
        let plain = c.numa_policy.is_none() && c.cpu_policy.is_shared() && c.devices.is_empty();
        if plain && !c.has_passthrough() {
            return Ok(fit);
        }
        let local = self.local_node_id();
        let Some((n, load)) = self
            .node_loads_except(vms, Some(&vm.id))
            .into_iter()
            .find(|(n, _)| n.meta.id == local)
        else {
            if plain {
                return Ok(fit);
            }
            return Err(VmManagerError::Network(NetError::Conflict(
                "this host has no node record to place the VM by".into(),
            )));
        };
        let req = self.sched_request(vm, disks);
        // 1 GiB pages are only ever taken through a placement, so they can be
        // counted here; the node decides 2 MiB ones at start.
        const GIB: u64 = crate::models::GIB_PAGE_KIB;
        if req.passthrough
            && crate::scheduler::page_kib(&n, &load, &req) == Ok(GIB)
            && let Ok(f) = crate::scheduler::place_on(&n, &load, &req, &self.sched.load(), GIB)
            && f.page_kib == GIB
        {
            return Ok(f);
        }
        if plain {
            return Ok(fit);
        }
        crate::scheduler::place_on(&n, &load, &req, &self.sched.load(), fit.page_kib)
            .map_err(|why| VmManagerError::Network(NetError::Conflict(why)))
    }

    /// Record `fit` in `vm`'s placement. `page_kib` stays unset on a
    /// standalone host for ordinary memory (the node decides implicit 2 MiB
    /// hugepages at start).
    fn apply_fit(&self, vm: &mut Vm, fit: crate::scheduler::Fit) {
        let standalone = self.cluster().is_none();
        let page = if standalone {
            (vm.config().wants_hugepages() || fit.page_kib != crate::models::SMALL_PAGE_KIB)
                .then_some(fit.page_kib)
        } else {
            Some(fit.page_kib)
        };
        let policy = !vm.config().numa_policy.is_none() || !vm.config().cpu_policy.is_shared();
        if let Some(p) = vm.status.placement.as_mut() {
            p.page_kib = page;
            p.numa_node = fit.numa_node;
            p.numa = fit.numa;
            p.cpus = fit.cpus;
            p.pool_devices = fit.pool_devices;
        }
        Self::note_numa_alignment(vm, policy, fit.numa_aligned);
    }

    /// `NumaAligned` for a VM with a NUMA or CPU policy: `False` when no
    /// single NUMA node could take a `preferred` VM.
    pub(crate) fn note_numa_alignment(vm: &mut Vm, policy: bool, aligned: bool) {
        if !policy {
            vm.status.conditions.retain(|c| c.kind != "NumaAligned");
            return;
        }
        let (status, reason, msg) = if aligned {
            (crate::models::Tristate::True, "Aligned", String::new())
        } else {
            (
                crate::models::Tristate::False,
                "NoNumaNodeFits",
                "no single NUMA node has its devices, memory and CPUs together; it spans the host"
                    .to_string(),
            )
        };
        crate::controller::vm::set_cond(
            &mut vm.status.conditions,
            "NumaAligned",
            status,
            reason,
            msg,
        );
    }

    /// Fit `vm` again on its node after a change to its memory, hugepages,
    /// CPUs, policies, devices or networks (spec/22-host-topology.md §6,
    /// §8a.3): its pages, NUMA node and dedicated CPUs. What no longer fits
    /// there is refused with 409. A running VM keeps its old binding until
    /// its next start.
    fn refit_placement(
        &self,
        vms: &HashMap<String, Vm>,
        vm: &mut Vm,
        disks: &[Disk],
    ) -> Result<(), VmManagerError> {
        let Some(node) = vm.status.placement.as_ref().map(|p| p.node.clone()) else {
            return Ok(());
        };
        let fit = if self.cluster().is_none() {
            self.standalone_fit(vms, vm, disks)?
        } else {
            let Some((n, load)) = self
                .node_loads_except(vms, Some(&vm.id))
                .into_iter()
                .find(|(n, _)| n.meta.id == node)
            else {
                return Ok(());
            };
            let req = self.sched_request(vm, disks);
            let conflict = |why: String| {
                VmManagerError::Network(NetError::Conflict(format!(
                    "node {}: {}",
                    n.spec.name, why
                )))
            };
            let page = crate::scheduler::page_kib(&n, &load, &req).map_err(conflict)?;
            crate::scheduler::place_on(&n, &load, &req, &self.sched.load(), page)
                .map_err(conflict)?
        };
        self.apply_fit(vm, fit);
        Ok(())
    }

    /// Every node that may take VMs, with what is placed on it.
    pub(crate) fn node_loads(
        &self,
        vms: &HashMap<String, Vm>,
    ) -> Vec<(crate::node::Node, crate::scheduler::Load)> {
        self.node_loads_except(vms, None)
    }

    /// [`Self::node_loads`] without what VM `except` takes.
    fn node_loads_except(
        &self,
        vms: &HashMap<String, Vm>,
        except: Option<&str>,
    ) -> Vec<(crate::node::Node, crate::scheduler::Load)> {
        let nodes = self.nodes.list().unwrap_or_default();
        let others = vms.values().filter(|v| Some(v.id.as_str()) != except);
        // A migration in progress also holds its target's placement
        // (spec/32-live-migration.md §4).
        let held = others.flat_map(|v| {
            let reserved = v.status.migrating().and_then(|m| m.placement.as_ref());
            v.status
                .placement
                .iter()
                .chain(reserved)
                .map(move |p| (v, p))
        });
        let mut loads = crate::scheduler::loads(held.map(|(v, p)| crate::scheduler::Placed {
            node: p.node.clone(),
            vcpus: v.config().vcpu_count as u64,
            mem_mib: v.config().mem_size_mib as u64,
            name: v.name.clone(),
            devices: Self::devices_held(v).cloned().collect(),
            page_kib: p.page_kib.unwrap_or_else(|| Self::counted_page_kib(v)),
            numa_node: p.numa_node,
            cpus: p.cpus.clone(),
            numa: p.numa.clone(),
            dpu_vfs: p.dpu_nics.len() as u32,
        }));
        nodes
            .into_iter()
            .filter(|n| !n.status.phase.is_tombstone())
            .map(|n| {
                let l = loads.remove(&n.meta.id).unwrap_or_default();
                (n, l)
            })
            .collect()
    }

    /// Where a VM of `config` (pinned to `pin`, using `data_disks`) could go,
    /// node by node, the scheduler's choice first (spec/16-clustering-ui.md §5.1).
    pub async fn preview_placement(
        &self,
        project: &str,
        config: &VmConfig,
        pin: Option<String>,
        data_disks: &[String],
        image: Option<&str>,
    ) -> Result<Vec<crate::scheduler::NodeFit>, VmManagerError> {
        let mut disks = Vec::new();
        for key in data_disks {
            disks.push(self.images.get_disk_in(key, self.tenant_scope(project))?);
        }
        let mut req = self.sched_request_for(config, pin, &disks);
        if let Some(key) = image {
            req.arch = self.images.get_image(key)?.arch.as_str().to_string();
        }
        let vms = self.vms.read().await;
        Ok(crate::scheduler::evaluate(
            &req,
            &self.node_loads(&vms),
            &self.sched.load(),
        ))
    }

    /// What `vm` asks of a node, given the disks it uses.
    pub(crate) fn sched_request_pub(&self, vm: &Vm, disks: &[Disk]) -> crate::scheduler::Request {
        self.sched_request(vm, disks)
    }

    fn sched_request(&self, vm: &Vm, disks: &[Disk]) -> crate::scheduler::Request {
        let mut r = self.sched_request_for(vm.config(), vm.spec.node.clone(), disks);
        r.device_nodes = vm.spec.device_nodes.clone();
        // Only nodes that reach its folder, as for a disk
        // (spec/39-vm-folders.md §4).
        if let Some(f) = &vm.spec.folder {
            r.disk_reach.push(self.datastore_reach(&f.datastore));
        }
        r
    }

    fn sched_request_for(
        &self,
        c: &VmConfig,
        pin: Option<String>,
        disks: &[Disk],
    ) -> crate::scheduler::Request {
        let nets = self.networks.list().unwrap_or_default();
        crate::scheduler::Request {
            vcpus: c.vcpu_count as u32,
            mem_mib: c.mem_size_mib as u64,
            hypervisor: c.hypervisor.to_string(),
            hugepages: c.wants_hugepages(),
            hugepage_kib: c
                .hugepage_size
                .as_deref()
                .and_then(crate::models::hugepage_size_kib),
            vhost_user: c.implicit_hugepages()
                && c.networks
                    .iter()
                    .filter_map(|a| nets.iter().find(|n| n.id == a.network))
                    .any(|n| n.port_type == glidex_ovs::vm_port::VmPortKind::VhostUser),
            passthrough: c.implicit_hugepages() && c.has_passthrough(),
            numa: c.numa_policy,
            cpu: c.cpu_policy,
            pin,
            disk_nodes: disks.iter().map(|d| d.node.clone()).collect(),
            disk_reach: self.disk_reach(disks),
            net_nodes: c
                .networks
                .iter()
                .filter_map(|a| nets.iter().find(|n| n.id == a.network))
                .filter(|n| n.scope == crate::network::NetworkScope::Node)
                .filter_map(|n| n.node.clone())
                .collect(),
            vfio: c.vfio_devices.clone(),
            device_nodes: None,
            pools: {
                let defs = self.pools_in_force.load();
                c.devices
                    .iter()
                    .filter_map(|r| {
                        defs.iter().find(|p| p.name == r.pool).map(|p| {
                            crate::scheduler::PoolRequest {
                                pool: p.clone(),
                                count: r.count,
                                same_switch: r.same_switch,
                            }
                        })
                    })
                    .collect()
            },
            physnets: c
                .networks
                .iter()
                .filter_map(|a| nets.iter().find(|n| n.id == a.network))
                .filter(|n| n.scope == crate::network::NetworkScope::Cluster)
                .filter_map(|n| n.physnet.clone())
                .collect(),
            vhost_user_on_cluster: c
                .networks
                .iter()
                .filter_map(|a| nets.iter().find(|n| n.id == a.network))
                .any(|n| {
                    n.scope == crate::network::NetworkScope::Cluster
                        && n.port_type == glidex_ovs::vm_port::VmPortKind::VhostUser
                }),
            ovn_northd: c
                .networks
                .iter()
                .filter_map(|a| nets.iter().find(|n| n.id == a.network))
                .any(|n| n.scope == crate::network::NetworkScope::Cluster)
                .then(|| crate::node::cluster_northd_ovn(&self.nodes().list().unwrap_or_default()))
                .flatten(),
            arch: self
                .vm_arch(c, disks)
                .map(|a| a.as_str().to_string())
                .unwrap_or_default(),
            elastic_vcpus: c.is_elastic(),
            dpu_nics: c
                .networks
                .iter()
                .enumerate()
                .filter_map(|(i, a)| {
                    let n = nets.iter().find(|n| n.id == a.network)?;
                    (n.scope == crate::network::NetworkScope::Cluster
                        && n.backend != crate::network::BackendPolicy::Host)
                        .then_some((i as u8, n.backend))
                })
                .collect(),
        }
    }

    /// For each unbound disk on a registered datastore, the nodes that can
    /// make it: on the datastore's nodes and reaching it now (spec/24-storage.md
    /// §5.2).
    fn disk_reach(&self, disks: &[Disk]) -> Vec<(String, Vec<String>)> {
        disks
            .iter()
            .filter(|d| d.node.is_none() && d.datastore != crate::datastore::LOCAL)
            .map(|d| self.datastore_reach(&d.datastore))
            .collect()
    }

    /// Datastore `id`'s name, and the nodes that reach it.
    fn datastore_reach(&self, id: &str) -> (String, Vec<String>) {
        use crate::datastore::record;
        let db = self.store.database();
        match record::find(&db, id).ok().flatten() {
            Some(ds) => {
                let nodes = record::rows(&db, &ds.id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|(n, r)| r.reachable && ds.on_node(n))
                    .map(|(n, _)| n)
                    .collect();
                (ds.name, nodes)
            }
            None => (id.to_string(), Vec::new()),
        }
    }

    /// A VM's architecture (spec/14-clustering.md §9.2.1): that of the image a
    /// disk of it comes from, else of its firmware or kernel image; `None`
    /// for one with neither (host-path kernel boot).
    pub(crate) fn vm_arch(
        &self,
        c: &VmConfig,
        disks: &[Disk],
    ) -> Option<crate::images::catalog::Arch> {
        let from_disk = disks.iter().find_map(|d| match &d.origin {
            crate::images::DiskOrigin::Image { image_id, .. } => {
                self.images.get_image(image_id).ok().map(|i| i.arch)
            }
            _ => None,
        });
        from_disk.or_else(|| {
            c.firmware_image
                .as_deref()
                .or(c.kernel_image.as_deref())
                .and_then(|f| self.images.get_image(f).ok())
                .map(|i| i.arch)
        })
    }

    /// Whether this host has any VM, disk, network or credential record.
    pub async fn has_resources(&self) -> bool {
        !self.vms.read().await.is_empty()
            || !self.images.list_disks().is_empty()
            || self
                .networks
                .list()
                .map(|n| n.iter().any(|n| !Self::is_stock_default(n)))
                .unwrap_or(false)
            || self
                .credentials
                .list(None)
                .map(|c| !c.is_empty())
                .unwrap_or(false)
    }

    /// The `default` NAT network older versions made for a host at first
    /// start (glidex no longer creates one): not something a join would
    /// abandon.
    fn is_stock_default(n: &Network) -> bool {
        n.name == network::DEFAULT_NETWORK
            && n.bridge == network::DEFAULT_BRIDGE
            && n.scope == network::NetworkScope::Node
            && n.project.is_none()
    }

    /// Before a plain join: take down the stock `default` network (its bridge
    /// and NAT on the host), which the cluster's records would otherwise leave
    /// behind as an orphan. No VM can use it: `has_resources` said none exist.
    pub async fn drop_stock_default_network(&self) -> Result<(), VmManagerError> {
        if let Some(n) = self
            .networks
            .list()?
            .into_iter()
            .find(Self::is_stock_default)
        {
            self.delete_network(&n.id).await?;
        }
        Ok(())
    }

    /// Whether datastores may be written: on a standalone host, or once
    /// every server of the cluster supports them (spec/14-clustering.md §6.6).
    /// Whether every server purges a deleted disk's storage when asked
    /// (spec/24-storage.md S46).
    pub fn disk_purge_supported(&self) -> bool {
        match self.cluster() {
            None => true,
            Some(c) => c.feature_level() >= crate::images::DISK_PURGE_FEATURE_LEVEL,
        }
    }

    /// Whether every node keeps a disk's `left_behind` when it writes the
    /// disk (spec/24-storage.md S54): agents too, not only the servers the
    /// cluster's feature level counts.
    pub fn left_behind_supported(&self) -> bool {
        self.below_level(crate::images::LEFT_BEHIND_FEATURE_LEVEL)
            .is_none()
    }

    /// A node of the cluster, agents too, whose build is below feature
    /// level `level`, by name; `None` when there is none.
    pub(crate) fn below_level(&self, level: u32) -> Option<String> {
        let c = self.cluster()?;
        let Ok(nodes) = self.nodes().list() else {
            return Some("a node".into());
        };
        nodes
            .into_iter()
            .filter(|n| !n.status.phase.is_tombstone())
            .find(|n| n.status.features.feature_level < level)
            .map(|n| format!("node {}", n.spec.name))
            // A server this one can't tell about yet.
            .or_else(|| (c.feature_level() < level).then(|| "a server".into()))
    }

    /// Whether every server keeps checkpoints (spec/33-agent-sandboxes.md
    /// SB1; spec/14-clustering.md §6.6).
    pub fn checkpoints_supported(&self) -> bool {
        match self.cluster() {
            None => true,
            Some(c) => c.feature_level() >= crate::sandbox::checkpoint::CHECKPOINT_FEATURE_LEVEL,
        }
    }

    pub fn datastores_supported(&self) -> bool {
        match self.cluster() {
            None => true,
            Some(c) => c.feature_level() >= crate::datastore::record::DATASTORE_FEATURE_LEVEL,
        }
    }

    /// Whether long operations may be written: on a standalone host, or
    /// once every server of the cluster has the `operations` table and the
    /// runner's write origin (spec/34-operations.md D15).
    pub fn operations_supported(&self) -> bool {
        match self.cluster() {
            None => true,
            Some(c) => c.feature_level() >= crate::operations::OPERATIONS_FEATURE_LEVEL,
        }
    }

    /// Lets go of this node's `hyperstor-vhost` holds on disks of datastore
    /// `ds` whose VM is placed on another node (S26): left by a detach that
    /// failed, or by a VM placed elsewhere while it was stopped. Blocks.
    fn release_stale_holds(
        &self,
        driver: &crate::datastore::hyperstor::HyperstorDriver,
        ds: &str,
        me: &str,
    ) {
        use crate::datastore::hyperstor::{stale_here, volume_id};
        // Before the VMs are loaded every VM is unknown: keep every hold.
        let Some(disks) = self.hold_nodes(ds) else {
            return;
        };
        // A migration's target standing by isn't a hold (spec/32 §7).
        let Ok(attached) = driver.held_volumes() else {
            return;
        };
        if attached.is_empty() {
            return;
        }
        // The volume of a move that didn't happen, should its mover have
        // failed to let go of it (§8.6): it is to be removed, and can't be
        // while it is held.
        let dropped = self
            .images
            .list_disks()
            .into_iter()
            .filter(|d| {
                d.left_behind
                    .iter()
                    .any(|l| l.datastore == ds && l.purge && !d.lives_at(l))
            })
            .map(|d| volume_id(&d))
            .filter(|v| attached.contains(v));
        for v in stale_here(&attached, &disks, me).into_iter().chain(dropped) {
            match driver.detach_volume(&v) {
                Ok(()) => {
                    tracing::info!(volume = %v, "let go of a hold nothing here needs (S26)")
                }
                Err(e) => tracing::warn!(volume = %v, "letting go of a stale hold: {}", e),
            }
        }
    }

    /// Datastore `ds`'s disks, each as its volume and the node its VM is
    /// placed on: `None` for a disk attached to no VM, to a VM not known
    /// here, to one placed nowhere (a VM starting is, S26), or to one
    /// migrating. `None` in
    /// all until `initialize` has loaded the VMs.
    pub(crate) fn hold_nodes(&self, ds: &str) -> Option<Vec<(String, Option<String>)>> {
        use crate::datastore::hyperstor::volume_id;
        if !self.vms_loaded.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let vms = self.vms.blocking_read();
        Some(
            self.images
                .list_disks()
                .into_iter()
                .filter(|d| d.datastore == ds)
                .map(|d| {
                    // A migrating VM's disks are held on its node, then
                    // on the target before the commit: neither is stale
                    // (spec/32-live-migration.md §4).
                    let node = d
                        .attached_to
                        .as_ref()
                        .and_then(|vm| vms.get(vm))
                        .filter(|vm| vm.status.migrating().is_none())
                        .and_then(|vm| vm.status.placement.as_ref())
                        .map(|p| p.node.clone());
                    (volume_id(&d), node)
                })
                .collect(),
        )
    }

    /// Look at every datastore this node is on and say what it finds
    /// (`datastore_nodes`, spec/24-storage.md §4.1); drop its rows about the
    /// ones it is no longer on. Writes only what changed. Blocks.
    pub fn probe_datastores(&self) {
        use crate::datastore::{probe, record};
        if !self.datastores_supported() {
            return;
        }
        // The leader keeps hyperstor's certificates renewed (S20) and its
        // addresses current (S35), and removes image volumes left behind
        // (S24). A round that finds another one at it leaves it.
        let upkeep = match self.hyperstor_upkeep.try_lock() {
            Ok(g) => Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        if upkeep.is_some() {
            self.renew_hyperstor_identities();
            self.refresh_hyperstor_addresses();
            self.collect_hyperstor_image_volumes();
        }
        drop(upkeep);
        let db = self.store.database();
        let me = self.local_node_id();
        let Ok(all) = record::list(&db) else { return };
        let root = record::root();
        let now = crate::tenancy::now();
        let cluster = self
            .cluster()
            .map(|c| c.identity.cluster_id.clone())
            .unwrap_or_default();
        let ready: Vec<String> = match self.cluster() {
            None => vec![me.clone()],
            Some(_) => self
                .nodes()
                .list()
                .unwrap_or_default()
                .into_iter()
                .filter(|n| {
                    !n.status.phase.is_tombstone()
                        && n.status.ready == crate::models::Tristate::True
                })
                .map(|n| n.meta.id)
                .collect(),
        };
        // The leader drops rows no member writes any more (spec/24-storage.md
        // §4.1): they made a datastore count, and add up, nodes it hasn't.
        let members: std::collections::HashSet<String> = match self.cluster() {
            Some(c) if c.is_leader() => self
                .nodes()
                .list()
                .unwrap_or_default()
                .into_iter()
                .filter(|n| !n.status.phase.is_tombstone())
                .map(|n| n.meta.id)
                .collect(),
            _ => Default::default(),
        };
        for ds in all {
            let rows = record::rows(&db, &ds.id).unwrap_or_default();
            for node in record::stale_row_nodes(&rows, &members) {
                tracing::info!(datastore = %ds.name, node, "dropping the row of a node not in the cluster");
                let _ = record::put_row(&db, &ds.id, node, None);
            }
            let old = rows.get(&me).cloned();
            // One node claims a new shared directory: the first of its ready
            // nodes, and only while none reaches it (probe::claim).
            let may_claim = !rows.values().any(|r| r.reachable)
                && ready
                    .iter()
                    .filter(|n| ds.on_node(n))
                    .min()
                    .is_some_and(|n| *n == me);
            let new = if ds.is_builtin() {
                // `local` is the disk directory, wherever it is.
                probe::probe_dir(&self.images.settings.disk_dir, now)
            } else if let (true, record::DriverSpec::Lvm { thin_pool, .. }) =
                (ds.on_node(&me), &ds.driver)
            {
                crate::datastore::lvm::probe(
                    ds.path_for(&me),
                    thin_pool,
                    &crate::datastore::lvm::socket_path(),
                    now,
                )
            } else if let (true, record::DriverSpec::Hyperstor { map, .. }) =
                (ds.on_node(&me), &ds.driver)
            {
                let driver = self
                    .images
                    .hyperstor_driver(&ds)
                    .expect("a hyperstor datastore");
                let row = crate::datastore::hyperstor::probe(&driver, &ds.name, map, now);
                if row.reachable {
                    self.release_stale_holds(&driver, &ds.id, &me);
                }
                row
            } else if ds.on_node(&me) {
                probe::probe(&ds, &me, &cluster, may_claim, &root, now)
            } else {
                if old.is_some() {
                    let _ = record::put_row(&db, &ds.id, &me, None);
                }
                continue;
            };
            if probe::worth_writing(old.as_ref(), &new)
                && let Err(e) = record::put_row(&db, &ds.id, &me, Some(&new))
            {
                tracing::warn!(datastore = %ds.name, "recording what this node finds: {}", e);
            }
        }
    }

    /// Set this host's web UI address (spec/28-host-page.md W3); `true` when
    /// it changed, and the node record should be refreshed.
    pub fn set_ui_url(&self, url: Option<String>) -> bool {
        if **self.ui_url.load() == url {
            return false;
        }
        self.ui_url.store(Arc::new(url));
        true
    }

    /// This host's web UI address as it would publish it (W3).
    pub fn ui_url(&self) -> Option<String> {
        (**self.ui_url.load()).clone()
    }

    /// Set the pins of the API certificate served and of a renewed one
    /// held (D90); `true` when they changed, and the node record should be
    /// refreshed.
    pub fn set_api_pins(&self, serving: Option<String>, pending: Option<String>) -> bool {
        let new = (serving, pending);
        if **self.api_pins.load() == new {
            return false;
        }
        self.api_pins.store(Arc::new(new));
        true
    }

    /// `(serving, pending)`, as `set_api_pins` left them.
    pub fn api_pins(&self) -> (Option<String>, Option<String>) {
        (**self.api_pins.load()).clone()
    }

    /// Whether this host is a cluster agent.
    pub fn is_agent(&self) -> bool {
        self.cluster().is_some_and(|c| c.node.is_none())
    }

    /// Refresh this node's own record with what the host has now. Writes
    /// nothing when nothing changed.
    /// The node's DPU as netd sees it (spec/31-dpu.md §12.3): `Some(empty)`
    /// when netd has none (`dpu.json` missing), `None` when netd didn't
    /// answer (or predates DPUs), so the last report stands.
    fn probe_dpus(&self) -> Option<Vec<crate::node::DpuStatus>> {
        probe_dpus(&self.netd)
    }

    pub fn report_self(&self) -> Result<(), VmManagerError> {
        let reserved = {
            let c = &self.reserved.load();
            crate::node::Resources {
                cpus: c.cpus,
                memory_mib: c.memory_mib,
                hugepages: Default::default(),
            }
        };
        let mut probe = crate::node::SelfProbe::detect(&reserved);
        let stored = self.nodes.get(&self.local_node_id()).ok().flatten();
        // Agents publish no UI address: browsers go to a server (W5). Before
        // the API sets one (startup reports first), the published one stands:
        // reporting none would clear it, and a restart would write it twice.
        if !self.is_agent() {
            probe.ui_url = self
                .ui_url()
                .or_else(|| stored.as_ref().and_then(|n| n.status.ui_url.clone()));
        }
        (probe.api_pin, probe.api_pin_pending) = self.api_pins();
        // Unrecorded image files (spec/14-clustering.md §9.2.3): deleted when
        // asked (once per request), the rest reported.
        if let Some(before) = stored.and_then(|n| n.spec.drop_spare_files_before) {
            self.images.drop_spare_files(before);
        }
        probe.features.spare_image_files = self.images.spare_files();
        probe.features.physnets = self.ovn.load().bridge_mappings.clone();
        probe.features.feature_level = crate::node::FEATURE_LEVEL;
        // Whether OVS runs DPDK here: what `auto` picks br-int's datapath by.
        if let (_, Ok(caps)) = self.netd.probe() {
            probe.features.dpdk = caps
                .get("dpdk_initialized")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // OVS-DPDK's hugepages are not the VMs' (spec/22-host-topology.md
            // §8a.2): DPDK takes them in the default page size.
            if let (true, Some(mem)) = (
                probe.features.dpdk,
                caps.get("dpdk_socket_mem").and_then(|v| v.as_str()),
            ) {
                let kib = match probe.features.hugepage_kib {
                    0 => 2048,
                    k => k,
                };
                let taken = crate::node::dpdk_pages(mem, kib);
                if let Some(n) = probe.allocatable.hugepages.get_mut(&kib.to_string()) {
                    *n = n.saturating_sub(taken);
                }
                if let Some(t) = probe.topology.as_mut() {
                    t.deduct_dpdk(mem, kib);
                }
            }
            // OVS-DPDK's polling and housekeeping CPUs are not the VMs'.
            if let Some(t) = probe.topology.as_mut() {
                for (key, why) in [
                    ("dpdk_pmd_cpu_mask", "pmd"),
                    ("dpdk_lcore_mask", "dpdk_lcore"),
                ] {
                    if let Some(mask) = caps.get(key).and_then(|v| v.as_str()) {
                        t.reserve(crate::topology::cpus_of_mask(mask), why);
                    }
                }
            }
        }
        if let (Some(t), Some(list)) = (probe.topology.as_mut(), &self.reserved.load().cpu_list) {
            t.reserve(glidex_ovs::tuning::parse_cpu_list(list), "config");
            t.reserved_by_config = true;
        }
        if probe.features.pylond
            && let Some(t) = probe.topology.as_mut()
        {
            t.reserve_pylon_cores();
        }
        // The devices a VM could be given, with their readiness, for pools
        // (spec/22-host-topology.md §9).
        // Each read also keeps the pools' devices at D0 that should be
        // (§5.3a): a rebind or a reboot loses the settings.
        if let Some(t) = probe.topology.as_mut() {
            let read = || {
                crate::topology::read_tree(t.clone(), self.dpdk_uplink_bdfs(), |g| {
                    self.held_groups(g)
                })
            };
            let mut tree = read();
            if self.keep_devices_on(&tree) {
                tree = read();
            }
            // A clear a launch or an exit missed is put right here (H34).
            match self.vms.try_read() {
                Ok(vms) => {
                    let held = self.held_here(&vms);
                    drop(vms);
                    self.set_switch_p2p(&tree, &held);
                }
                Err(_) => tracing::debug!("switch-local P2P left for the next report"),
            }
            t.devices = tree.summary_devices();
            let file = self.pci_file.load();
            for d in &mut t.devices {
                d.excluded = file.excludes(d);
            }
        }
        probe.dpus = self.probe_dpus();
        // The address each migrated uplink carries on its bridge.
        if let Ok(ups) = self
            .netd
            .call::<Vec<glidex_netd::proto::UplinkResult>>(Op::ListUplinks)
        {
            for u in ups
                .iter()
                .filter(|u| u.record.boot_rollback.is_none() && u.record.pending.is_none())
            {
                let Some(snap) = &u.record.snapshot else {
                    continue;
                };
                if let Some(a) = snap.addresses.iter().find(|a| {
                    a.split('/')
                        .next()
                        .is_some_and(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok())
                }) {
                    probe.features.bridge_addrs.insert(
                        u.record.spec.bridge.clone(),
                        crate::node::BridgeAddr {
                            address: a.clone(),
                            gateway: snap.default_gateway().map(String::from),
                        },
                    );
                }
            }
            probe.uplinks = Some(ups);
        }
        self.nodes
            .report_self(&self.local_node_id(), probe, self.cluster().is_none())
            .map(|_| ())
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))
    }

    /// Every network record.
    pub fn networks_list(&self) -> Vec<Network> {
        self.networks.list().unwrap_or_default()
    }

    /// The image and disk records and files of this host.
    pub fn images(&self) -> &Arc<ImageManager> {
        &self.images
    }

    /// This host's node id: its cluster identity, else the standalone `local`.
    pub fn local_node_id(&self) -> String {
        match self.cluster() {
            Some(c) => c.identity.node_id.clone(),
            None => crate::authz::node_id(),
        }
    }

    /// Whether `vm` runs here. A VM without a placement is this host's (a
    /// record from before nodes).
    /// The node API address of the node `vm` runs on, if that is not this one.
    pub fn remote_node_addr(&self, vm: &Vm) -> Option<crate::cluster::net::Target> {
        if self.is_local(vm) {
            return None;
        }
        let node = vm.status.placement.as_ref()?.node.clone();
        self.nodes
            .get(&node)
            .ok()
            .flatten()
            .and_then(|n| n.status.advertise)
            .map(|a| crate::cluster::net::Target::node(node, a))
    }

    pub(crate) fn is_local(&self, vm: &Vm) -> bool {
        match &vm.status.placement {
            Some(p) => p.node == self.local_node_id(),
            // A record from before nodes is this host's; in a cluster a VM
            // without a placement is nobody's until the scheduler places it.
            None => self.cluster().is_none(),
        }
    }

    /// The id of a live node named by id or name.
    pub(crate) fn resolve_node(&self, want: &str) -> Result<String, VmManagerError> {
        let nodes = self
            .nodes
            .list()
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
        nodes
            .iter()
            .find(|n| (n.meta.id == want || n.spec.name == want) && !n.status.phase.is_tombstone())
            .map(|n| n.meta.id.clone())
            .ok_or_else(|| invalid(format!("no node {want}")))
    }

    /// Whether this node owns `disk`'s file: bound here, or (standalone) unbound.
    pub(crate) fn is_local_disk(&self, disk: &Disk) -> bool {
        // A shared disk is bound to no node: its worker acts on it (S6).
        if disk.node.is_none() && self.images.is_shared(disk) {
            return match &disk.worker {
                Some(w) => *w == self.local_node_id(),
                None => self.cluster().is_none(),
            };
        }
        match &disk.node {
            Some(n) => *n == self.local_node_id(),
            None => self.cluster().is_none(),
        }
    }

    /// An agent's link to the servers, once it has one.
    pub fn node_link(&self) -> Option<&Arc<crate::cluster::agent::NodeLink>> {
        self.node_link.get()
    }

    pub fn db_path(&self) -> &std::path::Path {
        &self.db_path
    }

    /// This host's cluster membership, if it is in a cluster.
    pub fn cluster(&self) -> Option<Arc<crate::cluster::Cluster>> {
        self.cluster.load_full()
    }

    /// Record the API router, so a cluster started now or later can serve
    /// forwarded requests with it.
    pub fn set_api_router(&self, router: axum::Router) {
        if let Some(c) = self.cluster() {
            c.set_api(router.clone());
        }
        let _ = self.api_router.set(router);
    }

    /// Record the API's app, so a cluster's leader can answer the metadata
    /// questions of its nodes (spec/29-workload-identity.md §15).
    pub fn set_api_app(&self, app: Arc<crate::api::App>) {
        if let Some(c) = self.cluster() {
            c.set_app(app.clone());
        }
        let _ = self.api_app.set(app);
    }

    /// Record the secrets key's holder, for a cluster to send to and
    /// receive from other servers (spec/19-tenancy.md §13).
    /// The holder of the secrets key, once the API's auth service exists.
    pub(crate) fn secrets_key(&self) -> Option<Arc<dyn crate::cluster::runtime::SecretsKey>> {
        self.secrets_key.get().cloned()
    }

    pub fn set_secrets_key(&self, s: Arc<dyn crate::cluster::runtime::SecretsKey>) {
        if let Some(c) = self.cluster() {
            c.set_secrets(s.clone());
        }
        self.images.set_secrets(s.clone());
        let _ = self.secrets_key.set(s);
    }

    /// Hand `cluster` the secrets key's holder before it joins, so the CA
    /// push that ends a server join can install the key.
    pub(crate) fn lend_secrets_key(&self, cluster: &crate::cluster::Cluster) {
        if let Some(s) = self.secrets_key.get() {
            cluster.set_secrets(s.clone());
        }
    }

    /// Take part in `cluster`: keep the in-memory VM cache in step with what
    /// the log applies, and give the cluster the API for forwarded requests.
    pub fn attach_cluster(&self, cluster: Arc<crate::cluster::Cluster>) {
        if let Some(r) = self.api_router.get() {
            cluster.set_api(r.clone());
        }
        if let Some(a) = self.api_app.get() {
            cluster.set_app(a.clone());
        }
        if let Some(s) = self.secrets_key.get() {
            cluster.set_secrets(s.clone());
        }
        let _ = cluster.handlers.set(Arc::new(HandlersOf(self.me.clone())));
        if cluster.identity.role == crate::node::NodeRole::Agent {
            // An agent runs the node role only, from a cache of the store.
            self.set_roles(crate::node::Roles {
                node: true,
                server: false,
            });
            let link = crate::cluster::agent::NodeLink::start(
                cluster.clone(),
                self.database(),
                cluster.identity.seeds.clone(),
            );
            let _ = self.node_link.set(link);
        }
        self.images.set_node_id(&cluster.identity.node_id);
        self.cluster.store(Some(cluster));
        // The meter now samples into a node-local ledger and ships it.
        self.restart_metering();
        let me = self.arc();
        tokio::spawn(async move { me.cache_sync().await });
    }

    /// Stop this host's cluster runtime and forget it (a rejoin starts a new one).
    ///
    /// A server's Raft log stays open until every holder of its Raft member
    /// lets go. This waits for them, so a runtime started next can open the
    /// same files, and returns an error if one still holds it after
    /// `DETACH_WAIT` rather than leave the next open to fail (glidex#631).
    /// Other holders of the runtime (an agent's link) are waited for as
    /// long, but don't hold any file.
    ///
    /// The member going isn't enough: openraft's shutdown joins its core
    /// task only, and its other tasks, or a read or write of the log still
    /// running, hold the file a little longer (glidex#657). So this then
    /// waits for the file itself to close.
    pub async fn detach_cluster(&self) -> Result<(), String> {
        const DETACH_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
        let Some(c) = self.cluster.swap(None) else {
            return Ok(());
        };
        self.images.set_node_id(&crate::authz::node_id());
        c.stop().await;
        let runtime = Arc::downgrade(&c);
        let member = c.node.as_ref().map(Arc::downgrade);
        let log = c.node.as_ref().map(|n| n.dir.join("log.redb"));
        drop(c);
        let member_held = || member.as_ref().is_some_and(|n| n.strong_count() > 0);
        let until = std::time::Instant::now() + DETACH_WAIT;
        while (member_held() || runtime.strong_count() > 0) && std::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let mut held = member_held();
        if let (false, Some(log)) = (held, log) {
            // Its own wait: the one above may have used all of its time on
            // a holder that keeps no file.
            let until = std::time::Instant::now() + DETACH_WAIT;
            held = crate::cluster::raft::log_is_open(&log).await;
            while held && std::time::Instant::now() < until {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                held = crate::cluster::raft::log_is_open(&log).await;
            }
        }
        if held {
            tracing::error!(
                runtime = runtime.strong_count(),
                member = member_held(),
                "the old cluster runtime's Raft log is still held"
            );
            return Err(format!(
                "the old cluster runtime still holds its Raft log after {}s; restart the control plane and try again",
                DETACH_WAIT.as_secs()
            ));
        }
        Ok(())
    }

    /// Keep `vms` equal to the `vms` table as entries are applied (a
    /// follower's cache changes when the leader's write reaches it).
    async fn cache_sync(self: Arc<Self>) {
        let mut rx = self.store.database().subscribe();
        // What was applied before this subscribed went unheard: a joining
        // server's snapshot can be installed while it joins, before the
        // runtime is attached. Read it all once, as after a re-list.
        self.apply_ovn_settings();
        self.apply_pci_settings();
        self.reload_vms().await;
        loop {
            match rx.recv().await {
                // A cache re-list replaces everything: no keys to say which.
                Ok(a) if a.keys.is_empty() => {
                    self.apply_ovn_settings();
                    self.apply_pci_settings();
                    self.reload_vms().await
                }
                // One write set may hold several tables (a VM is created with
                // its root disk): images and disks first, so the VM
                // controller finds the disk the VM waits for.
                Ok(a) => {
                    for table in [crate::store::TableId::Images, crate::store::TableId::Disks] {
                        if a.tables.contains(&table) {
                            let keys: Vec<String> = a
                                .keys
                                .iter()
                                .filter(|(t, _)| *t == table)
                                .filter_map(|(_, k)| String::from_utf8(k.clone()).ok())
                                .collect();
                            self.images.sync_keys(table, &keys);
                            // What arrived from elsewhere (the leader, a node's
                            // cache) is this node's controllers' work too: an
                            // image to copy here, a disk to make here, and the
                            // VM waiting for that disk.
                            for k in &keys {
                                match table {
                                    crate::store::TableId::Images => self
                                        .queue
                                        .add(crate::controller::queue::Key::Image(k.clone())),
                                    _ => {
                                        self.queue
                                            .add(crate::controller::queue::Key::Disk(k.clone()));
                                        if let Some(vm) =
                                            self.images.get_disk(k).ok().and_then(|d| d.attached_to)
                                        {
                                            self.queue.add(crate::controller::queue::Key::Vm(vm));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // This node's own record changed (a request to delete its
                    // unrecorded image files, spec/14-clustering.md §9.2.3):
                    // report now rather than at the next interval.
                    let me = self.local_node_id();
                    if a.keys.iter().any(|(t, k)| {
                        *t == crate::store::TableId::Nodes && k.as_slice() == me.as_bytes()
                    }) {
                        let m = self.clone();
                        tokio::task::spawn_blocking(move || {
                            let wanted = m
                                .nodes
                                .get(&m.local_node_id())
                                .ok()
                                .flatten()
                                .and_then(|n| n.spec.drop_spare_files_before);
                            if wanted.is_some_and(|w| m.images.spare_drop_pending(w)) {
                                let _ = m.report_self();
                            }
                        });
                    }
                    // A datastore added or changed: look at it now rather
                    // than at the next minute.
                    // Or another node's view changed (it claimed a shared
                    // one, say): look again too. Rows are written only when
                    // they change, so this settles.
                    let me = self.local_node_id();
                    let others_rows = a.keys.iter().any(|(t, k)| {
                        *t == crate::store::TableId::DatastoreNodes
                            && !String::from_utf8_lossy(k).ends_with(&format!("/{me}"))
                    });
                    if a.tables.contains(&crate::store::TableId::Datastores) || others_rows {
                        let m = self.clone();
                        tokio::task::spawn_blocking(move || m.probe_datastores());
                    }
                    // A copy of an image becoming ready on some node: nodes
                    // waiting to fetch it can go now.
                    for (_, k) in a
                        .keys
                        .iter()
                        .filter(|(t, _)| *t == crate::store::TableId::ImageCaches)
                    {
                        if let Some(image) = String::from_utf8_lossy(k).split('/').next() {
                            self.queue
                                .add(crate::controller::queue::Key::Image(image.to_string()));
                        }
                    }
                    // A checkpoint asked for or asked to go: its node's
                    // controller takes it from there (spec/33 §5.1).
                    for (_, k) in a
                        .keys
                        .iter()
                        .filter(|(t, _)| *t == crate::store::TableId::Checkpoints)
                    {
                        self.queue.add(crate::controller::queue::Key::Checkpoint(
                            String::from_utf8_lossy(k).into_owned(),
                        ));
                    }
                    if a.tables.contains(&crate::store::TableId::Images)
                        || a.tables.contains(&crate::store::TableId::Disks)
                    {
                        self.notify_changed();
                    }
                    if a.keys
                        .iter()
                        .any(|(t, k)| crate::ovn_settings::is_key(*t, k))
                    {
                        self.apply_ovn_settings();
                    }
                    // The images' home changed: every image's copies there
                    // are made, or let go (spec/36-image-service.md §7).
                    if a.keys
                        .iter()
                        .any(|(t, k)| crate::image_settings::is_key(*t, k))
                    {
                        for i in self.images.list_images() {
                            self.queue.add(crate::controller::queue::Key::Image(i.id));
                        }
                    }
                    if a.keys
                        .iter()
                        .any(|(t, k)| crate::pci_settings::is_key(*t, k))
                    {
                        self.apply_pci_settings();
                    } else if a.tables.contains(&crate::store::TableId::Nodes) {
                        self.refresh_pools();
                    }
                    if a.tables.contains(&crate::store::TableId::Vms) {
                        let keys: Vec<String> = a
                            .keys
                            .iter()
                            .filter(|(t, _)| *t == crate::store::TableId::Vms)
                            .filter_map(|(_, k)| String::from_utf8(k.clone()).ok())
                            .collect();
                        self.refresh_vms(&keys).await;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    self.apply_ovn_settings();
                    self.apply_pci_settings();
                    self.reload_vms().await
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    /// Bring the cached records of `ids` to the store's: a writer that
    /// answers an API call calls it, so a read after the answer sees the
    /// write without waiting for the store's notification.
    pub(crate) async fn refresh_vms(&self, ids: &[String]) {
        // Read under the lock: a table read from before a write that holds
        // it would put that write's old record back.
        let mut vms = self.vms.write().await;
        let Ok(all) = self.store.load_all() else {
            return;
        };
        for id in ids {
            match all.iter().find(|v| &v.id == id) {
                Some(v) => {
                    if vms.get(id) != Some(v) {
                        vms.insert(id.clone(), v.clone());
                        self.queue
                            .add(crate::controller::queue::Key::Vm(id.clone()));
                    }
                }
                None => {
                    vms.remove(id);
                }
            }
        }
        drop(vms);
        self.notify_changed();
    }

    /// Replace the cache with the table's contents (after a snapshot, or a
    /// missed notification).
    pub async fn reload_vms(&self) {
        let mut vms = self.vms.write().await;
        let Ok(all) = self.store.load_all() else {
            return;
        };
        *vms = all.into_iter().map(|v| (v.id.clone(), v)).collect();
        drop(vms);
        self.images.reload_all();
        self.notify_changed();
    }

    /// Bring the store to the current schema (what `initialize` does first),
    /// for operations that need it before the controllers run.
    pub fn migrate_schema(&self) -> Result<(), VmManagerError> {
        self.store.migrate(self.settings().on_host_boot)?;
        Ok(())
    }

    /// Long operations (spec/34-operations.md).
    pub fn operations(&self) -> &Arc<crate::operations::Operations> {
        &self.operations
    }

    /// The nodes of the cluster; a standalone host has one, `local`.
    pub fn nodes(&self) -> &crate::node::NodeStore {
        &self.nodes
    }

    /// Which halves of the control plane this process runs (D4).
    pub fn roles(&self) -> crate::node::Roles {
        *self.roles.lock().unwrap()
    }

    pub fn set_roles(&self, roles: crate::node::Roles) {
        *self.roles.lock().unwrap() = roles;
    }

    pub fn settings(&self) -> Arc<Settings> {
        self.settings.load_full()
    }

    pub fn runner(&self) -> Arc<Runner> {
        self.runner.load_full()
    }

    pub(crate) fn arc(&self) -> Arc<VmManager> {
        self.me.upgrade().expect("VmManager is alive")
    }

    /// As [`open`](Self::open), at the default database path.
    pub async fn open_default(cfg: &crate::config::Config) -> Result<Arc<Self>, VmManagerError> {
        Self::open(Self::default_db_path(), Netd::from_env(), cfg).await
    }

    pub fn default_db_path_pub() -> PathBuf {
        Self::default_db_path()
    }

    /// Get the default database path (~/.glidex/glidex.db)
    fn default_db_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".glidex")
            .join("glidex.db")
    }

    /// Load the store (migrating it, §6.6), adopt running instances
    /// (§9.4 steps 1-4). [`Self::start_controllers`] then starts the loops.
    pub async fn initialize(&self) -> Result<(), VmManagerError> {
        // In a cluster only the leader writes, and a follower finds all of
        // this already done in the replicated data.
        let writable = self.store.database().can_write();
        if writable {
            let migrated = self.store.migrate(self.settings().on_host_boot)?;
            if migrated > 0 {
                tracing::info!(
                    count = migrated,
                    "migrated VM records to the desired-state schema"
                );
            }
        }
        // Every node says what it has (capacity, devices, hypervisors).
        if let Err(e) = self.report_self() {
            tracing::warn!("could not report this node: {}", e);
        }
        let persisted = self.store.load_all()?;
        // A copy on another node, or in the images' home, is where the file
        // is, not a missing one.
        let clustered = self.cluster().is_some();
        self.images
            .initialize(|img| clustered && self.held_elsewhere(&img.id));
        {
            let default_project = self.projects.default_project_id();
            let mut vms = self.vms.write().await;
            for mut vm in persisted {
                if vm.project.is_empty() && writable {
                    vm.project = default_project.clone();
                    self.store.save(&vm)?;
                }
                vms.insert(vm.id.clone(), vm);
            }
        }
        self.vms_loaded
            .store(true, std::sync::atomic::Ordering::Release);
        if writable {
            self.adopt_into_default_project()?;
        }
        self.adopt_instances().await;
        Ok(())
    }

    // ---- cache and writes ------------------------------------------------

    pub(crate) async fn vm(&self, id: &str) -> Option<Vm> {
        self.vms.read().await.get(id).cloned()
    }

    pub(crate) fn notify_changed(&self) {
        crate::store::ring(&self.changed);
    }

    /// Persist `vm` (with `events`) and update the cache. The caller holds
    /// the map's write lock (`vms`), and edited `vm` from the cached
    /// record: only what it changed is written onto the stored one (#769).
    pub(crate) fn put_locked(
        &self,
        vms: &mut HashMap<String, Vm>,
        vm: Vm,
        events: Vec<Event>,
    ) -> Result<Vm, VmManagerError> {
        let key = event_key("vm", &vm.id);
        let vm = self
            .store
            .commit_vm(Commit {
                put_vm: Some(&vm),
                vm_read: vms.get(&vm.id),
                events: events.into_iter().map(|e| (key.clone(), e)).collect(),
                ..Default::default()
            })?
            .unwrap_or(vm);
        vms.insert(vm.id.clone(), vm.clone());
        self.notify_changed();
        Ok(vm)
    }

    /// A spec write: bump generation and resource version, persist with an
    /// event, queue the VM for its controller.
    pub(crate) fn spec_write(
        &self,
        vms: &mut HashMap<String, Vm>,
        mut vm: Vm,
        actor: &str,
        reason: &str,
        message: String,
    ) -> Result<Vm, VmManagerError> {
        vm.generation += 1;
        vm.resource_version += 1;
        let ev = Event::new(actor, EventKind::Normal, reason, message);
        let vm = self.put_locked(vms, vm, vec![ev])?;
        self.queue.add(Key::Vm(vm.id.clone()));
        Ok(vm)
    }

    /// The root disk `vm` made for itself, renamed for the VM's new name
    /// with create's rule (§7.7); `None` when the VM doesn't own it.
    fn renamed_root_disk(&self, vm: &Vm, name: &str) -> Result<Option<Disk>, VmManagerError> {
        let config = vm.config();
        let Some(id) = config.root_disk.as_ref().filter(|_| config.owns_root_disk) else {
            return Ok(None);
        };
        let mut disk = self.images.get_disk(id)?;
        let scope = self.tenant_scope(&vm.project);
        let taken = |n: &str| self.images.disk_name_taken_in(n, &scope, Some(&disk.id));
        let preferred = root_disk_name(name);
        let fallback = format!("{}-{}", preferred.trim_end_matches("-root"), &vm.id[..8]);
        let Some(new) = [preferred, fallback].into_iter().find(|n| !taken(n)) else {
            return Err(ImageError::AlreadyExists(format!(
                "the root disk's names for {name} are taken in the tenant"
            ))
            .into());
        };
        if new == disk.name {
            return Ok(None);
        }
        disk.name = new;
        Ok(Some(disk))
    }

    fn writable<'a>(
        vms: &'a HashMap<String, Vm>,
        id: &str,
        if_match: Option<u64>,
    ) -> Result<&'a Vm, VmManagerError> {
        let vm = vms
            .get(id)
            .ok_or_else(|| VmManagerError::VmNotFound(id.to_string()))?;
        if vm.deletion_requested_at.is_some() {
            return Err(VmManagerError::Deleting(vm.name.clone()));
        }
        if vm.status.migrating().is_some() {
            return Err(VmManagerError::migrating(vm));
        }
        if let Some(expected) = if_match
            && expected != vm.resource_version
        {
            return Err(VmManagerError::PreconditionFailed {
                expected,
                actual: vm.resource_version,
            });
        }
        Ok(vm)
    }

    // ---- create ----------------------------------------------------------

    #[allow(dead_code)] // used by the tests through the lib crate
    pub async fn create_vm(&self, name: String, config: VmConfig) -> Result<Vm, VmManagerError> {
        self.create_vm_with_disks(name, config, DiskSelection::default())
            .await
            .map(|(vm, _)| vm)
    }

    /// Create a VM in the default project, quotas not enforced (embedding
    /// and tests). The API uses [`Self::create_vm_with`].
    pub async fn create_vm_with_disks(
        &self,
        name: String,
        config: VmConfig,
        sel: DiskSelection,
    ) -> Result<(Vm, Vec<String>), VmManagerError> {
        let project = self.default_project_id();
        self.create_vm_with(
            &project,
            name,
            config,
            sel,
            VmOptions::default(),
            QuotaMode::MayExceed,
            "api",
        )
        .await
        .map(|(vm, w, _)| (vm, w))
    }

    pub async fn create_vm_in(
        &self,
        project: &str,
        name: String,
        config: VmConfig,
        sel: DiskSelection,
        quota: QuotaMode,
    ) -> Result<(Vm, Vec<String>, Vec<QuotaOverrun>), VmManagerError> {
        self.create_vm_with(
            project,
            name,
            config,
            sel,
            VmOptions::default(),
            quota,
            "api",
        )
        .await
    }

    /// Admission paths the VM's command line will carry (§8.2).
    fn check_paths(&self, config: &VmConfig) -> Result<(), VmManagerError> {
        let systemd = matches!(*self.runner(), Runner::Systemd(_));
        let mut paths: Vec<(&str, &str)> = vec![
            ("kernel_image_path", &config.kernel_image_path),
            ("rootfs_path", &config.rootfs_path),
        ];
        if let Some(p) = &config.initrd_path {
            paths.push(("initrd_path", p));
        }
        if let Some(p) = &config.firmware_path {
            paths.push(("firmware_path", p));
        }
        if let Some(p) = &config.cloud_init_path {
            paths.push(("cloud_init_path", p));
        }
        for d in &config.vfio_devices {
            paths.push(("vfio_devices", d));
        }
        for (field, p) in paths {
            check_command_line_path(field, p)?;
            // The VM unit has its own /tmp (PrivateTmp=, §13.1).
            if systemd && (p.starts_with("/tmp/") || p.starts_with("/var/tmp/")) {
                return Err(invalid(format!(
                    "{} {} is under /tmp, which VMs cannot see (they have a private /tmp); use another directory",
                    field, p
                )));
            }
        }
        Ok(())
    }

    /// `hugepage_size` is a hugepage size (`2M`, `1G`, `512M`…), goes with
    /// `hugepages`, and divides the VM's memory. Whether a node has pages of
    /// it is the scheduler's (or the start check's) to say.
    fn check_hugepages(config: &VmConfig) -> Result<(), VmManagerError> {
        let Some(size) = &config.hugepage_size else {
            return Ok(());
        };
        let kib = crate::models::hugepage_size_kib(size).ok_or_else(|| {
            invalid(format!(
                "hugepage_size {size}: give a power of two of 64K or more, such as 2M or 1G"
            ))
        })?;
        if !config.wants_hugepages() {
            return Err(invalid("hugepage_size needs hugepages"));
        }
        if !(config.mem_size_mib as u64).is_multiple_of((kib / 1024).max(1)) {
            return Err(invalid(format!(
                "mem_size_mib must be a multiple of {} MiB for {size} hugepages",
                kib / 1024
            )));
        }
        Ok(())
    }

    /// An elastic VM (`min_vcpus` < `max_vcpus`) can't be of, or run on,
    /// `arch` aarch64 (spec/30-pylon.md P25).
    fn check_vcpus_resizable(config: &VmConfig, arch: &str) -> Result<(), VmManagerError> {
        if !config.is_elastic() {
            return Ok(());
        }
        match crate::scheduler::vcpus_fixed_on(arch) {
            Some(_) => Err(invalid(
                "min_vcpus and max_vcpus need vCPU resize, which aarch64 VMs don't have: give neither",
            )),
            None => Ok(()),
        }
    }

    /// [`Self::check_vcpus_resizable`] for node `node`'s architecture.
    fn check_vcpus_resizable_on(
        &self,
        config: &VmConfig,
        node: &str,
    ) -> Result<(), VmManagerError> {
        let arch = self
            .nodes
            .get(node)
            .ok()
            .flatten()
            .map(|n| n.status.features.arch)
            .unwrap_or_default();
        Self::check_vcpus_resizable(config, &arch)
    }

    /// Check CPU sizing, elasticity bounds (spec/30-pylon.md §3.2) and weights.
    fn check_elasticity(config: &VmConfig) -> Result<(), VmManagerError> {
        if config.vcpu_count == 0 {
            return Err(invalid("vcpu_count must be greater than 0"));
        }
        let min = config.effective_min_vcpus();
        let max = config.effective_max_vcpus();
        let cur = config.vcpu_count;

        if min > cur || cur > max {
            return Err(invalid(format!(
                "invalid vcpu bounds: min_vcpus ({min}) <= vcpu_count ({cur}) <= max_vcpus ({max}) required"
            )));
        }

        if config.min_vcpus == Some(0) && config.hypervisor != HypervisorType::Pylon {
            return Err(invalid(
                "min_vcpus = 0 (scale-to-zero) requires the pylon hypervisor; cloudhypervisor and qemu require min_vcpus >= 1",
            ));
        }

        if config.hypervisor == HypervisorType::Pylon && max > 64 {
            return Err(invalid("max_vcpus on pylon cannot exceed 64"));
        }

        if let Some(w) = config.cpu_weight
            && !(1..=10000).contains(&w)
        {
            return Err(invalid("cpu_weight must be between 1 and 10000"));
        }

        if config.cpu_policy == crate::models::CpuPolicy::Dedicated && config.is_elastic() {
            return Err(invalid("dedicated cpu_policy cannot be elastic"));
        }

        Ok(())
    }

    fn check_options(opts: &VmOptions) -> Result<(), VmManagerError> {
        if opts
            .stop_grace_secs
            .is_some_and(|g| g > MAX_STOP_GRACE_SECS)
        {
            return Err(invalid(format!(
                "stop_grace_secs must be 0-{}",
                MAX_STOP_GRACE_SECS
            )));
        }
        Ok(())
    }

    /// Check a VM's NICs, and name each network by its id (a request may
    /// give a name, which resolves in the project's tenant).
    fn check_networks(
        &self,
        project: &str,
        networks: &mut [NetworkAttachment],
        nat_subnets: &BTreeMap<String, glidex_ovs::net::Ipv4Net>,
    ) -> Result<(), VmManagerError> {
        if networks.len() > glidex_ovs::names::MAX_NICS as usize {
            return Err(invalid(format!(
                "at most {} networks per VM",
                glidex_ovs::names::MAX_NICS
            )));
        }
        let tenant = self
            .projects
            .get(project)?
            .map(|p| p.tenant_id)
            .unwrap_or_else(|| crate::tenants::DEFAULT_TENANT.to_string());
        let mut seen = std::collections::HashSet::new();
        for att in networks {
            let found = match self.find_network(project, &att.network) {
                Ok(n) => Some(n),
                Err(VmManagerError::Network(NetError::NotFound(_))) => None,
                Err(e) => return Err(e),
            };
            if let Some(n) = &found {
                att.network = n.id.clone();
            }
            match found {
                None => return Err(invalid(format!("network not found: {}", att.network))),
                Some(n) if !n.usable_by(project, &tenant) => {
                    return Err(invalid(format!(
                        "network '{}' is not available to this project",
                        att.network
                    )));
                }
                Some(n) if n.deletion_requested_at.is_some() => {
                    return Err(invalid(format!(
                        "network '{}' is being deleted",
                        att.network
                    )));
                }
                // OVN sets a cluster port's port security
                // (spec/14-clustering.md §11.4); decision 19 lifts only
                // the host bridges' rules (spec/09-networking.md §9.1).
                Some(n)
                    if !att.port_security && n.scope == crate::network::NetworkScope::Cluster =>
                {
                    return Err(invalid(format!(
                        "port_security can be turned off only on a host's networks, not on cluster network '{}'",
                        att.network
                    )));
                }
                Some(n) if !att.allowed_addresses.is_empty() => {
                    let here = n.node.as_deref().is_none_or(|x| x == self.local_node_id());
                    let none = BTreeMap::new();
                    let subnets = if here { nat_subnets } else { &none };
                    Self::check_allowed_addresses(&n, &att.allowed_addresses, subnets)?;
                }
                Some(_) => {}
            }
            if let Some(mac) = &att.mac {
                glidex_ovs::names::validate_mac(mac).map_err(|e| invalid(e.to_string()))?;
                if !seen.insert(mac.to_ascii_lowercase()) {
                    return Err(invalid(format!("two NICs have MAC {mac}")));
                }
            }
            if let Some(q) = att.queue_pairs
                && !(1..=8).contains(&q)
            {
                return Err(invalid("queue_pairs must be 1-8"));
            }
        }
        Ok(())
    }

    /// A NIC's `allowed_addresses` (spec/09-networking.md decision 20): at
    /// most 16 addresses or prefixes, none overlapping; on a NAT network
    /// IPv4 only and, where this host's netd has the network
    /// (`nat_subnets`: bridge → subnet, of this host's networks), inside
    /// its subnet. netd checks the
    /// subnet again at attach, on whichever host the VM runs. Cluster
    /// networks refuse a list: OVN keeps their port security.
    fn check_allowed_addresses(
        n: &crate::network::Network,
        list: &[String],
        nat_subnets: &BTreeMap<String, glidex_ovs::net::Ipv4Net>,
    ) -> Result<(), VmManagerError> {
        let refused = |m: String| VmManagerError::Network(NetError::AddressRefused(m));
        if n.scope == crate::network::NetworkScope::Cluster {
            return Err(refused(format!(
                "allowed_addresses apply only to a host's networks, not to cluster network '{}'",
                n.name
            )));
        }
        let parsed =
            glidex_ovs::port_security::parse_allowed(list).map_err(|e| refused(e.to_string()))?;
        if n.mode == crate::network::NetworkMode::Nat {
            if let Some(a) = parsed.iter().find(|a| a.addr.is_ipv6()) {
                return Err(refused(format!(
                    "allowed address {a}: NAT network '{}' is IPv4 only",
                    n.name
                )));
            }
            if let Some(subnet) = nat_subnets.get(&n.bridge)
                && let Some(a) = parsed.iter().find(|a| !a.within(subnet))
            {
                return Err(refused(format!(
                    "allowed address {a} is outside network '{}' ({subnet})",
                    n.name
                )));
            }
        }
        Ok(())
    }

    /// No two VMs' `allowed_addresses` overlap on one network, and none
    /// covers the address another VM's NIC there has (decision 20).
    /// Checked under the VM write lock, as MACs are.
    fn refuse_overlapping_addresses(
        vms: &HashMap<String, Vm>,
        vm_id: &str,
        networks: &[NetworkAttachment],
    ) -> Result<(), VmManagerError> {
        use glidex_ovs::port_security::{AllowedAddress, parse_allowed};
        let refused = |m: String| VmManagerError::Network(NetError::AddressRefused(m));
        for att in networks.iter().filter(|a| !a.allowed_addresses.is_empty()) {
            let mine = parse_allowed(&att.allowed_addresses).map_err(|e| refused(e.to_string()))?;
            for v in vms.values().filter(|v| v.id != vm_id) {
                let theirs: Vec<AllowedAddress> = v
                    .config()
                    .networks
                    .iter()
                    .filter(|b| b.network == att.network)
                    .flat_map(|b| parse_allowed(&b.allowed_addresses).unwrap_or_default())
                    .collect();
                if let Some(a) = mine.iter().find(|a| theirs.iter().any(|b| a.overlaps(b))) {
                    return Err(refused(format!(
                        "allowed address {a} overlaps VM {}'s on network {}",
                        v.name, att.network
                    )));
                }
                if let Some((a, ip)) = v
                    .status
                    .nics
                    .iter()
                    .filter(|x| x.network == att.network)
                    .filter_map(|x| x.ipv4)
                    .find_map(|ip| mine.iter().find(|a| a.contains(ip.into())).map(|a| (a, ip)))
                {
                    return Err(refused(format!(
                        "allowed address {a} covers {ip}, VM {}'s address on network {}",
                        v.name, att.network
                    )));
                }
            }
        }
        Ok(())
    }

    /// The subnets of this host's NAT networks, by bridge, when `networks`
    /// gives any NIC `allowed_addresses` (else none: netd isn't asked).
    async fn nat_subnets_for(
        &self,
        networks: &[NetworkAttachment],
    ) -> BTreeMap<String, glidex_ovs::net::Ipv4Net> {
        if networks.iter().all(|a| a.allowed_addresses.is_empty()) {
            return BTreeMap::new();
        }
        let netd = self.netd.clone();
        tokio::task::spawn_blocking(move || netd.call::<Vec<NatInfo>>(Op::ListNat))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
            .into_iter()
            .map(|n| (n.state.bridge, n.state.subnet))
            .collect()
    }

    /// A VM other than `vm_id` with a NIC of `mac` on `network`, in its
    /// spec or on its running ports. `vms` holds every VM of the cluster.
    fn mac_holder<'a>(
        vms: &'a HashMap<String, Vm>,
        vm_id: &str,
        network: &str,
        mac: &str,
    ) -> Option<&'a Vm> {
        vms.values().find(|v| {
            v.id != vm_id
                && v.spec_nics()
                    .into_iter()
                    .chain(v.port_nics())
                    .any(|(_, n, m)| n == network && m.eq_ignore_ascii_case(mac))
        })
    }

    /// A NIC's MAC is unique on its network: refuse one another VM has
    /// there. Checked under the VM write lock, so two writes can't both
    /// take a MAC. A NIC `cur` (the VM as it is) already has is let be, so
    /// a VM recorded with a taken MAC before this check still saves.
    fn refuse_taken_macs(
        vms: &HashMap<String, Vm>,
        vm_id: &str,
        networks: &[NetworkAttachment],
        cur: Option<&Vm>,
    ) -> Result<(), VmManagerError> {
        let had = cur.map(|c| {
            c.spec_nics()
                .into_iter()
                .chain(c.port_nics())
                .collect::<Vec<_>>()
        });
        for att in networks {
            let Some(mac) = &att.mac else {
                return Err(NetError::Conflict(format!(
                    "no free MAC for a NIC on network {}: give one",
                    att.network
                ))
                .into());
            };
            let kept = had.as_ref().is_some_and(|h| {
                h.iter()
                    .any(|(_, n, m)| *n == att.network && m.eq_ignore_ascii_case(mac))
            });
            if !kept && Self::mac_holder(vms, vm_id, &att.network, mac).is_some() {
                return Err(NetError::Conflict(format!(
                    "MAC {mac} is in use on network {} by another VM's NIC",
                    att.network
                ))
                .into());
            }
        }
        Ok(())
    }

    fn check_credential(&self, project: &str, config: &VmConfig) -> Result<(), VmManagerError> {
        if let Some(username) = &config.credential {
            // A credential only takes effect through the generated seed.
            if !config.generates_seed() {
                return Err(invalid(
                    "credential requires the generated seed (firmware boot, or kernel boot of a managed kernel or root disk, without a custom cloud_init_path)",
                ));
            }
            match self.credentials.get(project, username) {
                Ok(_) => {}
                Err(CredentialError::NotFound(_)) => {
                    return Err(invalid(format!("credential not found: {}", username)));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Create a VM in `project`, resolving managed disks (spec 10-images.md
    /// §7). Returns the VM, any warnings, and the quota limits it went
    /// over (only with [`QuotaMode::MayExceed`]; to be audited).
    #[allow(clippy::too_many_arguments)]
    pub async fn create_vm_with(
        &self,
        project: &str,
        name: String,
        mut config: VmConfig,
        sel: DiskSelection,
        opts: VmOptions,
        quota: QuotaMode,
        actor: &str,
    ) -> Result<(Vm, Vec<String>, Vec<QuotaOverrun>), VmManagerError> {
        // Its folder first: the copies may be large, and the VM is recorded
        // under the lock every VM write takes.
        let id = uuid::Uuid::new_v4().to_string();
        let parent = opts.fork.as_ref().map(|f| f.of.vm.clone());
        let folder = self
            .new_folder(&id, &mut config, parent.as_deref(), opts.seed.clone())
            .await?;
        let made = self
            .create_vm_recorded(
                project,
                name,
                config,
                sel,
                opts,
                quota,
                actor,
                (id.clone(), folder.clone()),
            )
            .await;
        if let (Err(_), Some(f)) = (&made, &folder) {
            self.drop_folder(&id, f).await;
        }
        made
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_vm_recorded(
        &self,
        project: &str,
        name: String,
        mut config: VmConfig,
        sel: DiskSelection,
        opts: VmOptions,
        quota: QuotaMode,
        actor: &str,
        (id, folder): (String, Option<crate::models::VmFolder>),
    ) -> Result<(Vm, Vec<String>, Vec<QuotaOverrun>), VmManagerError> {
        let project_rec = self
            .projects
            .get(project)?
            .ok_or_else(|| TenancyError::NotFound(project.to_string()))?;
        let roots = [
            !config.rootfs_path.is_empty(),
            sel.image.is_some(),
            sel.root_disk.is_some(),
            opts.fork.is_some(),
        ];
        if roots.iter().filter(|b| **b).count() != 1 {
            return Err(invalid(
                "give exactly one of rootfs_path, image or root_disk",
            ));
        }
        if sel.root_disk_size_gib.is_some() && sel.image.is_none() {
            return Err(invalid("root_disk_size_gib needs image"));
        }
        if sel.firmware.is_some() && config.firmware_path.is_some() {
            return Err(invalid(
                "give firmware (an image) or firmware_path, not both",
            ));
        }
        // One boot mode (spec/23-kernel-boot.md K2): firmware no longer
        // silently wins over a kernel.
        if (sel.firmware.is_some() || config.firmware_path.is_some())
            && !config.kernel_image_path.is_empty()
        {
            return Err(invalid(
                "give a kernel (kernel_image_path) or firmware, not both",
            ));
        }
        if config.initrd_path.is_some() && config.kernel_image_path.is_empty() {
            return Err(invalid("initrd_path needs kernel_image_path"));
        }
        if sel.kernel.is_some() && !config.kernel_image_path.is_empty() {
            return Err(invalid(
                "give kernel (an image) or kernel_image_path, not both",
            ));
        }
        if sel.kernel.is_some() && (sel.firmware.is_some() || config.firmware_path.is_some()) {
            return Err(invalid("give a kernel or firmware, not both"));
        }
        if config.generate_seed == Some(true) && config.cloud_init_path.is_some() {
            return Err(invalid(
                "generate_seed and cloud_init_path exclude each other",
            ));
        }
        // The VM's architecture: its root disk's image's (§9.2.1).
        let root_arch = match (&sel.image, &sel.root_disk) {
            (Some(key), _) => Some(self.images.get_image(key)?.arch),
            (None, Some(key)) => match self
                .images
                .get_disk_in(key, self.tenant_scope(project))?
                .origin
            {
                crate::images::DiskOrigin::Image { image_id, .. } => {
                    self.images.get_image(&image_id).ok().map(|i| i.arch)
                }
                _ => None,
            },
            _ => None,
        };
        // A kernel image (spec/23-kernel-boot.md §6): of the root image's
        // architecture, its command line the default `kernel_args`.
        let kernel = sel
            .kernel
            .as_deref()
            .map(|key| self.images.get_image(key))
            .transpose()?;
        if let Some(k) = &kernel {
            if let Some(a) = root_arch
                && k.arch != a
            {
                return Err(invalid(format!(
                    "kernel {} is {}, the root disk's image is {}: they must match",
                    k.name,
                    k.arch.as_str(),
                    a.as_str()
                )));
            }
            if config.kernel_args.is_empty() {
                config.kernel_args = k
                    .cmdline
                    .clone()
                    .unwrap_or_else(|| config.hypervisor.default_kernel_args(k.arch));
            }
        }
        // A managed root disk is a cloud image: firmware boot unless the
        // caller brought a kernel, through the newest firmware image for
        // the hypervisor and the VM's architecture unless one is named.
        let firmware = match &sel.firmware {
            Some(key) => Some(self.images.get_image(key)?),
            None if (sel.image.is_some() || sel.root_disk.is_some())
                && config.kernel_image_path.is_empty()
                && kernel.is_none()
                && config.firmware_path.is_none() =>
            {
                Some(self.images.default_firmware(config.hypervisor, root_arch).ok_or_else(|| {
                    invalid(format!(
                        "no firmware image for {}{}: pull one from the firmware catalog (GET /images/firmware-catalog){}, or give a kernel",
                        config.hypervisor,
                        root_arch.map(|a| format!(" on {}", a.as_str())).unwrap_or_default(),
                        root_arch.map(|a| format!(" with arch {}", a.as_str())).unwrap_or_default(),
                    ))
                })?)
            }
            None => None,
        };
        if let (Some(fw), Some(a)) = (&firmware, root_arch)
            && fw.arch != a
        {
            return Err(invalid(format!(
                "firmware {} is {}, the root disk's image is {}: they must match",
                fw.name,
                fw.arch.as_str(),
                a.as_str()
            )));
        }
        if config.hypervisor == HypervisorType::Pylon && config.is_elastic() {
            config.vcpu_count = config.effective_max_vcpus();
        }
        Self::check_elasticity(&config)?;
        let vm_arch = root_arch
            .or(kernel.as_ref().map(|k| k.arch))
            .or(firmware.as_ref().map(|f| f.arch));
        if let Some(a) = vm_arch {
            Self::check_vcpus_resizable(&config, a.as_str())?;
        }
        if self.cluster().is_none() {
            self.check_vcpus_resizable_on(&config, &self.local_node_id())?;
        }
        if config.mem_size_mib == 0 {
            return Err(invalid("mem_size_mib must be greater than 0"));
        }
        Self::check_hugepages(&config)?;
        if firmware.is_none()
            && kernel.is_none()
            && config.firmware_path.is_none()
            && config.kernel_image_path.is_empty()
        {
            return Err(invalid("either a kernel or firmware is required"));
        }
        check_kernel_args(&config.kernel_args)?;
        // A cloud image's root is on a partition: the default `root=/dev/vda`
        // won't find it, and a command line without `root=` may not either.
        let managed_root = sel.image.is_some() || sel.root_disk.is_some() || opts.fork.is_some();
        let no_root_arg = firmware.is_none()
            && config.firmware_path.is_none()
            && managed_root
            && !config
                .kernel_args
                .split_whitespace()
                .any(|t| t.starts_with("root="));
        Self::check_options(&opts)?;
        self.check_paths(&config)?;
        self.refuse_dpdk_uplink_devices(&config.vfio_devices)?;
        let nat_subnets = self.nat_subnets_for(&config.networks).await;
        self.check_networks(project, &mut config.networks, &nat_subnets)?;

        let mut vms = self.vms.write().await;

        // Checked under the VM write lock, so delete_image (which holds the
        // read lock) can't remove it between the check and the insert.
        if let Some(fw) = &firmware {
            let fw = self.images.get_image(&fw.id)?;
            self.check_firmware(&fw, config.hypervisor)?;
            config.firmware_path = Some(
                self.images
                    .firmware_path(&fw.id)
                    .to_string_lossy()
                    .into_owned(),
            );
            config.firmware_image = Some(fw.id);
        }
        if let Some(k) = &kernel {
            let k = self.images.get_image(&k.id)?;
            Self::check_kernel(&k)?;
            config.kernel_image_path = self
                .images
                .kernel_path(&k.id)
                .to_string_lossy()
                .into_owned();
            config.initrd_path = k.initrd.is_some().then(|| {
                self.images
                    .kernel_initrd_path(&k.id)
                    .to_string_lossy()
                    .into_owned()
            });
            config.kernel_image = Some(k.id);
        }
        // The root disk is attached below; `managed_root` says it will be.
        if config.kernel_from_disk && (config.kernel_image.is_none() || !managed_root) {
            return Err(invalid(
                "kernel_from_disk needs a kernel image (kernel) and a managed root disk (image or root_disk)",
            ));
        }
        // Who generates the seed is fixed now (spec/23-kernel-boot.md K4):
        // firmware boot, and kernel boot of a managed kernel or root disk.
        config.generate_seed = Some(config.generate_seed.unwrap_or(
            config.cloud_init_path.is_none()
                && (config.firmware_path.is_some()
                    || config.kernel_image.is_some()
                    || managed_root),
        ));

        // Checked under the VM write lock so delete_credential (which holds
        // the read lock) can't remove it between the check and the insert.
        self.check_credential(project, &config)?;

        // Names are unique per project.
        if vms
            .values()
            .any(|vm| vm.name == name && vm.project == project)
        {
            return Err(VmManagerError::VmAlreadyExists(name));
        }
        let power = opts.power.unwrap_or_default();
        // Quotas, checked under the write lock so concurrent creates can't
        // both pass. Disk use is checked again once the root disk's real
        // size is known.
        let mut bypassed = Vec::new();
        let delta = Delta {
            vms: 1,
            vcpus: config.vcpu_count as u64,
            memory_mib: config.mem_size_mib as u64,
            disk_gib: sel.root_disk_size_gib.unwrap_or(0)
                + opts
                    .fork
                    .iter()
                    .flat_map(|f| &f.disks)
                    .map(|(d, _)| gib_ceil(d.size_bytes))
                    .sum::<u64>(),
            running_vms: u64::from(power != PowerState::Stopped),
            devices: pool_counts(&config.devices),
            tenant_pools: tenant_pool_counts(&config.devices),
            ..Default::default()
        };
        let usage = self.usage_locked(project, &vms)?;
        self.apply_quotas(&project_rec, &usage, &delta, quota, &mut bypassed, &vms)?;

        let mut vm = Vm::new(name, config);
        vm.id = id;
        vm.spec.folder = folder;
        vm.project = project.to_string();
        // `spec.node`: an optional pin, by id or name.
        if let Some(want) = &opts.node {
            vm.spec.node = Some(self.resolve_node(want)?);
        }
        // A kernel from a host path that names no arguments: the default
        // for the architecture it runs on, its pinned node's (else this
        // host's), whose serial port differs (spec/23-kernel-boot.md K5).
        if vm.spec.config.kernel_args.is_empty() {
            let arch = vm
                .spec
                .node
                .as_deref()
                .and_then(|id| self.nodes.get(id).ok().flatten())
                .and_then(|n| crate::images::catalog::Arch::parse(&n.status.features.arch))
                .or_else(crate::images::catalog::Arch::host)
                .unwrap_or(crate::images::catalog::Arch::X86_64);
            vm.spec.config.kernel_args = vm.spec.config.hypervisor.default_kernel_args(arch);
        }
        // A device another VM on the node claims (spec/22-host-topology.md
        // §8.4). Unpinned in a cluster, the node isn't known yet: the
        // scheduler skips nodes where it is taken.
        let claims_node = if self.cluster().is_none() {
            Some(self.local_node_id())
        } else {
            vm.spec.node.clone()
        };
        if let Some(node) = claims_node {
            self.refuse_claimed_devices(&vms, &node, &vm.spec.config.vfio_devices, None)?;
        }
        vm.spec.power = power;
        vm.spec.device_nodes = opts.device_nodes.clone();
        vm.spec.restart_policy = opts.restart_policy.unwrap_or_default();
        vm.spec.on_host_boot = opts.on_host_boot.unwrap_or(self.settings().on_host_boot);
        vm.spec.stop_grace_secs = opts.stop_grace_secs.unwrap_or(0);
        // Stable MACs derived from the VM id, so they show up in the API
        // and survive restarts; one another VM has on the network is
        // passed over.
        let id = vm.id.clone();
        fill_macs(&id, &mut vm.spec.config.networks, |n, m| {
            Self::mac_holder(&vms, &id, n, m).is_some()
        });
        Self::refuse_taken_macs(&vms, &id, &vm.spec.config.networks, None)?;
        Self::refuse_overlapping_addresses(&vms, &id, &vm.spec.config.networks)?;

        // Managed disks. Checked under the VM write lock, so no other VM
        // can claim the same disk in between.
        let mut disks: Vec<Disk> = Vec::new();
        let mut warnings = Vec::new();
        if no_root_arg {
            warnings.push(
                "kernel_args has no root=; the kernel may not find the root disk".to_string(),
            );
        }
        for key in &sel.data_disks {
            let d = self.attachable_disk_in(&vms, key, project, None)?;
            if disks.iter().any(|x| x.id == d.id) {
                return Err(invalid(format!("disk {} listed twice", d.name)));
            }
            vm.spec.config.data_disks.push(d.id.clone());
            disks.push(d);
        }
        if let Some(key) = &sel.root_disk {
            let d = self.attachable_disk_in(&vms, key, project, None)?;
            if disks.iter().any(|x| x.id == d.id) {
                return Err(invalid(format!(
                    "disk {} is both root_disk and a data disk",
                    d.name
                )));
            }
            vm.spec.config.root_disk = Some(d.id.clone());
            vm.spec.config.rootfs_path = self.images.disk_path(&d).to_string_lossy().into_owned();
            disks.push(d);
        }
        let mut created: Option<Disk> = None;
        if let Some(image) = &sel.image {
            // The root disk is recorded with the VM, pending; the disk
            // controller makes it once the image is ready (§7.6), so the
            // image may still be downloading.
            let mut disk_name = root_disk_name(&vm.name);
            if self
                .images
                .disk_name_taken_in(&disk_name, self.tenant_scope(&vm.project), None)
            {
                disk_name = format!("{}-{}", disk_name.trim_end_matches("-root"), &vm.id[..8]);
            }
            let req = CreateDiskRequest {
                name: disk_name,
                project: Some(project.to_string()),
                size_gib: sel.root_disk_size_gib,
                image: Some(image.clone()),
                ..Default::default()
            };
            let mut d = self
                .images
                .new_disk_record(&req, self.tenant_scope(&vm.project))?;
            if sel.root_disk_size_gib.is_none() {
                let disk_delta = Delta {
                    disk_gib: gib_ceil(self.estimated_size(&d)),
                    ..Default::default()
                };
                self.apply_quotas(
                    &project_rec,
                    &usage,
                    &disk_delta,
                    quota,
                    &mut bypassed,
                    &vms,
                )?;
            }
            d.owner = Some(vm.id.clone());
            vm.spec.config.root_disk = Some(d.id.clone());
            vm.spec.config.owns_root_disk = true;
            vm.spec.config.rootfs_path = self.images.disk_path(&d).to_string_lossy().into_owned();
            created = Some(d.clone());
            disks.push(d);
        }
        // A fork's disks: a clone of each of its checkpoint's, on the same
        // datastore, deleted with it (spec/33-agent-sandboxes.md §5.4).
        let mut forked = Vec::new();
        if let Some(f) = &opts.fork {
            let root = root_disk_name(&vm.name);
            for (i, (origin, snap)) in f.disks.iter().enumerate() {
                let base = if i == 0 {
                    root.clone()
                } else {
                    format!("{}-data{i}", root.trim_end_matches("-root"))
                };
                let name =
                    if self
                        .images
                        .disk_name_taken_in(&base, self.tenant_scope(&vm.project), None)
                    {
                        format!("{}-{}", base, &vm.id[..8])
                    } else {
                        base
                    };
                let mut d = Disk::new(
                    uuid::Uuid::new_v4().to_string(),
                    name,
                    project.to_string(),
                    origin.format,
                    0,
                    images::DiskOrigin::Fork {
                        checkpoint: f.of.checkpoint.clone(),
                        disk: origin.id.clone(),
                        volume: snap.volume.clone(),
                        epoch: snap.epoch,
                    },
                );
                d.phase = images::DiskPhase::Pending;
                d.create = Some(images::DiskCreateSpec {
                    size_bytes: Some(origin.size_bytes),
                    extend_root: None,
                });
                d.datastore = origin.datastore.clone();
                d.owner = Some(vm.id.clone());
                if i == 0 {
                    vm.spec.config.root_disk = Some(d.id.clone());
                    vm.spec.config.owns_root_disk = true;
                    vm.spec.config.rootfs_path =
                        self.images.disk_path(&d).to_string_lossy().into_owned();
                } else {
                    vm.spec.config.data_disks.push(d.id.clone());
                }
                forked.push(d.id.clone());
                disks.push(d);
            }
            vm.spec.fork_of = Some(f.of.clone());
            vm.status.restore_pending = true;
        }
        for d in &mut disks {
            d.attached_to = Some(vm.id.clone());
            if Some(&d.id) == vm.spec.config.root_disk.as_ref()
                && d.pending_growpart
                && vm.spec.config.cloud_init_path.is_some()
            {
                warnings.push(format!(
                    "disk {} is waiting for an on-boot root partition grow, but this VM uses a custom cloud_init_path; enable growpart in that seed",
                    d.name
                ));
            }
        }

        // Where it runs, decided once (D6). A standalone host is its own node.
        let mut waiting = None;
        if self.cluster().is_none() {
            let node = vm.spec.node.clone().unwrap_or_else(|| self.local_node_id());
            if node != self.local_node_id() {
                return Err(invalid(
                    "this host is not part of a cluster: no other node to run on",
                ));
            }
            vm.status.placement = Some(crate::models::Placement {
                node,
                at: crate::tenancy::now(),
                page_kib: None,
                numa_node: None,
                numa: Vec::new(),
                cpus: Vec::new(),
                pool_devices: Vec::new(),
                dpu_nics: Vec::new(),
            });
            let fit = self.standalone_fit(&vms, &vm, &disks)?;
            self.apply_fit(&mut vm, fit);
        } else {
            let req = self.sched_request(&vm, &disks);
            match self.pick_node(&vms, &req) {
                Ok(choice) => {
                    vm.status.placement = Some(crate::models::Placement {
                        node: choice.node,
                        at: crate::tenancy::now(),
                        page_kib: Some(choice.page_kib),
                        numa_node: choice.numa_node,
                        numa: choice.numa,
                        cpus: choice.cpus,
                        pool_devices: choice.pool_devices,
                        dpu_nics: choice.dpu_nics,
                    });
                    let policy =
                        !vm.config().numa_policy.is_none() || !vm.config().cpu_policy.is_shared();
                    Self::note_numa_alignment(&mut vm, policy, choice.numa_aligned);
                    crate::controller::vm::set_cond(
                        &mut vm.status.conditions,
                        "Scheduled",
                        crate::models::Tristate::True,
                        "Scheduled",
                        "",
                    );
                }
                // Created without a placement; the leader keeps trying.
                Err(refused) => {
                    let why = crate::scheduler::explain(&refused);
                    waiting = Some(crate::scheduler::waiting_event(&why));
                    crate::controller::vm::set_cond(
                        &mut vm.status.conditions,
                        "Scheduled",
                        crate::models::Tristate::False,
                        "Unschedulable",
                        why,
                    );
                }
            }
        }
        if let Some(p) = &vm.status.placement {
            for d in &mut disks {
                let shared = self.images.is_shared(d);
                d.bind_to(&p.node, shared);
            }
            if let Some(c) = created.as_mut() {
                let shared = self.images.is_shared(c);
                c.bind_to(&p.node, shared);
            }
        }

        // The VM, its disks' claims and its first events in one transaction.
        let ev = Event::new(
            actor,
            EventKind::Normal,
            "Created",
            format!("desired state {}", power_name(power)),
        );
        let events = std::iter::once(ev)
            .chain(waiting)
            .map(|e| (event_key("vm", &vm.id), e))
            .collect();
        let reserve_ips = if vm.status.placement.is_some() {
            self.cluster_nics(&vm)
        } else {
            Vec::new()
        };
        let commit = Commit {
            put_vm: Some(&vm),
            put_disks: disks.iter().collect(),
            events,
            reserve_ips,
            ..Default::default()
        };
        self.store.commit(commit)?;
        for d in &disks {
            self.images.cache_disk(d);
        }
        vms.insert(vm.id.clone(), vm.clone());
        self.notify_changed();
        for id in created.iter().map(|d| &d.id).chain(&forked) {
            self.queue.add(Key::Disk(id.clone()));
        }
        self.queue.add(Key::Vm(vm.id.clone()));
        Ok((vm, warnings, bypassed))
    }

    /// A firmware image a new VM of `hypervisor` may boot through.
    fn check_firmware(
        &self,
        fw: &images::Image,
        hypervisor: crate::hypervisor::HypervisorType,
    ) -> Result<(), VmManagerError> {
        if !fw.is_firmware() {
            return Err(invalid(format!(
                "image {} is not a firmware image",
                fw.name
            )));
        }
        let matches_hv = fw.hypervisor == Some(hypervisor)
            || (hypervisor == crate::hypervisor::HypervisorType::Pylon
                && fw.hypervisor == Some(crate::hypervisor::HypervisorType::CloudHypervisor));
        if !matches_hv {
            return Err(invalid(format!(
                "firmware {} is built for {}, not {}",
                fw.name,
                fw.hypervisor.map(|h| h.to_string()).unwrap_or_default(),
                hypervisor
            )));
        }
        if fw.deletion_requested_at.is_some() {
            return Err(
                ImageError::NotReady(format!("firmware {} is being deleted", fw.name)).into(),
            );
        }
        if fw.status != images::ImageStatus::Ready {
            let why = format!("firmware {} is not ready ({:?})", fw.name, fw.status);
            if fw.in_progress() {
                return Err(Self::image_pulling(fw, why));
            }
            return Err(ImageError::NotReady(why).into());
        }
        Ok(())
    }

    /// A kernel image a new VM, or a VM's PATCH, may boot.
    fn check_kernel(k: &images::Image) -> Result<(), VmManagerError> {
        if !k.is_kernel() {
            return Err(invalid(format!("image {} is not a kernel image", k.name)));
        }
        if k.deletion_requested_at.is_some() {
            return Err(ImageError::NotReady(format!("kernel {} is being deleted", k.name)).into());
        }
        if k.status != images::ImageStatus::Ready {
            let why = format!("kernel {} is not ready ({:?})", k.name, k.status);
            if k.in_progress() {
                return Err(Self::image_pulling(k, why));
            }
            return Err(ImageError::NotReady(why).into());
        }
        Ok(())
    }

    /// Names of the VMs booting through firmware or kernel image `id`.
    fn boot_image_users(vms: &HashMap<String, Vm>, id: &str) -> Vec<String> {
        let mut v: Vec<String> = vms
            .values()
            .filter(|vm| vm.uses_boot_image(id))
            .map(|vm| vm.name.clone())
            .collect();
        v.sort();
        v
    }

    // ---- claims (D11) ------------------------------------------------------

    /// The VM (other than `except`) claiming disk `disk_id`: its spec
    /// references it, or a live instance of it has it open.
    pub(crate) fn disk_claimed_by(
        vms: &HashMap<String, Vm>,
        disk_id: &str,
        except: Option<&str>,
    ) -> Option<String> {
        vms.values()
            .filter(|vm| Some(vm.id.as_str()) != except)
            .find(|vm| {
                let c = vm.config();
                c.root_disk.as_deref() == Some(disk_id)
                    || c.data_disks.iter().any(|d| d == disk_id)
                    || vm
                        .status
                        .instance
                        .as_ref()
                        .is_some_and(|i| i.disks.iter().any(|d| d == disk_id))
            })
            .map(|vm| vm.name.clone())
    }

    /// The VFIO devices `vm` claims: its spec's, and those its instance
    /// still holds (a claim lasts until the instance is gone).
    fn devices_held(vm: &Vm) -> impl Iterator<Item = &String> {
        vm.config()
            .vfio_devices
            .iter()
            .chain(
                vm.status
                    .instance
                    .iter()
                    .flat_map(|i| i.vfio_devices.iter()),
            )
            .chain(
                vm.status
                    .placement
                    .iter()
                    .flat_map(|p| p.pool_devices.iter().map(|d| &d.address)),
            )
            // Its DPU NICs' VFs (spec/31-dpu.md §12.2).
            .chain(vm.status.nics.iter().filter_map(|n| n.vfio.as_ref()))
    }

    /// Refuse `devices` that a VM other than `except` claims on `node`,
    /// directly or through a shared IOMMU group (spec/22-host-topology.md
    /// §8.4). On a standalone host every VM is the node's.
    fn refuse_claimed_devices(
        &self,
        vms: &HashMap<String, Vm>,
        node: &str,
        devices: &[String],
        except: Option<&str>,
    ) -> Result<(), VmManagerError> {
        if devices.is_empty() {
            return Ok(());
        }
        let claimed = self.claimed_on(vms, node, except);
        // A node that reports no groups: claims are by address only.
        let rec = self.nodes.get(node).ok().flatten();
        let cordoned = rec
            .as_ref()
            .map(|n| n.spec.cordoned_devices.clone())
            .unwrap_or_default();
        let groups = rec.map(|n| n.status.pci_groups).unwrap_or_default();
        // A cordoned device stays with the VM that has it (spec/22-host-topology.md §5.4).
        let had: Vec<String> = except
            .and_then(|id| vms.get(id))
            .map(|v| {
                Self::devices_held(v)
                    .map(|d| crate::scheduler::pci_address(d))
                    .collect()
            })
            .unwrap_or_default();
        for d in devices {
            let addr = crate::scheduler::pci_address(d);
            if cordoned.contains(&addr) && !had.contains(&addr) {
                return Err(ImageError::InUse(format!("PCI device {addr} is cordoned")).into());
            }
            if let Some(why) = crate::scheduler::device_taken(&groups, &claimed, d) {
                return Err(ImageError::InUse(why).into());
            }
        }
        Ok(())
    }

    /// The PCI devices VMs on `node` hold, but `except`'s: address → the
    /// VM's name. On a standalone host every VM is the node's.
    fn claimed_on(
        &self,
        vms: &HashMap<String, Vm>,
        node: &str,
        except: Option<&str>,
    ) -> BTreeMap<String, String> {
        let standalone = self.cluster().is_none();
        let mut claimed = BTreeMap::new();
        for vm in vms.values().filter(|v| Some(v.id.as_str()) != except) {
            let here = standalone || vm.status.placement.as_ref().is_some_and(|p| p.node == node);
            if here {
                for d in Self::devices_held(vm) {
                    claimed.insert(crate::scheduler::pci_address(d), vm.name.clone());
                }
                for n in &vm.status.nics {
                    if let Some(bdf) = &n.vfio {
                        claimed.insert(
                            crate::scheduler::pci_address(bdf),
                            format!("{} (dpu port {}/{})", vm.name, vm.name, n.nic_index),
                        );
                    }
                }
            }
        }
        claimed
    }

    /// The PCI devices this host's VMs hold: address → the VM's name, or
    /// `<vm> (dpu port <vm>/<nic>)` for a DPU NIC's VF.
    pub async fn local_device_claims(&self) -> BTreeMap<String, String> {
        let node = self.local_node_id();
        self.claimed_on(&*self.vms.read().await, &node, None)
    }

    /// Why each of `devices` on `node` can't be given to a VM now, by the
    /// rule a create or start applies (spec/22-host-topology.md §8.4):
    /// address → reason; a free device isn't in it. `groups` are the
    /// devices' IOMMU groups, from the node's topology.
    pub async fn devices_taken<'a>(
        &self,
        node: &str,
        groups: &BTreeMap<String, String>,
        devices: impl IntoIterator<Item = &'a str>,
    ) -> BTreeMap<String, String> {
        let claimed = self.claimed_on(&*self.vms.read().await, node, None);
        let cordoned = self
            .nodes
            .get(node)
            .ok()
            .flatten()
            .map(|n| n.spec.cordoned_devices)
            .unwrap_or_default();
        devices
            .into_iter()
            .filter_map(|d| {
                let addr = crate::scheduler::pci_address(d);
                let why = crate::scheduler::device_taken(groups, &claimed, d).or_else(|| {
                    cordoned
                        .contains(&addr)
                        .then(|| format!("PCI device {addr} is cordoned"))
                })?;
                Some((addr, why))
            })
            .collect()
    }

    /// A disk a VM of `project` may claim: exists, in that project,
    /// unclaimed (by anyone but `vm_id`), not busy.
    pub(crate) fn attachable_disk_in(
        &self,
        vms: &HashMap<String, Vm>,
        key: &str,
        project: &str,
        vm_id: Option<&str>,
    ) -> Result<Disk, VmManagerError> {
        let d = self.images.get_disk_in(key, self.tenant_scope(project))?;
        if d.project != project {
            return Err(invalid(format!(
                "disk {} belongs to another project",
                d.name
            )));
        }
        // It may stay a while, until its storage is gone (spec/24-storage.md
        // S42, S44).
        if d.deletion_requested_at.is_some() {
            return Err(ImageError::InUse(format!("disk {} is being deleted", d.name)).into());
        }
        if let Some(other) = Self::disk_claimed_by(vms, &d.id, vm_id) {
            return Err(
                ImageError::InUse(format!("disk {} is attached to VM {}", d.name, other)).into(),
            );
        }
        if let Some(owner) = d
            .attached_to
            .as_deref()
            .filter(|o| Some(*o) != vm_id && vms.contains_key(*o))
        {
            return Err(
                ImageError::InUse(format!("disk {} is attached to VM {}", d.name, owner)).into(),
            );
        }
        if let Some(op) = self.images.busy_op(&d.id) {
            return Err(ImageError::Busy(format!("disk {} is busy ({})", d.name, op)).into());
        }
        Ok(d)
    }

    /// Bindings for a VM's managed disks, checked to be usable right now:
    /// the root disk (with its record) and the data disks.
    pub(crate) fn disk_bindings(
        &self,
        vm: &Vm,
    ) -> Result<(Option<RootBinding>, Vec<VolumeBinding>), VmManagerError> {
        let bind = |id: &str| -> Result<(VolumeBinding, Disk), VmManagerError> {
            let d = self.images.get_disk(id)?;
            if d.phase != images::DiskPhase::Ready {
                let why = d
                    .conditions
                    .iter()
                    .find(|c| c.kind == "Ready")
                    .map(|c| format!(": {}", c.message))
                    .unwrap_or_default();
                return Err(ImageError::NotReady(format!(
                    "disk {} is {:?}{}",
                    d.name, d.phase, why
                ))
                .into());
            }
            if let Some(op) = self.images.busy_op(&d.id) {
                return Err(ImageError::Busy(format!("disk {} is busy ({})", d.name, op)).into());
            }
            if d.moving.is_some() {
                return Err(self.disk_moving(&d));
            }
            let b = self
                .images
                .driver(&d)?
                .attach_for_vm(&d, vm.status.takeover_disks)?;
            Ok((b, d))
        };
        let root = vm.config().root_disk.as_deref().map(bind).transpose()?;
        let data = vm
            .config()
            .data_disks
            .iter()
            .map(|id| bind(id).map(|(b, _)| b))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((root, data))
    }

    /// This node's copy of a VM's firmware image, checked to exist: the
    /// stored `firmware_path` is the creating server's, which another node
    /// need not share (spec/24-storage.md §15). `None` without a firmware image.
    pub(crate) fn firmware_binding(&self, vm: &Vm) -> Result<Option<String>, VmManagerError> {
        let Some(id) = vm.config().firmware_image.as_deref() else {
            return Ok(None);
        };
        let path = self.images.firmware_path(id);
        if !path.exists() {
            let name = self
                .images
                .get_image(id)
                .map(|i| i.name)
                .unwrap_or_else(|_| id.to_string());
            return Err(ImageError::NotReady(format!(
                "firmware {name} has not been copied to this node yet"
            ))
            .into());
        }
        Ok(Some(path.to_string_lossy().into_owned()))
    }

    /// This node's copies of a VM's kernel image, checked to exist:
    /// `(kernel, initramfs)`, like [`Self::firmware_binding`]. `None`
    /// without a kernel image.
    pub(crate) fn kernel_binding(
        &self,
        vm: &Vm,
    ) -> Result<Option<(String, Option<String>)>, VmManagerError> {
        let Some(id) = vm.boot_kernel() else {
            return Ok(None);
        };
        let img = self.images.get_image(id)?;
        let kernel = self.images.kernel_path(id);
        let initrd = img
            .initrd
            .is_some()
            .then(|| self.images.kernel_initrd_path(id));
        if !kernel.exists() || initrd.as_ref().is_some_and(|p| !p.exists()) {
            return Err(ImageError::NotReady(format!(
                "kernel {} has not been copied to this node yet",
                img.name
            ))
            .into());
        }
        Ok(Some((
            kernel.to_string_lossy().into_owned(),
            initrd.map(|p| p.to_string_lossy().into_owned()),
        )))
    }

    // ---- desired power state ----------------------------------------------

    /// Start a VM, quotas not enforced (embedding and tests); returns at
    /// once, see [`Self::wait_converged`].
    pub async fn start_vm(&self, vm_id: &str) -> Result<Vm, VmManagerError> {
        self.set_power(
            vm_id,
            PowerState::Running,
            None,
            QuotaMode::MayExceed,
            "api",
            None,
        )
        .await
        .map(|(vm, _)| vm)
    }

    pub async fn stop_vm(&self, vm_id: &str) -> Result<Vm, VmManagerError> {
        self.set_power(
            vm_id,
            PowerState::Stopped,
            None,
            QuotaMode::MayExceed,
            "api",
            None,
        )
        .await
        .map(|(vm, _)| vm)
    }

    pub async fn pause_vm(&self, vm_id: &str) -> Result<Vm, VmManagerError> {
        self.set_power(
            vm_id,
            PowerState::Paused,
            None,
            QuotaMode::MayExceed,
            "api",
            None,
        )
        .await
        .map(|(vm, _)| vm)
    }

    /// `spec.power = power` (and `stop_grace_secs` when given), checking the
    /// project's `running_vms` quota when the VM leaves `Stopped` (§12.2).
    pub async fn set_power(
        &self,
        vm_id: &str,
        power: PowerState,
        grace: Option<u32>,
        quota: QuotaMode,
        actor: &str,
        if_match: Option<u64>,
    ) -> Result<(Vm, Vec<QuotaOverrun>), VmManagerError> {
        if grace.is_some_and(|g| g > MAX_STOP_GRACE_SECS) {
            return Err(invalid(format!(
                "graceful_timeout_secs must be 0-{}",
                MAX_STOP_GRACE_SECS
            )));
        }
        let mut vms = self.vms.write().await;
        let cur = Self::writable(&vms, vm_id, if_match)?.clone();
        let mut bypassed = Vec::new();
        if cur.spec.power == PowerState::Stopped
            && power != PowerState::Stopped
            && let Some(p) = self.projects.get(&cur.project)?
        {
            let usage = self.usage_locked(&cur.project, &vms)?;
            self.apply_quotas(
                &p,
                &usage,
                &Delta {
                    running_vms: 1,
                    ..Default::default()
                },
                quota,
                &mut bypassed,
                &vms,
            )?;
        }
        let grace = grace.unwrap_or(cur.spec.stop_grace_secs);
        if cur.spec.power == power && cur.spec.stop_grace_secs == grace {
            return Ok((cur, bypassed));
        }
        let mut vm = cur;
        vm.spec.power = power;
        vm.spec.stop_grace_secs = grace;
        let msg = format!("desired state {}", power_name(power));
        let vm = self.spec_write(&mut vms, vm, actor, "PowerChanged", msg)?;
        Ok((vm, bypassed))
    }

    // ---- other spec edits (§7.3) -------------------------------------------

    /// Apply a merge patch of `spec`. Immutable fields are refused before
    /// anything else.
    pub async fn patch_vm(
        &self,
        vm_id: &str,
        patch: VmPatch,
        quota: QuotaMode,
        actor: &str,
        if_match: Option<u64>,
    ) -> Result<(Vm, Vec<QuotaOverrun>), VmManagerError> {
        if let Some(c) = &patch.config {
            let fields = c.immutable_fields();
            if !fields.is_empty() {
                return Err(invalid(format!(
                    "immutable field(s): {}",
                    fields.join(", ")
                )));
            }
        }
        Self::check_options(&VmOptions {
            stop_grace_secs: patch.stop_grace_secs,
            ..Default::default()
        })?;
        // Asked before the lock: it may call netd.
        let nat_subnets = match patch.config.as_ref().and_then(|c| c.networks.as_ref()) {
            Some(nets) => self.nat_subnets_for(nets).await,
            None => BTreeMap::new(),
        };
        let mut vms = self.vms.write().await;
        let cur = Self::writable(&vms, vm_id, if_match)?.clone();
        let project = cur.project.clone();
        let mut vm = cur.clone();
        let mut disk_writes: Vec<Disk> = Vec::new();
        let mut delta = Delta::default();

        if let Some(p) = patch.power {
            if cur.spec.power == PowerState::Stopped && p != PowerState::Stopped {
                delta.running_vms = 1;
            }
            vm.spec.power = p;
        }
        if let Some(r) = patch.restart_policy {
            vm.spec.restart_policy = r;
        }
        if let Some(h) = patch.on_host_boot {
            vm.spec.on_host_boot = h;
        }
        if let Some(g) = patch.stop_grace_secs {
            vm.spec.stop_grace_secs = g;
        }
        if let Some(dn) = patch.device_nodes {
            vm.spec.device_nodes = dn;
        }
        if let Some(c) = patch.config {
            let config = &mut vm.spec.config;
            if let Some(v) = c.vcpu_count {
                if v == 0 {
                    return Err(invalid("vcpu_count must be greater than 0"));
                }
                delta.vcpus = (v as u64).saturating_sub(config.vcpu_count as u64);
                config.vcpu_count = v;
            }
            if let Some(min) = c.min_vcpus {
                config.min_vcpus = min;
            }
            if let Some(max) = c.max_vcpus {
                config.max_vcpus = max;
            }
            if let Some(weight) = c.cpu_weight {
                config.cpu_weight = weight;
            }
            if config.hypervisor == HypervisorType::Pylon && config.is_elastic() {
                config.vcpu_count = config.effective_max_vcpus();
            }
            Self::check_elasticity(config)?;
            let node = vm
                .status
                .placement
                .as_ref()
                .map(|p| p.node.clone())
                .or_else(|| self.cluster().is_none().then(|| self.local_node_id()));
            if let Some(node) = node {
                self.check_vcpus_resizable_on(config, &node)?;
            }
            if let Some(m) = c.mem_size_mib {
                if m == 0 {
                    return Err(invalid("mem_size_mib must be greater than 0"));
                }
                delta.memory_mib = (m as u64).saturating_sub(config.mem_size_mib as u64);
                config.mem_size_mib = m;
            }
            if let Some(a) = c.kernel_args {
                check_kernel_args(&a)?;
                config.kernel_args = a;
            }
            if let Some(key) = c.kernel {
                let Some(old) = config.kernel_image.as_deref() else {
                    return Err(invalid(
                        "kernel: only a VM that boots a kernel image can change it",
                    ));
                };
                let k = self.images.get_image(&key)?;
                Self::check_kernel(&k)?;
                if let Ok(o) = self.images.get_image(old)
                    && o.arch != k.arch
                {
                    return Err(invalid(format!(
                        "kernel {} is {}, the VM is {}",
                        k.name,
                        k.arch.as_str(),
                        o.arch.as_str()
                    )));
                }
                config.kernel_image_path = self
                    .images
                    .kernel_path(&k.id)
                    .to_string_lossy()
                    .into_owned();
                config.initrd_path = k.initrd.is_some().then(|| {
                    self.images
                        .kernel_initrd_path(&k.id)
                        .to_string_lossy()
                        .into_owned()
                });
                config.kernel_image = Some(k.id);
                // Going to a kernel by hand stops following the guest's
                // (else the next launch would extract again, K12).
                if c.kernel_from_disk.is_none() {
                    config.kernel_from_disk = false;
                }
            }
            if let Some(f) = c.kernel_from_disk {
                if f {
                    check_kernel_from_disk(config)?;
                }
                config.kernel_from_disk = f;
            }
            if let Some(h) = c.hugepages {
                config.hugepages = Some(h);
            }
            if let Some(p) = c.numa_policy {
                config.numa_policy = p;
            }
            if let Some(p) = c.cpu_policy {
                config.cpu_policy = p;
            }
            if let Some(d) = c.devices {
                let more = |old: BTreeMap<String, u64>, new: BTreeMap<String, u64>| {
                    new.into_iter()
                        .map(|(pool, n)| {
                            let more = n.saturating_sub(old.get(&pool).copied().unwrap_or(0));
                            (pool, more)
                        })
                        .filter(|&(_, more)| more > 0)
                        .collect()
                };
                delta.devices = more(pool_counts(&config.devices), pool_counts(&d));
                delta.tenant_pools =
                    more(tenant_pool_counts(&config.devices), tenant_pool_counts(&d));
                config.devices = d;
            }
            match c.hugepage_size {
                None => {}
                Some(serde_json::Value::Null) => config.hugepage_size = None,
                Some(serde_json::Value::String(s)) => config.hugepage_size = Some(s),
                Some(_) => return Err(invalid("hugepage_size must be 2M, 1G or null")),
            }
            if let Some(cred) = c.credential {
                config.credential = match cred {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s),
                    _ => return Err(invalid("credential must be a username or null")),
                };
            }
            if let Some(sa) = c.service_account {
                config.service_account = match sa {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s),
                    _ => return Err(invalid("service_account must be a token id or null")),
                };
            }
            if let Some(devs) = c.vfio_devices {
                self.refuse_dpdk_uplink_devices(&devs)?;
                // Against the VM's node; an unplaced VM's are checked when
                // the scheduler places it.
                let node = if self.cluster().is_none() {
                    Some(self.local_node_id())
                } else {
                    cur.status.placement.as_ref().map(|p| p.node.clone())
                };
                if let Some(node) = node {
                    self.refuse_claimed_devices(&vms, &node, &devs, Some(vm_id))?;
                }
                config.vfio_devices = devs;
            }
            if let Some(nets) = c.networks {
                let mut nets = nets;
                self.check_networks(&project, &mut nets, &nat_subnets)?;
                fill_macs(vm_id, &mut nets, |n, m| {
                    Self::mac_holder(&vms, vm_id, n, m).is_some()
                });
                Self::refuse_taken_macs(&vms, vm_id, &nets, Some(&cur))?;
                Self::refuse_overlapping_addresses(&vms, vm_id, &nets)?;
                vm.spec.config.networks = nets;
            }
            if let Some(keys) = c.data_disks {
                let mut ids = Vec::new();
                for key in &keys {
                    let d = self.attachable_disk_in(&vms, key, &project, Some(vm_id))?;
                    if ids.contains(&d.id) || vm.spec.config.root_disk.as_ref() == Some(&d.id) {
                        return Err(invalid(format!("disk {} listed twice", d.name)));
                    }
                    ids.push(d.id.clone());
                    if d.moving.is_some() {
                        return Err(self.disk_moving(&d));
                    }
                    // A disk is a local file: it goes where its VM is (D6).
                    let vm_node = cur.status.placement.as_ref().map(|p| p.node.clone());
                    if let (Some(dn), Some(vn)) = (&d.node, &vm_node)
                        && dn != vn
                    {
                        return Err(invalid(format!(
                            "disk {} is on another node than the VM",
                            d.name
                        )));
                    }
                    let shared = self.images.is_shared(&d);
                    let needs_bind = vm_node.is_some()
                        && if shared {
                            d.worker != vm_node
                        } else {
                            d.node.is_none()
                        };
                    if d.attached_to.as_deref() != Some(vm_id) || needs_bind {
                        let mut d = d;
                        d.attached_to = Some(vm_id.to_string());
                        if let (true, Some(n)) = (needs_bind, &vm_node) {
                            d.bind_to(n, shared);
                        }
                        disk_writes.push(d);
                    }
                }
                for old in &cur.spec.config.data_disks {
                    if !ids.contains(old)
                        && let Some(d) = self.release_claim_if_unused(&cur, old)
                    {
                        disk_writes.push(d);
                    }
                }
                vm.spec.config.data_disks = ids;
            }
            self.check_paths(&vm.spec.config)?;
            self.check_credential(&project, &vm.spec.config)?;
            Self::check_hugepages(&vm.spec.config)?;
            let (a, b) = (cur.config(), vm.config());
            let fitted = |c: &VmConfig| {
                (
                    c.vcpu_count,
                    c.mem_size_mib,
                    c.hugepages,
                    c.hugepage_size.clone(),
                    c.networks.clone(),
                    c.vfio_devices.clone(),
                    c.numa_policy,
                    c.cpu_policy,
                    c.devices.clone(),
                )
            };
            if fitted(a) != fitted(b) {
                self.refit_placement(&vms, &mut vm, &[])?;
            }
        }
        let mut events = Vec::new();
        if let Some(name) = patch.name
            && name != cur.name
        {
            if name.is_empty() {
                return Err(invalid("name must not be empty"));
            }
            // Names are unique per project, as at create (§7.7).
            if vms
                .values()
                .any(|v| v.id != cur.id && v.name == name && v.project == project)
            {
                return Err(VmManagerError::VmAlreadyExists(name));
            }
            let mut message = format!("renamed from {} to {}", cur.name, name);
            if let Some(d) = self.renamed_root_disk(&cur, &name)? {
                message.push_str(&format!("; root disk now {}", d.name));
                disk_writes.push(d);
            }
            vm.name = name;
            events.push(Event::new(actor, EventKind::Normal, "Renamed", message));
        }
        let renamed = vm.name != cur.name;
        if vm.spec == cur.spec {
            if !renamed {
                return Ok((cur, Vec::new()));
            }
            // Not a spec change: no new generation, nothing to reconcile.
            vm.resource_version += 1;
            let vm = self
                .store
                .commit_vm(Commit {
                    put_vm: Some(&vm),
                    vm_read: Some(&cur),
                    put_disks: disk_writes.iter().collect(),
                    events: events
                        .into_iter()
                        .map(|ev| (event_key("vm", &vm.id), ev))
                        .collect(),
                    ..Default::default()
                })?
                .unwrap_or(vm);
            for d in &disk_writes {
                self.images.cache_disk(d);
            }
            vms.insert(vm.id.clone(), vm.clone());
            self.notify_changed();
            return Ok((vm, Vec::new()));
        }
        let mut bypassed = Vec::new();
        if (delta.running_vms + delta.vcpus + delta.memory_mib > 0 || !delta.devices.is_empty())
            && let Some(p) = self.projects.get(&project)?
        {
            let usage = self.usage_locked(&project, &vms)?;
            self.apply_quotas(&p, &usage, &delta, quota, &mut bypassed, &vms)?;
        }
        vm.generation += 1;
        vm.resource_version += 1;
        events.push(Event::new(
            actor,
            EventKind::Normal,
            "SpecChanged",
            "spec updated",
        ));
        // A NIC added to a placed VM needs its address now, as at create:
        // without one the leader leaves its OVN port out. Placement makes
        // them for a VM placed later.
        let reserve_ips = if vm.status.placement.is_some() {
            self.cluster_nics(&vm)
        } else {
            Vec::new()
        };
        let vm = self
            .store
            .commit_vm(Commit {
                put_vm: Some(&vm),
                vm_read: Some(&cur),
                put_disks: disk_writes.iter().collect(),
                events: events
                    .into_iter()
                    .map(|ev| (event_key("vm", &vm.id), ev))
                    .collect(),
                reserve_ips,
                ..Default::default()
            })?
            .unwrap_or(vm);
        for d in &disk_writes {
            self.images.cache_disk(d);
        }
        vms.insert(vm.id.clone(), vm.clone());
        self.notify_changed();
        self.queue.add(Key::Vm(vm.id.clone()));
        Ok((vm, bypassed))
    }

    /// A disk `vm` stops referencing keeps its claim while `vm`'s instance
    /// has it open (D11); otherwise its `attached_to` is cleared. Returns
    /// the disk record to write, if it changes.
    fn release_claim_if_unused(&self, vm: &Vm, disk_id: &str) -> Option<Disk> {
        if vm
            .status
            .instance
            .as_ref()
            .is_some_and(|i| i.disks.iter().any(|d| d == disk_id))
        {
            return None;
        }
        let mut d = self.images.get_disk(disk_id).ok()?;
        if d.attached_to.as_deref() == Some(vm.id.as_str()) {
            d.attached_to = None;
            Some(d)
        } else {
            None
        }
    }

    /// Add a VFIO device; `device_nodes` is where the project may use all
    /// of the VM's devices then (spec/22-host-topology.md §8.5).
    pub async fn attach_device(
        &self,
        vm_id: &str,
        device_path: String,
        device_nodes: Option<Vec<String>>,
    ) -> Result<Vm, VmManagerError> {
        let vm = self.get_vm(vm_id).await?;
        if vm.config().vfio_devices.contains(&device_path) {
            return Err(VmManagerError::InvalidState {
                current: vm.state(),
                operation: format!("attach_device: {} is already attached", device_path),
            });
        }
        let mut devs = vm.config().vfio_devices.clone();
        devs.push(device_path);
        let patch = VmPatch {
            config: Some(ConfigPatch {
                vfio_devices: Some(devs),
                ..Default::default()
            }),
            device_nodes: Some(device_nodes),
            ..Default::default()
        };
        self.patch_vm(vm_id, patch, QuotaMode::MayExceed, "api", None)
            .await
            .map(|(vm, _)| vm)
    }

    pub async fn detach_device(
        &self,
        vm_id: &str,
        device_path: &str,
    ) -> Result<Vm, VmManagerError> {
        let vm = self.get_vm(vm_id).await?;
        let mut devs = vm.config().vfio_devices.clone();
        let Some(pos) = devs.iter().position(|d| d == device_path) else {
            return Err(VmManagerError::InvalidState {
                current: vm.state(),
                operation: format!("detach_device: {} is not attached", device_path),
            });
        };
        devs.remove(pos);
        let patch = VmPatch {
            config: Some(ConfigPatch {
                vfio_devices: Some(devs),
                ..Default::default()
            }),
            ..Default::default()
        };
        self.patch_vm(vm_id, patch, QuotaMode::MayExceed, "api", None)
            .await
            .map(|(vm, _)| vm)
    }

    /// Attach a data disk; on a running VM it takes effect at the next
    /// launch (`RestartRequired`, §7.3).
    pub async fn attach_disk(&self, vm_id: &str, key: &str) -> Result<Vm, VmManagerError> {
        let vm = self.get_vm(vm_id).await?;
        let d = self
            .images
            .get_disk_in(key, self.tenant_scope(&vm.project))?;
        let mut keys = vm.config().data_disks.clone();
        keys.push(d.id);
        let patch = VmPatch {
            config: Some(ConfigPatch {
                data_disks: Some(keys),
                ..Default::default()
            }),
            ..Default::default()
        };
        self.patch_vm(vm_id, patch, QuotaMode::MayExceed, "api", None)
            .await
            .map(|(vm, _)| vm)
    }

    pub async fn detach_disk(&self, vm_id: &str, key: &str) -> Result<Vm, VmManagerError> {
        let vm = self.get_vm(vm_id).await?;
        let disk = self
            .images
            .get_disk_in(key, self.tenant_scope(&vm.project))?;
        let mut keys = vm.config().data_disks.clone();
        let Some(pos) = keys.iter().position(|d| *d == disk.id) else {
            let msg = if vm.config().root_disk.as_ref() == Some(&disk.id) {
                format!("disk {} is the VM's root disk, not a data disk", disk.name)
            } else {
                format!("disk {} is not attached to this VM", disk.name)
            };
            return Err(VmManagerError::Image(ImageError::invalid_disk(msg)));
        };
        if let Some(op) = self.images.busy_op(&disk.id) {
            return Err(ImageError::Busy(format!("disk {} is busy ({})", disk.name, op)).into());
        }
        keys.remove(pos);
        let patch = VmPatch {
            config: Some(ConfigPatch {
                data_disks: Some(keys),
                ..Default::default()
            }),
            ..Default::default()
        };
        self.patch_vm(vm_id, patch, QuotaMode::MayExceed, "api", None)
            .await
            .map(|(vm, _)| vm)
    }

    /// Add a NIC on one more network, after the others; on a running VM
    /// it takes effect at the next launch (`RestartRequired`, §7.3).
    pub async fn attach_network(
        &self,
        vm_id: &str,
        att: NetworkAttachment,
    ) -> Result<Vm, VmManagerError> {
        let vm = self.get_vm(vm_id).await?;
        let mut nets = vm.config().networks.clone();
        nets.push(att);
        self.set_networks(vm_id, nets).await
    }

    /// Remove the VM's NIC on `key` (an id or name), or with `mac` when it
    /// has more than one there. The others keep their MACs.
    pub async fn detach_network(
        &self,
        vm_id: &str,
        key: &str,
        mac: Option<&str>,
    ) -> Result<Vm, VmManagerError> {
        let vm = self.get_vm(vm_id).await?;
        // A network deleted since still names its NICs by id.
        let id = self
            .find_network(&vm.project, key)
            .map(|n| n.id)
            .unwrap_or_else(|_| key.to_string());
        let mut nets = vm.config().networks.clone();
        let on: Vec<usize> = (0..nets.len())
            .filter(|&i| {
                nets[i].network == id
                    && mac.is_none_or(|m| {
                        nets[i]
                            .mac
                            .as_deref()
                            .is_some_and(|x| x.eq_ignore_ascii_case(m))
                    })
            })
            .collect();
        let pos = match on[..] {
            [i] => i,
            [] => {
                return Err(invalid(match mac {
                    Some(m) => format!("the VM has no NIC with MAC {m} on network {key}"),
                    None => format!("the VM has no NIC on network {key}"),
                }));
            }
            _ => {
                return Err(invalid(format!(
                    "the VM has {} NICs on network {key}: give the MAC of the one to remove",
                    on.len()
                )));
            }
        };
        nets.remove(pos);
        self.set_networks(vm_id, nets).await
    }

    /// Bring NIC `index` of VM `vm_id` up: a fork's NIC, held down until
    /// now (spec/33-agent-sandboxes.md D14). Its node's controller plugs
    /// its port in; one already up is left as it is.
    pub async fn bring_nic_up(&self, vm_id: &str, index: usize) -> Result<Vm, VmManagerError> {
        let vm = self.get_vm(vm_id).await?;
        let mut networks = vm.config().networks.clone();
        let Some(nic) = networks.get_mut(index) else {
            return Err(NetError::Invalid(format!("VM {} has no NIC {index}", vm.name)).into());
        };
        if !nic.down {
            return Ok(vm);
        }
        nic.down = false;
        self.set_networks(&vm.id, networks).await
    }

    /// Bring every NIC of VM `vm_id` held down up in one write, recorded
    /// as `actor`'s: a fork's own once its post-fork hook is done
    /// (spec/33-agent-sandboxes.md D27). How many were held.
    pub async fn bring_held_nics_up(
        &self,
        vm_id: &str,
        actor: &str,
    ) -> Result<usize, VmManagerError> {
        let vm = self.get_vm(vm_id).await?;
        let mut networks = vm.config().networks.clone();
        let held = networks.iter().filter(|n| n.down).count();
        if held == 0 {
            return Ok(0);
        }
        for n in &mut networks {
            n.down = false;
        }
        self.set_networks_as(&vm.id, networks, actor).await?;
        Ok(held)
    }

    async fn set_networks(
        &self,
        vm_id: &str,
        networks: Vec<NetworkAttachment>,
    ) -> Result<Vm, VmManagerError> {
        self.set_networks_as(vm_id, networks, "api").await
    }

    async fn set_networks_as(
        &self,
        vm_id: &str,
        networks: Vec<NetworkAttachment>,
        actor: &str,
    ) -> Result<Vm, VmManagerError> {
        let patch = VmPatch {
            config: Some(ConfigPatch {
                networks: Some(networks),
                ..Default::default()
            }),
            ..Default::default()
        };
        self.patch_vm(vm_id, patch, QuotaMode::MayExceed, actor, None)
            .await
            .map(|(vm, _)| vm)
    }

    // ---- delete (§6.3) ---------------------------------------------------------

    #[allow(dead_code)] // used by the tests through the lib crate
    pub async fn delete_vm(&self, vm_id: &str) -> Result<bool, VmManagerError> {
        self.delete_vm_with(vm_id, false).await
    }

    /// Request deletion. Returns `true` when the VM is already gone (it had
    /// no instance, ports or anything else to clean up), `false` when the
    /// controller finishes it.
    pub async fn delete_vm_with(
        &self,
        vm_id: &str,
        keep_disk: bool,
    ) -> Result<bool, VmManagerError> {
        self.delete_vm_as(vm_id, keep_disk, "api").await
    }

    pub async fn delete_vm_as(
        &self,
        vm_id: &str,
        keep_disk: bool,
        actor: &str,
    ) -> Result<bool, VmManagerError> {
        self.delete_vm_purging(vm_id, keep_disk, false, actor).await
    }

    /// [`Self::delete_vm_as`], and with `purge_disks` the VM's own disks it
    /// deletes are purged from their driver's trash (spec/24-storage.md
    /// S46), recorded as a finalizer.
    pub async fn delete_vm_purging(
        &self,
        vm_id: &str,
        keep_disk: bool,
        purge_disks: bool,
        actor: &str,
    ) -> Result<bool, VmManagerError> {
        let vm = {
            let mut vms = self.vms.write().await;
            let cur = vms
                .get(vm_id)
                .ok_or_else(|| VmManagerError::VmNotFound(vm_id.to_string()))?
                .clone();
            if cur.deletion_requested_at.is_some() {
                return Ok(false);
            }
            if cur.status.migrating().is_some() {
                return Err(VmManagerError::migrating(&cur));
            }
            for id in cur
                .config()
                .root_disk
                .iter()
                .chain(cur.config().data_disks.iter())
            {
                // A create is let finish: its VM's deletion stops new attempts
                // and waits for it (spec/24-storage.md S29).
                if let Some(op) = self.images.busy_op(id)
                    && op != "create"
                {
                    return Err(ImageError::Busy(format!("disk {} is busy ({})", id, op)).into());
                }
            }
            let mut vm = cur;
            vm.deletion_requested_at = Some(tenancy::now());
            vm.finalizers = crate::controller::vm::FINALIZERS
                .iter()
                .filter(|f| !(keep_disk && **f == crate::controller::vm::FINALIZER_OWNED_DISK))
                .map(|f| f.to_string())
                .collect();
            if purge_disks {
                vm.finalizers
                    .push(crate::controller::vm::FINALIZER_PURGE_OWNED_DISKS.to_string());
            }
            vm.resource_version += 1;
            let ev = Event::new(
                actor,
                EventKind::Normal,
                "Deleting",
                if keep_disk {
                    "deletion requested (keeping its root disk)"
                } else {
                    "deletion requested"
                },
            );
            self.put_locked(&mut vms, vm, vec![ev])?
        };
        // Nothing ran: finish now, so a never-started VM is gone at once.
        if vm.status.instance.is_none()
            && vm.status.nics.is_empty()
            && matches!(vm.status.phase, VmPhase::Stopped | VmPhase::Failed)
        {
            let runner = self.runner();
            let unit = runner.unit_active(&vm.id).await;
            let v = vm.clone();
            let seen = tokio::task::spawn_blocking(move || crate::instance::liveness(&v, unit))
                .await
                .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
            if seen.liveness == crate::instance::Liveness::Dead {
                match self.finalize_deletion(&vm).await {
                    Ok(()) => return Ok(true),
                    // A disk's create is still running: the controller finishes.
                    Err(VmManagerError::Image(ImageError::Busy(_))) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        self.queue.add(Key::Vm(vm.id.clone()));
        Ok(false)
    }

    // ---- reads -------------------------------------------------------------

    pub async fn get_vm(&self, vm_id: &str) -> Result<Vm, VmManagerError> {
        self.vm(vm_id)
            .await
            .ok_or_else(|| VmManagerError::VmNotFound(vm_id.to_string()))
    }

    /// The NICs (`<vm id>/<nic>`) on `network` that a node attached on its
    /// own chassis (spec/31-dpu.md §11), so an operator finds them.
    pub async fn host_backend_nics(&self, network: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .vms
            .read()
            .await
            .values()
            .flat_map(|vm| {
                vm.status
                    .nics
                    .iter()
                    .filter(|n| {
                        n.network == network && n.backend == Some(glidex_dpu::Backend::Host)
                    })
                    .map(|n| format!("{}/{}", vm.id, n.nic_index))
                    .collect::<Vec<_>>()
            })
            .collect();
        out.sort();
        out
    }

    pub async fn list_vms(&self) -> Vec<Vm> {
        self.vms.read().await.values().cloned().collect()
    }

    pub fn vm_events(&self, vm_id: &str) -> Result<Vec<Event>, VmManagerError> {
        Ok(self.store.events(&event_key("vm", vm_id))?)
    }

    /// Wait until the VM's reconcile of `generation` is decided (§12.3):
    /// converged or failed, gone (a deletion), or timed out.
    pub async fn wait_converged(&self, vm_id: &str, generation: u64, timeout: Duration) -> Waited {
        let mut rx = self.changed.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let vm = self.vm(vm_id).await;
            match &vm {
                None => return Waited::Gone,
                Some(v)
                    if v.deletion_requested_at.is_none()
                        && v.status.observed_generation >= generation
                        && (v.is_converged() || v.status.phase == VmPhase::Failed) =>
                {
                    return Waited::Decided(Box::new(v.clone()));
                }
                _ => {}
            }
            if tokio::time::timeout_at(deadline, rx.changed())
                .await
                .is_err()
            {
                return Waited::TimedOut(vm.map(Box::new));
            }
        }
    }

    /// Wait until disk `key` has settled (§12.3): made or failed, its
    /// resize and extend-root applied or reported pending. Returns whether
    /// it settled, and the disk (`None` once deleted).
    pub async fn wait_disk(&self, key: &str, timeout: Duration) -> (bool, Option<DiskResponse>) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let Ok(d) = self.images.get_disk(key) else {
                return (true, None);
            };
            let ready = d.conditions.iter().find(|c| c.kind == "Ready");
            let decided_pending = ready.is_some_and(|c| {
                matches!(
                    c.reason.as_str(),
                    "ResizePending"
                        | "ResizeInvalid"
                        | "ExtendRootPending"
                        | "InvalidDisk"
                        | "FileMissing"
                )
            });
            let settled = d.deletion_requested_at.is_none()
                // A move's old copy is removed right after it, or says why.
                && d.left_behind.iter().all(|l| l.failed.is_some())
                && match d.phase {
                    images::DiskPhase::Failed | images::DiskPhase::Missing => true,
                    images::DiskPhase::Ready => {
                        decided_pending
                            || (d.resize.is_none()
                                && d.moving.is_none()
                                && d.extend_root
                                    .is_none_or(|e| e.seq <= d.applied_extend_root_seq))
                    }
                    _ => false,
                };
            if settled || tokio::time::Instant::now() >= deadline {
                return (settled, Some(self.images.disk_response(&d, false)));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Wait (on the change bell) until `look` returns `None`, i.e. the
    /// object is gone, or `timeout` passes; returns the last thing seen.
    pub async fn wait_gone<T>(
        &self,
        timeout: Duration,
        mut look: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = self.changed.subscribe();
        loop {
            rx.borrow_and_update();
            let seen = look()?;
            // The bell, or a slow tick in case a change was missed.
            let tick = tokio::time::Instant::now() + Duration::from_secs(1);
            if tokio::time::timeout_at(deadline.min(tick), rx.changed())
                .await
                .is_err()
                && tokio::time::Instant::now() >= deadline
            {
                return Some(seen);
            }
        }
    }

    pub fn object_events(&self, kind: &str, id: &str) -> Result<Vec<Event>, VmManagerError> {
        Ok(self.store.events(&event_key(kind, id))?)
    }

    /// Set every VM to stopped and wait (tests, and tools that need a
    /// clean host). Not called on shutdown: VMs outlive the control plane.
    pub async fn stop_all(&self, timeout: Duration) {
        let ids: Vec<String> = self.vms.read().await.keys().cloned().collect();
        let mut gens = Vec::new();
        for id in ids {
            if let Ok((vm, _)) = self
                .set_power(
                    &id,
                    PowerState::Stopped,
                    Some(0),
                    QuotaMode::MayExceed,
                    "controller",
                    None,
                )
                .await
            {
                gens.push((id, vm.generation));
            }
        }
        for (id, g) in gens {
            self.wait_converged(&id, g, timeout).await;
        }
    }

    /// `(pending, in_flight)` of the controllers' work queue.
    pub fn queue_stats(&self) -> (usize, usize) {
        self.queue.stats()
    }

    /// Orphans found at startup.
    pub fn orphans(&self) -> Vec<Orphan> {
        self.orphans.lock().unwrap().clone()
    }

    // ---- images and disks (spec/10-images.md) -----------------------------

    pub fn image_catalog(&self, arch: Option<crate::images::catalog::Arch>) -> Vec<CatalogItem> {
        self.images.catalog(arch)
    }

    /// Import the firmware available locally, once per catalog entry
    /// (`ImageManager::auto_import_firmware`); called at startup.
    pub async fn auto_import_firmware(&self) -> Vec<(&'static str, images::AutoImport)> {
        self.images.auto_import_firmware().await
    }

    /// The firmware image VMs of `hypervisor` boot through by default.
    pub fn default_firmware_name(
        &self,
        hypervisor: crate::hypervisor::HypervisorType,
    ) -> Option<String> {
        self.images
            .default_firmware(hypervisor, crate::images::catalog::Arch::host())
            .map(|i| i.name)
    }

    pub fn firmware_catalog(
        &self,
        arch: Option<crate::images::catalog::Arch>,
    ) -> Vec<images::FirmwareCatalogItem> {
        self.images.firmware_catalog(arch)
    }

    /// An image response with the VMs booting through it.
    async fn with_users(&self, mut r: ImageResponse) -> ImageResponse {
        if r.kind != images::ImageKind::Disk {
            r.used_by_vms = Self::boot_image_users(&*self.vms.read().await, &r.id);
        }
        r.copies = self.image_copies(&r.id);
        r
    }

    /// Each node's copy of image `id`, in a cluster.
    fn image_copies(&self, id: &str) -> Vec<images::ImageCopy> {
        let stores = self.datastore_copies(id);
        if self.cluster().is_none() {
            return stores;
        }
        let mut out: Vec<images::ImageCopy> = self
            .image_caches(id)
            .into_iter()
            .map(|(node, row)| images::ImageCopy {
                node_name: self.nodes.get(&node).ok().flatten().map(|n| n.spec.name),
                node,
                ..copy_of_row(row)
            })
            .collect();
        // Copies wanted on chosen nodes, and copies asked to go (§9.2.2).
        if let Ok(img) = self.images.get_image(id) {
            for c in out.iter_mut() {
                c.pinned = img.pinned.contains(&c.node);
                if img.release.contains(&c.node) {
                    c.state = "releasing".into();
                }
            }
            let missing: Vec<&String> = img
                .pinned
                .iter()
                .filter(|p| !out.iter().any(|c| c.node == **p))
                .collect();
            for p in missing {
                out.push(images::ImageCopy {
                    node_name: self.nodes.get(p).ok().flatten().map(|n| n.spec.name),
                    node: p.clone(),
                    state: "wanted".into(),
                    bytes: 0,
                    error: String::new(),
                    pinned: true,
                    datastore: None,
                    datastore_name: None,
                    home: false,
                    raw_sha256: None,
                    derived: false,
                    idle: false,
                });
            }
        }
        out.sort_by(|a, b| a.node_name.cmp(&b.node_name));
        out.extend(stores);
        out
    }

    /// The copies of image `id` in shared datastores (spec/24-storage.md S9).
    fn datastore_copies(&self, id: &str) -> Vec<images::ImageCopy> {
        let db = self.store.database();
        let home = crate::image_settings::read(&db).home;
        self.store_copies(id)
            .into_iter()
            .map(|(ds, row)| images::ImageCopy {
                home: home.as_deref() == Some(ds.as_str()),
                datastore_name: crate::datastore::record::find(&db, &ds)
                    .ok()
                    .flatten()
                    .map(|d| d.name),
                datastore: Some(ds),
                ..copy_of_row(row)
            })
            .collect()
    }

    pub async fn list_images(&self) -> Vec<ImageResponse> {
        let vms = self.vms.read().await;
        self.images
            .list_images()
            .iter()
            .map(|i| {
                let mut r = self.images.image_response(i, false);
                if i.kind != images::ImageKind::Disk {
                    r.used_by_vms = Self::boot_image_users(&vms, &i.id);
                }
                r.copies = self.image_copies(&i.id);
                r
            })
            .collect()
    }

    pub async fn get_image(&self, key: &str) -> Result<ImageResponse, VmManagerError> {
        let img = self.images.get_image(key)?;
        let mgr = self.images.clone();
        let r = blocking(move || Ok(mgr.image_response(&img, true))).await?;
        Ok(self.with_users(r).await)
    }

    /// `POST /images`. With import operations on
    /// ([`VmManager::import_operations_supported`]), a new download is an
    /// `import-image` operation's, started as `actor`'s in the image's own
    /// write (spec/34-operations.md D28, D29), with the kernel a catalog
    /// pull extracts as part of it (O11); a pull answered with the download
    /// already in flight answers its running operation too (D6). The image,
    /// whether it is new, and the operation with whether it is new.
    pub async fn pull_image(
        &self,
        mut req: PullImageRequest,
        actor: &str,
    ) -> Result<(ImageResponse, bool, Option<(crate::operations::Op, bool)>), VmManagerError> {
        // In a cluster: copies on chosen nodes, and their architecture (§9.2.1–2).
        if !req.nodes.is_empty() || req.keep_server_copy == Some(false) {
            if self.cluster().is_none() {
                return Err(ImageError::InvalidImage(
                    "nodes and keep_server_copy are for a cluster".into(),
                )
                .into());
            }
            if req.nodes.is_empty() {
                return Err(ImageError::InvalidImage(
                    "keep_server_copy: false needs nodes to keep the copies".into(),
                )
                .into());
            }
            let nodes: Vec<crate::node::Node> = req
                .nodes
                .iter()
                .map(|n| self.copy_node(n))
                .collect::<Result<_, _>>()?;
            let archs: std::collections::BTreeSet<&str> = nodes
                .iter()
                .map(|n| n.status.features.arch.as_str())
                .filter(|a| !a.is_empty())
                .collect();
            if archs.len() > 1 {
                return Err(ImageError::InvalidImage(format!(
                    "the nodes are of different architectures ({}): pull once per architecture",
                    archs.into_iter().collect::<Vec<_>>().join(", ")
                ))
                .into());
            }
            match (&req.arch, archs.first()) {
                (Some(a), Some(n)) if a != n => {
                    return Err(ImageError::InvalidImage(format!(
                        "arch {a}, but the nodes are {n}"
                    ))
                    .into());
                }
                (None, Some(n)) => req.arch = Some(n.to_string()),
                _ => {}
            }
            req.nodes = nodes.into_iter().map(|n| n.meta.id).collect();
        }
        // A catalog pull brings the image's kernel (spec/23-kernel-boot.md K10).
        let with_kernel = req.with_kernel.unwrap_or(req.catalog.is_some());
        let (name, nodes) = (req.name.clone(), req.nodes.clone());
        // Extracted on this host, or another node of the image's (§10.2).
        if let Some(src) = req
            .kernel_from
            .as_deref()
            .and_then(|k| self.images.get_image(k).ok())
            && let Some(why) = self.extraction_unavailable(src.arch)
        {
            return Err(ImageError::InvalidImage(format!(
                "kernels can't be extracted here: {why}"
            ))
            .into());
        }
        let ops_on = self.import_operations_supported();
        // Whether this pull extracts a kernel, decided before the download is
        // recorded: its operation names the kernel image to come (O11).
        let kernel_for = |img: &images::Image| -> Option<String> {
            if img.kind != images::ImageKind::Disk || !with_kernel {
                return None;
            }
            if let Some(why) = self.extraction_unavailable(img.arch) {
                tracing::info!(image = %img.name, "no kernel extracted: {why}");
                return None;
            }
            Some(uuid::Uuid::new_v4().to_string())
        };
        let mut kernel_id = None;
        let (img, created, op) = self
            .images
            .pull_image_with(req, |img| {
                kernel_id = kernel_for(img);
                ops_on.then(|| Self::new_pull_op(&img.id, kernel_id.clone(), actor))
            })
            .await?;
        if op.is_some() {
            self.operations().wake();
        }
        if created && let Some(kid) = kernel_id {
            let kernel_name = name.map(|n| {
                let mut k = format!("{n}-kernel");
                k.truncate(64);
                k
            });
            let link = op.as_ref().map(|o| (kid.clone(), o.meta.id.clone()));
            let made = match link {
                Some(link) => self
                    .images
                    .pull_kernel_as(&img.id, kernel_name, nodes, Some(link)),
                None => self.images.pull_kernel_from(&img.id, kernel_name, nodes),
            };
            match made {
                Ok((k, _)) => self.queue.add(Key::Image(k.id)),
                Err(e) => tracing::warn!(image = %img.name, "no kernel extracted: {e}"),
            }
        }
        self.queue.add(Key::Image(img.id.clone()));
        // A pull answered with the download in flight answers its operation
        // (D6), if it has one.
        let operation = match op {
            Some(op) => Some((op, true)),
            None if !created && ops_on => self.running_pull(&img)?.map(|o| (o, false)),
            None => None,
        };
        Ok((self.images.image_response(&img, false), created, operation))
    }

    /// A new `import-image` operation of a pull of image `image`, with the
    /// kernel image `kernel` it extracts (O11), started by `actor`.
    pub(crate) fn new_pull_op(
        image: &str,
        kernel: Option<String>,
        actor: &str,
    ) -> crate::operations::Op {
        crate::operations::new_op(
            crate::operations::Work::ImportImage {
                image: image.to_string(),
                kernel,
            },
            crate::operations::image_target(image),
            actor.to_string(),
            crate::operations::Scope::default(),
            None,
            glidex_ops::now_ms(),
        )
    }

    /// Put an image record as is (tests: a project image without an
    /// upload, spec/36-image-service.md).
    #[doc(hidden)]
    pub fn __put_image_for_tests(&self, img: &crate::images::Image) {
        self.images.insert_image_with(img, None).unwrap();
    }

    /// A pull's start as [`VmManager::pull_image`] writes it for a new
    /// download, image `img` (`Downloading`) and, with import operations on,
    /// its operation in one write, and the kernel image named `kernel` a
    /// catalog pull extracts, but without its checks and without starting
    /// the download: for tests of the steps that follow, which play the
    /// download.
    #[doc(hidden)]
    pub fn __start_pull_for_tests(
        &self,
        mut img: images::Image,
        kernel: Option<String>,
        actor: &str,
    ) -> Result<(images::Image, Option<crate::operations::Op>), VmManagerError> {
        let kernel_id = kernel.as_ref().map(|_| uuid::Uuid::new_v4().to_string());
        let op = self
            .import_operations_supported()
            .then(|| Self::new_pull_op(&img.id, kernel_id.clone(), actor));
        img.operation = op.as_ref().map(|o| o.meta.id.clone());
        self.images.insert_image_with(&img, op.as_ref())?;
        if let Some(kid) = kernel_id {
            let link = op.as_ref().map(|o| (kid, o.meta.id.clone()));
            self.images
                .pull_kernel_as(&img.id, kernel, Vec::new(), link)?;
        }
        Ok((img, op))
    }

    /// Whether a pull and its image may name an operation: once every
    /// server has the operations table and keeps the image's `operation`
    /// when it writes the image as the leader (spec/34-operations.md D30,
    /// [`IMPORT_OPERATION_FEATURE_LEVEL`](crate::operations::IMPORT_OPERATION_FEATURE_LEVEL)).
    /// Below that, a pull runs as before, without one. Always on a
    /// standalone host.
    pub fn import_operations_supported(&self) -> bool {
        self.operations_supported()
            && match self.cluster() {
                None => true,
                Some(c) => c.feature_level() >= crate::operations::IMPORT_OPERATION_FEATURE_LEVEL,
            }
    }

    /// Whether OP4's kinds (`detach`, `rotate-ca`, `evacuate`) may be
    /// written: once every server knows them and can decode their rows
    /// (spec/34-operations.md D32,
    /// [`OP4_OPERATIONS_FEATURE_LEVEL`](crate::operations::OP4_OPERATIONS_FEATURE_LEVEL)).
    /// Below that, a detach runs as before, without one. Always on a
    /// standalone host.
    pub fn op4_operations_supported(&self) -> bool {
        self.operations_supported()
            && match self.cluster() {
                None => true,
                Some(c) => c.feature_level() >= crate::operations::OP4_OPERATIONS_FEATURE_LEVEL,
            }
    }

    /// The running operation image `img`'s pull names, if any.
    pub(crate) fn running_pull(
        &self,
        img: &images::Image,
    ) -> Result<Option<crate::operations::Op>, VmManagerError> {
        let Some(id) = &img.operation else {
            return Ok(None);
        };
        Ok(self
            .operations()
            .get(id)
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?
            .filter(|o| o.running()))
    }

    /// The refusal of an action on image `img` that waits for its pull
    /// (spec/34-operations.md D7): `409 conflict`, with the pull's
    /// operation, which the image names while its pull runs; `why` says
    /// what was refused.
    pub(crate) fn image_pulling(img: &images::Image, why: String) -> VmManagerError {
        VmManagerError::ImagePulling {
            message: why,
            operation: img.operation.clone(),
        }
    }

    /// Delete an image (or cancel its download): refused while a disk
    /// depends on it; otherwise a deletion request the image controller
    /// finishes. `None` once gone, else the image still being deleted.
    ///
    /// Deleting an image whose pull runs is that pull's cancel
    /// (spec/34-operations.md D29): its operation is asked to stop, as
    /// `actor`, before the delete is written, so it ends `cancelled`.
    /// Share project image `key` (an id) with `shared_with`, projects of
    /// its tenant (spec/36-image-service.md I3), replacing the list. Only
    /// new VMs and disks are affected: those already made keep their image.
    pub async fn share_image(
        &self,
        key: &str,
        shared_with: Vec<String>,
    ) -> Result<ImageResponse, VmManagerError> {
        let mut img = self.images.get_image(key)?;
        let Some(project) = img.project.clone() else {
            return Err(invalid(format!(
                "{} is a cluster image, which every project may use already: only a project image is shared",
                img.name
            )));
        };
        let same_tenant = self.tenant_scope(&project);
        let mut list: Vec<String> = Vec::new();
        for p in shared_with {
            if p == project || list.contains(&p) {
                continue;
            }
            if !same_tenant(&p) {
                return Err(invalid(format!(
                    "project {p} is not of {project}'s tenant: an image is shared within a tenant only"
                )));
            }
            list.push(p);
        }
        img.shared_with = list;
        self.images.put_image(&img)?;
        Ok(self.images.image_response(&img, false))
    }

    /// Publish project image `key` (an id) as cluster image `name`
    /// (spec/36-image-service.md §4): a new image with the same bytes,
    /// linked where the project image's files are.
    pub async fn publish_image(
        &self,
        key: &str,
        name: &str,
    ) -> Result<ImageResponse, VmManagerError> {
        let images = self.images.clone();
        let (key, name) = (key.to_string(), name.to_string());
        let img = tokio::task::spawn_blocking(move || images.publish_image(&key, &name))
            .await
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))??;
        if let crate::images::ImageSource::Published {
            image_id, project, ..
        } = &img.source
        {
            self.image_event(
                &img.id,
                crate::store::EventKind::Normal,
                "Published",
                format!("from image {image_id} of project {project}"),
            );
        }
        Ok(self.images.image_response(&img, false))
    }

    pub async fn delete_image(
        &self,
        key: &str,
        actor: &str,
    ) -> Result<Option<ImageResponse>, VmManagerError> {
        let img = {
            // Held across the check and the request, so create_vm (which
            // holds the write lock) can't pick it up in between.
            let vms = self.vms.read().await;
            let img = self.images.get_image(key)?;
            let users = Self::boot_image_users(&vms, &img.id);
            if !users.is_empty() {
                return Err(ImageError::InUse(format!(
                    "{} {} is used by VM(s): {}",
                    if img.is_kernel() {
                        "kernel"
                    } else {
                        "firmware"
                    },
                    img.name,
                    users.join(", ")
                ))
                .into());
            }
            let ops = self.operations().clone();
            let ops_on = self.import_operations_supported();
            self.images.request_image_delete_then(key, |img| {
                // The pull of this image, while it runs (its kernel's
                // extraction too, O11); a catalog pull's kernel being
                // deleted leaves its pull running.
                if !ops_on {
                    return Ok(());
                }
                if let Some(op) = ops
                    .running_on(&crate::operations::image_target(&img.id))
                    .map_err(|e| ImageError::Storage(e.to_string()))?
                {
                    ops.cancel(&op.meta.id, actor, glidex_ops::now_ms())
                        .map_err(|e| ImageError::Storage(e.to_string()))?;
                }
                Ok(())
            })?
        };
        // Its kernel records that never got ready go with it: a pull's
        // kernel is part of its operation (spec/34-operations.md O11), so
        // a cancel leaves no failed kernel behind. A ready kernel stays.
        let mut kernels = Vec::new();
        if !img.is_kernel() {
            for k in self.images.list_images() {
                let from_it = matches!(
                    &k.source,
                    images::ImageSource::Extracted { image_id, disk_id: None, .. } if *image_id == img.id
                );
                if from_it
                    && k.status != images::ImageStatus::Ready
                    && k.deletion_requested_at.is_none()
                    && self.images.request_image_delete(&k.id).is_ok()
                {
                    kernels.push(k.id);
                }
            }
        }
        self.reconcile_now(Key::Image(img.id.clone())).await?;
        for k in kernels {
            self.reconcile_now(Key::Image(k)).await?;
        }
        Ok(self
            .images
            .get_image(&img.id)
            .ok()
            .map(|i| self.images.image_response(&i, false)))
    }

    pub fn list_disks(&self) -> Vec<DiskResponse> {
        self.images
            .list_disks()
            .iter()
            .map(|d| self.images.disk_response(d, false))
            .collect()
    }

    /// Ids of the disks attached to a VM, from the records alone (no
    /// per-disk response or file check).
    pub fn attached_disk_ids(&self, vm_id: &str) -> std::collections::BTreeSet<String> {
        self.images
            .list_disks()
            .into_iter()
            .filter(|d| d.attached_to.as_deref() == Some(vm_id))
            .map(|d| d.id)
            .collect()
    }

    /// Which projects share `project`'s tenant: the scope disk names are
    /// unique and resolved in (spec/19-tenancy.md D24).
    pub fn tenant_scope(&self, project: &str) -> impl Fn(&str) -> bool + use<> {
        let all = self.projects.list().unwrap_or_default();
        let tenant = all
            .iter()
            .find(|p| p.id == project)
            .map(|p| p.tenant_id.clone());
        let ids: std::collections::HashSet<String> = all
            .into_iter()
            .filter(|p| Some(&p.tenant_id) == tenant.as_ref())
            .map(|p| p.id)
            .collect();
        let me = project.to_string();
        move |p: &str| p == me || ids.contains(p)
    }

    /// Disk `key` (id, or a name in `project`'s tenant), as the API shows it.
    pub async fn get_disk_for(
        &self,
        project: &str,
        key: &str,
    ) -> Result<DiskResponse, VmManagerError> {
        let d = self.images.get_disk_in(key, self.tenant_scope(project))?;
        let mgr = self.images.clone();
        Ok(blocking(move || Ok(mgr.disk_response(&d, true))).await?)
    }

    pub async fn get_disk(&self, key: &str) -> Result<DiskResponse, VmManagerError> {
        let d = self.images.get_disk(key)?;
        let mgr = self.images.clone();
        Ok(blocking(move || Ok(mgr.disk_response(&d, true))).await?)
    }

    /// Create a disk in the default project (embedding and tests).
    pub async fn create_disk(
        &self,
        req: CreateDiskRequest,
    ) -> Result<DiskResponse, VmManagerError> {
        let project = self.default_project_id();
        self.create_disk_in(&project, req, QuotaMode::MayExceed)
            .await
            .map(|(d, _)| d)
    }

    /// What a pending disk will take, for quotas: its requested size, else
    /// its image's size or the default root size.
    fn estimated_size(&self, d: &Disk) -> u64 {
        self.images.estimated_size(d)
    }

    /// Create a disk in `project`, checking its `disk_gib` quota. The disk
    /// is recorded pending; the disk controller makes its file
    /// (spec/12-reconciliation.md §10.1).
    pub async fn create_disk_in(
        &self,
        project: &str,
        mut req: CreateDiskRequest,
        quota: QuotaMode,
    ) -> Result<(DiskResponse, Vec<QuotaOverrun>), VmManagerError> {
        let p = self
            .projects
            .get(project)?
            .ok_or_else(|| TenancyError::NotFound(project.to_string()))?;
        req.project = Some(project.to_string());
        // Bound to a node by id or name, like a VM's pin; stored as the id,
        // which is what `is_local_disk` compares (spec/24-storage.md §15).
        if let Some(want) = &req.node {
            req.node = Some(self.resolve_node(want)?);
        }
        // The VM lock serializes quota checks with VM creation.
        let vms = self.vms.write().await;
        let disk = self
            .images
            .new_disk_record(&req, self.tenant_scope(project))?;
        let usage = self.usage_locked(project, &vms)?;
        let mut bypassed = Vec::new();
        let delta = Delta {
            disk_gib: gib_ceil(self.estimated_size(&disk)),
            ..Default::default()
        };
        self.apply_quotas(&p, &usage, &delta, quota, &mut bypassed, &vms)?;
        self.store.commit(Commit {
            put_disks: vec![&disk],
            events: vec![(
                event_key("disk", &disk.id),
                Event::new(
                    "api",
                    EventKind::Normal,
                    "Created",
                    "disk recorded; its file is made next",
                ),
            )],
            ..Default::default()
        })?;
        self.images.cache_disk(&disk);
        drop(vms);
        self.queue.add(Key::Disk(disk.id.clone()));
        Ok((self.images.disk_response(&disk, false), bypassed))
    }

    /// Whether a live instance (or a VM being launched) has disk `id` open:
    /// then it is not resized or edited (§10.1).
    pub(crate) fn disk_in_use(vms: &HashMap<String, Vm>, id: &str) -> Option<String> {
        vms.values()
            .find(|vm| {
                vm.status
                    .instance
                    .as_ref()
                    .is_some_and(|i| i.disks.iter().any(|d| d == id))
                    || (matches!(vm.status.phase, VmPhase::Provisioning | VmPhase::Starting)
                        && (vm.config().root_disk.as_deref() == Some(id)
                            || vm.config().data_disks.iter().any(|d| d == id)))
            })
            .map(|vm| vm.name.clone())
    }

    /// Mark a disk busy for `op`, refusing while a live instance has it
    /// open. Holds the VM read lock while checking, so a launch (which
    /// records the instance's disks under the write lock) cannot slip in
    /// between the check and the mark.
    pub(crate) async fn begin_disk_op(
        &self,
        key: &str,
        op: &'static str,
    ) -> Result<(Disk, images::BusyGuard), VmManagerError> {
        let vms = self.vms.read().await;
        let disk = self.images.get_disk(key)?;
        if let Some(vm) = Self::disk_in_use(&vms, &disk.id) {
            return Err(ImageError::InUse(format!(
                "disk {} is in use by VM {}; stop it first",
                disk.name, vm
            ))
            .into());
        }
        let guard = self.images.begin(&disk.id, op)?;
        Ok((disk, guard))
    }

    pub async fn resize_disk(
        &self,
        key: &str,
        req: ResizeDiskRequest,
    ) -> Result<DiskResponse, VmManagerError> {
        self.resize_disk_with(key, req, QuotaMode::MayExceed)
            .await
            .map(|(d, _)| d)
    }

    /// Resize a disk (a spec write, §10.1), checking its project's
    /// `disk_gib` quota on growth and, for a shrink, that it would not cut
    /// into a partition. Applied by the disk controller once no instance
    /// has the disk open.
    pub async fn resize_disk_with(
        &self,
        key: &str,
        req: ResizeDiskRequest,
        quota: QuotaMode,
    ) -> Result<(DiskResponse, Vec<QuotaOverrun>), VmManagerError> {
        let size = requested_size(req.size_gib, req.size_bytes)?
            .ok_or_else(|| ImageError::invalid_disk("give size_gib or size_bytes"))?;
        let current = self.images.get_disk(key)?;
        if current.deletion_requested_at.is_some() {
            return Err(
                ImageError::InUse(format!("disk {} is being deleted", current.name)).into(),
            );
        }
        if current.moving.is_some() {
            return Err(self.disk_moving(&current));
        }
        if !matches!(
            current.phase,
            images::DiskPhase::Ready | images::DiskPhase::Resizing
        ) {
            return Err(ImageError::NotReady(format!(
                "disk {} is {:?}",
                current.name, current.phase
            ))
            .into());
        }
        let mut bypassed = Vec::new();
        let grow = gib_ceil(size).saturating_sub(gib_ceil(current.size_bytes));
        if grow > 0
            && let Some(p) = self.projects.get(&current.project)?
        {
            let vms = self.vms.read().await;
            let usage = self.usage_locked(&current.project, &vms)?;
            self.apply_quotas(
                &p,
                &usage,
                &Delta {
                    disk_gib: grow,
                    ..Default::default()
                },
                quota,
                &mut bypassed,
                &vms,
            )?;
        }
        // Answered early only where the file is: elsewhere the disk's node
        // checks it and reports `ResizeInvalid` (spec/24-storage.md §8.2).
        if size < current.size_bytes && self.is_local_disk(&current) {
            let (mgr, d) = (self.images.clone(), current.clone());
            let (min, _) = blocking(move || mgr.shrink_minimum(&d)).await?;
            if size < min {
                return Err(ImageError::InvalidDisk {
                    message: format!(
                        "{} bytes would cut into a partition; the minimum is {} bytes",
                        size, min
                    ),
                    details: serde_json::json!({ "min_size_bytes": min }),
                }
                .into());
            }
        }
        let mut disk = current;
        disk.resize = (size != disk.size_bytes).then_some(images::ResizeSpec {
            size_bytes: size,
            extend_root: req.extend_root,
        });
        self.store.commit(Commit {
            put_disks: vec![&disk],
            events: vec![(
                event_key("disk", &disk.id),
                Event::new(
                    "api",
                    EventKind::Normal,
                    "ResizeRequested",
                    format!("size {} bytes", size),
                ),
            )],
            ..Default::default()
        })?;
        self.images.cache_disk(&disk);
        self.queue.add(Key::Disk(disk.id.clone()));
        Ok((self.images.disk_response(&disk, false), bypassed))
    }

    /// Request a root-partition extend (a one-shot action, D19): bumps the
    /// disk's `extend_root.seq`. A disk without a growable root partition
    /// is refused here.
    pub async fn extend_root(
        &self,
        key: &str,
        mode: ExtendMode,
    ) -> Result<DiskResponse, VmManagerError> {
        let current = self.images.get_disk(key)?;
        if current.moving.is_some() {
            return Err(self.disk_moving(&current));
        }
        if current.phase != images::DiskPhase::Ready || current.deletion_requested_at.is_some() {
            return Err(ImageError::NotReady(format!(
                "disk {} is {:?}",
                current.name, current.phase
            ))
            .into());
        }
        // As for a shrink: elsewhere the disk's node checks it and reports
        // `ExtendRootFailed` (spec/24-storage.md §8.2).
        if self.is_local_disk(&current) {
            let (mgr, d) = (self.images.clone(), current.clone());
            blocking(move || {
                let path = mgr.disk_path(&d);
                let table = images::partition::read_table(&path, d.format, d.size_bytes)?
                    .ok_or_else(|| ImageError::invalid_disk("disk has no partition table"))?;
                images::partition::growable_root(&table).map(|_| ())
            })
            .await?;
        }
        let mut disk = current;
        let seq = disk
            .extend_root
            .map(|e| e.seq)
            .unwrap_or(0)
            .max(disk.applied_extend_root_seq)
            + 1;
        disk.extend_root = Some(images::ExtendRootSpec { mode, seq });
        self.store.commit(Commit {
            put_disks: vec![&disk],
            events: vec![(
                event_key("disk", &disk.id),
                Event::new(
                    "api",
                    EventKind::Normal,
                    "ExtendRootRequested",
                    format!("{:?}, request {}", mode, seq),
                ),
            )],
            ..Default::default()
        })?;
        self.images.cache_disk(&disk);
        self.queue.add(Key::Disk(disk.id.clone()));
        Ok(self.images.disk_response(&disk, false))
    }

    /// Delete a disk: refused while a VM claims it; otherwise a deletion
    /// request the disk controller finishes (its record, then its file).
    /// Returns once it is gone, unless an operation on it is running.
    pub async fn delete_disk(&self, key: &str) -> Result<(), VmManagerError> {
        self.delete_disk_purging(key, false).await
    }

    /// [`Self::delete_disk`], and with `purge` its storage is purged from
    /// the driver's trash too (spec/24-storage.md S46); asked of a disk
    /// already being deleted, it is added.
    pub async fn delete_disk_purging(&self, key: &str, purge: bool) -> Result<(), VmManagerError> {
        let disk = {
            // Write lock: no VM may claim the disk while it goes away.
            let vms = self.vms.write().await;
            let disk = self.images.get_disk(key)?;
            if let Some(vm) = Self::disk_claimed_by(&vms, &disk.id, None) {
                return Err(ImageError::InUse(format!(
                    "disk {} is attached to VM {}; detach it or delete the VM first",
                    disk.name, vm
                ))
                .into());
            }
            // Not while it moves (spec/34-operations.md O9): its move ends
            // first, as a migrating VM's migration does; nor while the
            // operation of a move that has just ended hasn't (it would end
            // as if the disk had gone before the move did).
            self.running_move(&disk, None, self.operations_supported())?;
            // A create is let finish, then the disk controller deletes the
            // disk instead of trying again (spec/24-storage.md S29). A
            // deletion already running is what is asked for.
            if let Some(op) = self.images.busy_op(&disk.id)
                && op != "create"
                && op != "delete"
            {
                return Err(
                    ImageError::Busy(format!("disk {} is busy ({})", disk.name, op)).into(),
                );
            }
            let mut d = disk;
            d.deletion_requested_at.get_or_insert(tenancy::now());
            d.purge |= purge;
            self.images.put_disk(&d)?;
            d
        };
        // Asked again while its storage can't be removed: try now, if this
        // node works on it, not when its wait is up (S42).
        self.disk_retry.lock().unwrap().remove(&disk.id);
        self.reconcile_now(Key::Disk(disk.id.clone())).await?;
        // The write above queued the disk too, so the controller's worker
        // may have begun the try first: the answer is that one's.
        let give_up = tokio::time::Instant::now() + Duration::from_secs(60);
        while self.images.busy_op(&disk.id) == Some("delete")
            && tokio::time::Instant::now() < give_up
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// Drop the record of deleted disk `id`, whose storage couldn't be
    /// removed, and leave that storage where it is (spec/24-storage.md
    /// S45). What was left is logged and returned: nothing in glidex names
    /// it from here on.
    pub async fn abandon_disk(&self, id: &str) -> Result<String, VmManagerError> {
        // Not under a try of this node's: it may be removing it right now.
        let give_up = tokio::time::Instant::now() + Duration::from_secs(60);
        let _guard = loop {
            match self.images.begin(id, "delete") {
                Ok(g) => break g,
                Err(e) if tokio::time::Instant::now() >= give_up => return Err(e.into()),
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        let disk = self.images.get_disk(id)?;
        if !crate::controller::disk::delete_failed(&disk) {
            return Err(ImageError::InUse(if disk.deletion_requested_at.is_some() {
                format!(
                    "disk {}'s deletion hasn't failed; its storage may still be removed",
                    disk.name
                )
            } else {
                format!("disk {} is not being deleted; delete it first", disk.name)
            })
            .into());
        }
        let mut left = self.images.storage_name(&disk);
        // And what its moves left, which nothing names once it is gone.
        for l in &disk.left_behind {
            left.push_str(&format!(
                "; on datastore {}: {}",
                self.datastore_name(&l.datastore),
                self.images.storage_name(&disk.at_left_behind(l))
            ));
        }
        self.store.commit(Commit {
            delete_disks: vec![disk.id.as_str()],
            ..Default::default()
        })?;
        let _ = self.store.delete_events(&event_key("disk", &disk.id));
        self.images.uncache_disk(&disk.id);
        self.disk_retry.lock().unwrap().remove(&disk.id);
        tracing::warn!(
            disk = %disk.name,
            id = %disk.id,
            project = %disk.project,
            datastore = %disk.datastore,
            "gave up on a deleted disk's storage; left behind: {left}"
        );
        Ok(left)
    }

    // ---- networks -----------------------------------------------------

    /// A NIC bound to vfio-pci for a DPDK uplink must not also be passed
    /// through to a VM (spec §8.3). Without netd there are no uplinks.
    /// The addresses of this host's OVS-DPDK uplinks, from netd.
    fn dpdk_uplink_bdfs(&self) -> std::collections::BTreeSet<String> {
        self.netd
            .call::<Vec<glidex_netd::proto::UplinkResult>>(Op::ListUplinks)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|u| match u.record.spec.kind {
                glidex_ovs::uplink::UplinkKind::Dpdk { pci, .. } => Some(pci.to_ascii_lowercase()),
                _ => None,
            })
            .collect()
    }

    /// This host's full topology (spec/22-host-topology.md §3.2): its node
    /// record's summary (OVS-DPDK's share and the reserved CPUs applied)
    /// and the PCIe tree read now.
    pub fn local_topology(&self) -> crate::topology::TopologyTree {
        let summary = self
            .nodes
            .get(&self.local_node_id())
            .ok()
            .flatten()
            .and_then(|n| n.status.topology)
            .or_else(crate::topology::read)
            .unwrap_or_default();
        let mut tree =
            crate::topology::read_tree(summary, self.dpdk_uplink_bdfs(), |g| self.held_groups(g));
        let keep = self.devices_to_keep_on(&tree);
        tree.warn_power_save(&keep);
        let acs = self.acs_above(&tree.on_vfio());
        tree.warn_acs(&acs.off);
        tree.apply_p2p(&acs);
        let trusted = self.devices_to_trust(&tree);
        if !trusted.is_empty()
            && let Ok(vms) = self.vms.try_read()
        {
            let held = self.held_here(&vms);
            drop(vms);
            let off = acs.off.iter().map(|p| p.address.clone()).collect();
            let plan = tree.switch_p2p_plan(&held, &trusted, &off);
            tree.apply_switch_p2p(&plan);
        }
        tree
    }

    /// The devices of `tree` whose ATS this node trusts (H33, §5.3b).
    fn devices_to_trust(
        &self,
        tree: &crate::topology::TopologyTree,
    ) -> std::collections::BTreeSet<String> {
        tree.to_trust(&self.pools_on_this_node(), &self.pci_file.load().exclude)
    }

    /// This node's VMs that are launching or running (they have an
    /// instance), each with its name and its VFIO devices' addresses
    /// (spec/22-host-topology.md §5.3b).
    fn held_here(&self, vms: &HashMap<String, Vm>) -> Vec<(String, Vec<String>)> {
        vms.values()
            .filter(|v| self.is_local(v))
            .filter_map(|v| {
                let inst = v.status.instance.as_ref()?;
                let addresses: Vec<String> = inst
                    .vfio_devices
                    .iter()
                    .map(|d| crate::scheduler::pci_address(d))
                    .collect();
                (!addresses.is_empty()).then(|| (v.name.clone(), addresses))
            })
            .collect()
    }

    /// spec/22-host-topology.md H34, §5.3b: have netd turn Direct
    /// Translated P2P on for the pairs this node's VMs hold, counting
    /// `launching` (its name and devices) as holding them already and
    /// leaving out the VM `gone`. Does nothing on a node without a
    /// `switch_p2p` pool: the next report clears what was set before.
    pub(crate) async fn sync_switch_p2p(
        &self,
        launching: Option<(String, Vec<String>)>,
        gone: Option<&str>,
    ) {
        if !self.pools_on_this_node().iter().any(|p| p.switch_p2p) {
            return;
        }
        let mut held = {
            let vms = self.vms.read().await;
            let skip: Vec<&str> = vms
                .values()
                .filter(|v| Some(v.id.as_str()) == gone)
                .map(|v| v.name.as_str())
                .collect();
            let mut h = self.held_here(&vms);
            h.retain(|(name, _)| {
                !skip.contains(&name.as_str()) && launching.as_ref().is_none_or(|(l, _)| l != name)
            });
            h
        };
        held.extend(launching.map(|(name, devices)| {
            let addresses = devices
                .iter()
                .map(|d| crate::scheduler::pci_address(d))
                .collect();
            (name, addresses)
        }));
        let Some(me) = self.me.upgrade() else {
            return;
        };
        let _ = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(tree) = me.switch_p2p_tree.get() {
                return me.set_switch_p2p(tree, &held);
            }
            let summary = me
                .nodes
                .get(&me.local_node_id())
                .ok()
                .flatten()
                .and_then(|n| n.status.topology)
                .unwrap_or_default();
            let tree =
                crate::topology::read_tree(summary, me.dpdk_uplink_bdfs(), |g| me.held_groups(g));
            me.set_switch_p2p(&tree, &held);
        })
        .await;
    }

    /// Send netd the ports that `held`'s pairs need (§5.3b), reading the
    /// ACS and ATS above `tree`'s devices first. No trusted device here:
    /// the empty set, which puts back anything set before.
    fn set_switch_p2p(&self, tree: &crate::topology::TopologyTree, held: &[(String, Vec<String>)]) {
        let trusted = self.devices_to_trust(tree);
        let ports: Vec<String> = if trusted.is_empty() {
            Vec::new()
        } else {
            let mut tree = tree.clone();
            let acs = self.acs_above(&tree.on_vfio());
            tree.apply_p2p(&acs);
            let off = acs.off.iter().map(|p| p.address.clone()).collect();
            let plan = tree.switch_p2p_plan(held, &trusted, &off);
            for b in &plan.blocked {
                tracing::debug!(vm = %b.vm, "{} to {} stays via the root complex: {}", b.from, b.to, b.reason);
            }
            plan.ports.into_keys().collect()
        };
        let wanted = !ports.is_empty();
        match self
            .netd
            .call::<glidex_ovs::acs::DtReport>(Op::SwitchP2p { ports })
        {
            Ok(r) => {
                for (port, why) in &r.failed {
                    tracing::warn!("Direct Translated P2P on {port}: {why}");
                }
            }
            Err(e) if wanted => tracing::warn!("switch-local P2P: {e}"),
            // An older netd, or none: nothing it set to put back.
            Err(e) => tracing::debug!("switch-local P2P: {e}"),
        }
    }

    /// The ports above `addresses` whose ACS is off (H30), with what they
    /// and the devices do with translated requests (H31), from netd: only
    /// root reads a port's extended configuration. Without netd, or with
    /// one older than the op, none known.
    fn acs_above(&self, addresses: &[String]) -> glidex_ovs::acs::AcsReport {
        if addresses.is_empty() {
            return Default::default();
        }
        match self.netd.call::<glidex_ovs::acs::AcsReport>(Op::AcsAbove {
            addresses: addresses.to_vec(),
        }) {
            Ok(r) => {
                for (at, why) in &r.failed {
                    tracing::debug!("reading the ACS or ATS of {at}: {why}");
                }
                r
            }
            Err(e) => {
                tracing::debug!("reading ACS above the devices on vfio-pci: {e}");
                Default::default()
            }
        }
    }

    /// IOMMU groups among `groups` that a process other than this host's
    /// glidex VMs has open, and by whom (spec/22-host-topology.md §5.1). netd
    /// reads every process; VMs of glidex run as this user. Without netd:
    /// none known.
    pub(crate) fn held_groups(&self, groups: &[String]) -> BTreeMap<String, String> {
        let me = nix::unistd::geteuid().as_raw();
        let held: BTreeMap<String, Vec<glidex_ovs::vfio::Holder>> =
            match self.netd.call(Op::DeviceHolders {
                groups: groups.to_vec(),
            }) {
                Ok(v) => serde_json::from_value(v).unwrap_or_default(),
                Err(_) => return BTreeMap::new(),
            };
        held.into_iter()
            .filter_map(|(g, hs)| {
                let others: Vec<String> = hs
                    .iter()
                    .filter(|h| h.uid != me)
                    .map(|h| h.to_string())
                    .collect();
                (!others.is_empty()).then(|| (g, others.join(", ")))
            })
            .collect()
    }

    /// Bind this node's devices of `prepare: true` pools that aren't
    /// ready to `vfio-pci` (spec/22-host-topology.md §5.3, §9.1), then
    /// report. A device netd refuses stays not ready; the pool is short of
    /// it and the warning says why.
    pub fn prepare_pools(&self) {
        let file = self.pci_file.load_full();
        let pools: Vec<_> = self
            .pools_on_this_node()
            .into_iter()
            .filter(|p| p.prepare)
            .collect();
        if pools.is_empty() {
            return;
        }
        let mut prepared = 0;
        for (address, bar_mib) in self.local_topology().to_prepare(&pools, &file.exclude) {
            let r = self
                .netd
                .call::<serde_json::Value>(Op::PrepareDevice {
                    rescan: false,
                    address: address.clone(),
                    bar_mib,
                })
                .map_err(VmManagerError::Network);
            match r {
                Ok(_) => {
                    tracing::info!("prepared {address} for its pool");
                    prepared += 1;
                }
                Err(e) => tracing::warn!("preparing {address} for its pool: {e}"),
            }
        }
        if prepared > 0
            && let Err(e) = self.report_self()
        {
            tracing::warn!("reporting this node after preparing pool devices: {e}");
        }
    }

    /// The pools in force on this node, with this host's `overrides`
    /// applied (spec/22-host-topology.md H23).
    fn pools_on_this_node(&self) -> Vec<crate::config::PciPool> {
        let me = self.local_node_id();
        let name = self
            .nodes
            .get(&me)
            .ok()
            .flatten()
            .map(|n| n.spec.name)
            .unwrap_or_default();
        self.pci_file
            .load()
            .pools_here(&self.pci_pools())
            .into_iter()
            .filter(|p| p.nodes.is_empty() || p.nodes.iter().any(|n| *n == me || *n == name))
            .collect()
    }

    /// The devices of `tree` this node keeps at D0
    /// (spec/22-host-topology.md H28, §5.3a).
    fn devices_to_keep_on(&self, tree: &crate::topology::TopologyTree) -> Vec<String> {
        tree.to_keep_on(&self.pools_on_this_node(), &self.pci_file.load().exclude)
    }

    /// Have netd keep exactly `tree`'s devices to keep at D0, putting back
    /// any it kept before (§5.3a). Whether it wrote anything, so the
    /// caller reads the tree again.
    fn keep_devices_on(&self, tree: &crate::topology::TopologyTree) -> bool {
        let addresses = self.devices_to_keep_on(tree);
        let wanted = !addresses.is_empty();
        match self
            .netd
            .call::<glidex_ovs::power::KeepReport>(Op::KeepDevicesOn { addresses })
        {
            Ok(r) => {
                for (what, why) in &r.failed {
                    tracing::warn!("keeping {what} at D0: {why}");
                }
                !r.written.is_empty() || !r.restored.is_empty()
            }
            // Without netd there is nothing kept to put back.
            Err(e) if wanted => {
                tracing::warn!("keeping pool devices at D0: {e}");
                false
            }
            Err(e) => {
                tracing::debug!("keeping no device at D0: {e}");
                false
            }
        }
    }

    /// `prepare` or `release` this host's PCI device `address` through
    /// netd (spec/22-host-topology.md §5.3).
    pub fn local_device_op(
        &self,
        address: &str,
        op: &str,
    ) -> Result<serde_json::Value, VmManagerError> {
        let r = device_op_on(&self.netd, address, op)?;
        self.after_device_op(op);
        Ok(r)
    }

    /// Readiness changed: pools see it at once (§9). New VFs of a
    /// `prepare: true` pool are bound first (§10.1).
    fn after_device_op(&self, op: &str) {
        // Reading the DPU changes nothing to report.
        if op.starts_with("dpu-") {
            return;
        }
        if op.starts_with("sriov-") {
            self.prepare_pools();
        }
        if let Err(e) = self.report_self() {
            tracing::warn!("reporting this node after a device {op}: {e}");
        }
    }

    /// `prepare` or `release` node `id`'s device `address`: here, or on that
    /// node over the cluster's node API (`/cluster/v1/devices/...`).
    pub async fn node_device_op(
        &self,
        id: &str,
        address: &str,
        op: &str,
    ) -> Result<serde_json::Value, VmManagerError> {
        if id == self.local_node_id() {
            let (netd, a, o) = (self.netd.clone(), address.to_string(), op.to_string());
            let r = tokio::task::spawn_blocking(move || device_op_on(&netd, &a, &o))
                .await
                .map_err(|e| VmManagerError::Network(NetError::Unavailable(e.to_string())))??;
            self.after_device_op(op);
            return Ok(r);
        }
        let unavailable = |m: String| VmManagerError::Network(NetError::Unavailable(m));
        let cluster = self
            .cluster()
            .ok_or_else(|| unavailable("this host is not part of a cluster".into()))?;
        let node = self
            .nodes
            .get(id)
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?
            .ok_or_else(|| VmManagerError::Network(NetError::NotFound(format!("node {id}"))))?;
        let addr = node
            .status
            .advertise
            .ok_or_else(|| unavailable(format!("node {} has no address", node.spec.name)))?;
        let r = cluster
            .client
            .request_timeout(
                crate::cluster::net::Target::node(&node.meta.id, addr),
                hyper::Method::POST,
                &format!("/cluster/v1/devices/{address}/{op}"),
                &[],
                bytes::Bytes::new(),
                std::time::Duration::from_secs(60),
            )
            .await
            .map_err(|e| unavailable(format!("node {}: {e}", node.spec.name)))?;
        let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap_or_default();
        if r.status.is_success() {
            return Ok(body);
        }
        // The node's netd refused: pass its answer on.
        Err(VmManagerError::Network(NetError::Netd(
            glidex_netd::proto::ErrorBody {
                code: body["error"].as_str().unwrap_or("unavailable").to_string(),
                message: format!(
                    "node {}: {}",
                    node.spec.name,
                    body["message"].as_str().unwrap_or("no answer")
                ),
                details: serde_json::Value::Null,
            },
        )))
    }

    /// Node `id`'s full topology: this host's, or read on that node over
    /// the cluster's node API (`/cluster/v1/topology`).
    pub async fn node_topology(
        &self,
        id: &str,
    ) -> Result<crate::topology::TopologyTree, VmManagerError> {
        if id == self.local_node_id() {
            return Ok(self.local_topology());
        }
        let unavailable = |m: String| VmManagerError::Network(NetError::Unavailable(m));
        let cluster = self
            .cluster()
            .ok_or_else(|| unavailable("this host is not part of a cluster".into()))?;
        let node = self
            .nodes
            .get(id)
            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?
            .ok_or_else(|| VmManagerError::Network(NetError::NotFound(format!("node {id}"))))?;
        let addr = node
            .status
            .advertise
            .ok_or_else(|| unavailable(format!("node {} has no address", node.spec.name)))?;
        let r = cluster
            .client
            .request_timeout(
                crate::cluster::net::Target::node(&node.meta.id, addr),
                hyper::Method::GET,
                "/cluster/v1/topology",
                &[],
                bytes::Bytes::new(),
                std::time::Duration::from_secs(10),
            )
            .await
            .map_err(|e| unavailable(format!("node {}: {e}", node.spec.name)))?;
        if !r.status.is_success() {
            return Err(unavailable(format!(
                "node {} answered {}",
                node.spec.name, r.status
            )));
        }
        serde_json::from_slice(&r.body).map_err(|e| unavailable(e.to_string()))
    }

    fn refuse_dpdk_uplink_devices(&self, devices: &[String]) -> Result<(), VmManagerError> {
        if devices.is_empty() {
            return Ok(());
        }
        let Ok(uplinks) = self
            .netd
            .call::<Vec<glidex_netd::proto::UplinkResult>>(Op::ListUplinks)
        else {
            return Ok(());
        };
        for dev in devices {
            let bdf = dev.rsplit('/').next().unwrap_or(dev);
            if let Some(u) = uplinks.iter().find(|u| {
                matches!(&u.record.spec.kind, glidex_ovs::uplink::UplinkKind::Dpdk { pci, .. } if pci == bdf)
            }) {
                return Err(NetError::Conflict(format!(
                    "{} is the DPDK uplink '{}' of bridge '{}'",
                    bdf, u.record.spec.name, u.record.spec.bridge
                ))
                .into());
            }
        }
        Ok(())
    }

    pub fn list_networks(&self) -> Result<Vec<Network>, VmManagerError> {
        Ok(self.networks.list()?)
    }

    /// By id.
    pub fn get_network(&self, id: &str) -> Result<Network, VmManagerError> {
        Ok(self
            .networks
            .get(id)?
            .ok_or_else(|| NetError::NotFound(id.to_string()))?)
    }

    /// Network `key` as `project` sees it (spec/19-tenancy.md D24): its id,
    /// or a name: of a host network, or of a project network in the
    /// project's tenant.
    pub fn find_network(&self, project: &str, key: &str) -> Result<Network, VmManagerError> {
        self.find_network_in(key, self.tenant_scope(project))
    }

    /// Network `key`: its id, or the name of one network among the host
    /// networks and the project networks of the projects `in_scope` accepts
    /// (`409 ambiguous` when several have it).
    pub fn find_network_in(
        &self,
        key: &str,
        in_scope: impl Fn(&str) -> bool,
    ) -> Result<Network, VmManagerError> {
        if let Some(n) = self.networks.get(key)? {
            return Ok(n);
        }
        let all = self.networks.list()?;
        let mut named = all
            .into_iter()
            .filter(|n| n.name == key && n.project.as_deref().is_none_or(&in_scope));
        match (named.next(), named.next()) {
            (Some(n), None) => Ok(n),
            (Some(_), Some(_)) => Err(NetError::Ambiguous(format!(
                "more than one network is named {key}: give its id"
            ))
            .into()),
            (None, _) => Err(NetError::NotFound(key.to_string()).into()),
        }
    }

    /// Why `name` can't be a new network's: a host network has it, or (for
    /// a project network) one in the same tenant does; a host network's
    /// name is unique among all networks (D24).
    fn network_name_taken(
        &self,
        name: &str,
        project: Option<&str>,
    ) -> Result<Option<String>, VmManagerError> {
        let scope = project.map(|p| self.tenant_scope(p));
        let taken = self.networks.list()?.into_iter().find(|n| {
            n.name == name
                && match (&n.project, &scope) {
                    (None, _) | (_, None) => true,
                    (Some(p), Some(in_tenant)) => in_tenant(p),
                }
        });
        Ok(taken.map(|other| {
            if other.deletion_requested_at.is_some() {
                format!("network '{name}' is being deleted; try again once it is gone")
            } else {
                format!("network '{name}' already exists")
            }
        }))
    }

    /// Whether networks are cluster networks (OVN) unless they say otherwise.
    pub fn ovn_enabled(&self) -> bool {
        self.cluster().is_some() && self.ovn.load().enabled
    }

    /// A cluster network (§11.2): a subnet from the cluster IPAM and a record;
    /// the leader's network controller makes the OVN objects.
    async fn create_cluster_network(
        &self,
        req: CreateNetworkRequest,
        project: Option<&str>,
        access: NetworkAccess,
    ) -> Result<Network, VmManagerError> {
        if !self.ovn_enabled() {
            return Err(NetError::Invalid(
                "cluster networks need OVN: enable cluster.ovn on a cluster".into(),
            )
            .into());
        }
        let provider = req.mode == NetworkMode::Bridged;
        if provider && req.physnet.is_none() {
            return Err(NetError::Invalid("a provider network (mode bridged) needs a physnet: the physical network it sits on".into()).into());
        }
        if !provider && (req.physnet.is_some() || req.vlan.is_some()) {
            return Err(NetError::Invalid(
                "physnet and vlan belong to provider networks (mode bridged)".into(),
            )
            .into());
        }
        if req.bridge.is_some() {
            return Err(
                NetError::Invalid("a cluster network has no bridge of its own".into()).into(),
            );
        }
        if provider && req.subnet.is_some() {
            return Err(NetError::Invalid(
                "a provider network's addresses come from its LAN".into(),
            )
            .into());
        }
        if provider && req.backend != crate::network::BackendPolicy::Host {
            // A localnet port needs bridge mappings on the DPU (O18).
            return Err(NetError::Invalid(
                "a provider network's NICs are on the host's chassis: backend dpu and auto are for NAT and isolated networks (spec/31-dpu.md O18)".into(),
            )
            .into());
        }
        if req.router.is_some() && req.mode == NetworkMode::Bridged {
            return Err(NetError::Invalid(
                "only a NAT or isolated network attaches to a VPC router".into(),
            )
            .into());
        }
        if let Some(id) = &req.router
            && crate::router::get(&self.store.database(), id)
                .map_err(router_err)?
                .is_none()
        {
            return Err(NetError::Invalid(format!("router {id} not found")).into());
        }
        // The subnet comes from the IPAM below; `to_network` only checks the rest.
        if req.mode == NetworkMode::Nat && self.ovn.load().edge.is_none() {
            return Err(NetError::Invalid("a NAT network that spans every node needs the cluster's shared edge (its external address and gateway nodes), which isn't set: an administrator sets it on the Cluster page under OVN settings (PUT /cluster/settings/ovn). Meanwhile use an isolated network, or a NAT network on this node only (scope node)".into()).into());
        }
        let mut net = CreateNetworkRequest {
            subnet: None,
            bridge: Some("br-int".into()),
            vlan: None,
            physnet: None,
            ..req.clone()
        }
        .to_network()?;
        net.vlan = req.vlan;
        net.physnet = req.physnet.clone();
        net.router = req.router.clone();
        net.scope = crate::network::NetworkScope::Cluster;
        net.node = None;
        net.bridge = glidex_ovs::ovn::BR_INT.to_string();
        net.owns_bridge = false;
        let ovn = self.ovn.load_full();
        // Guest MTU: the underlay minus Geneve's overhead (§11.6).
        net.mtu = if provider {
            req.mtu
        } else {
            Some(
                req.mtu
                    .unwrap_or(ovn.underlay_mtu.unwrap_or(1500).saturating_sub(58)),
            )
        };
        net.project = project.map(str::to_string);
        access.apply(&mut net);
        if let Some(why) = self.network_name_taken(&net.name, project)? {
            return Err(NetError::Conflict(why).into());
        }
        if provider {
            if let Some(v) = req.vlan
                && !(1..=4094).contains(&v)
            {
                return Err(NetError::Invalid("vlan must be 1-4094".into()).into());
            }
            self.networks.insert(&net)?;
            tracing::info!(network = %net.name, physnet = ?net.physnet, vlan = ?net.vlan, "provider network created");
            return Ok(net);
        }
        let supernet: glidex_ovs::net::Ipv4Net = ovn
            .nat_supernet
            .as_deref()
            .unwrap_or("10.89.0.0/16")
            .parse()
            .map_err(|e: glidex_ovs::OvsError| NetError::Invalid(e.to_string()))?;
        let node_nat: glidex_ovs::net::Ipv4Net = glidex_ovs::nat::DEFAULT_SUPERNET
            .parse()
            .map_err(|e: glidex_ovs::OvsError| NetError::Invalid(e.to_string()))?;
        let id = net.id.clone();
        let requested = req.subnet;
        self.store
            .database()
            .write(crate::store::Origin::Network, |tx| {
                crate::ipam::allocate_subnet(tx, &id, requested, supernet, &[node_nat])
            })
            .map_err(|e| match e {
                crate::ipam::IpamError::Overlap(..) | crate::ipam::IpamError::Invalid(_) => {
                    VmManagerError::Network(NetError::Invalid(e.to_string()))
                }
                e => VmManagerError::PersistenceError(e.to_string()),
            })?;
        if let Err(e) = self.networks.insert(&net) {
            let _ = self
                .store
                .database()
                .write(crate::store::Origin::Network, |tx| {
                    crate::ipam::free_subnet(tx, &id)
                });
            return Err(e.into());
        }
        tracing::info!(network = %net.name, mode = ?net.mode, "cluster network created");
        Ok(net)
    }

    /// Reservations to make for `vm`'s NICs on cluster networks.
    pub(crate) fn cluster_nics(&self, vm: &Vm) -> Vec<(String, String, String, u8)> {
        let nets = self.networks.list().unwrap_or_default();
        let mut out: Vec<(String, String, String, u8)> = Vec::new();
        // The running ports' as well as the spec's: a NIC edited on a
        // running VM keeps its address until its next start.
        for (i, network, mac) in vm.port_nics().into_iter().chain(vm.spec_nics()) {
            let cluster = nets.iter().any(|n| {
                n.id == network
                    && n.scope == crate::network::NetworkScope::Cluster
                    && n.mode != NetworkMode::Bridged
            });
            if cluster
                && !out
                    .iter()
                    .any(|(n, m, _, _)| *n == network && m.eq_ignore_ascii_case(&mac))
            {
                out.push((network, mac, vm.id.clone(), i));
            }
        }
        out
    }

    /// Create a network: host side in netd first, record only on success.
    /// `project`: a project network's (its name is unique in the project's
    /// tenant); `None`: a host network.
    pub async fn create_network(
        &self,
        req: CreateNetworkRequest,
        project: Option<&str>,
        access: NetworkAccess,
    ) -> Result<Network, VmManagerError> {
        if req.node.is_none()
            && (req.scope == Some(crate::network::NetworkScope::Cluster)
                || (req.scope.is_none() && self.ovn_enabled()))
        {
            return self.create_cluster_network(req, project, access).await;
        }
        if req.node.is_some() && req.scope == Some(crate::network::NetworkScope::Cluster) {
            return Err(NetError::Invalid(
                "a cluster network spans every node: `node` is for a node network".into(),
            )
            .into());
        }
        if req.backend != crate::network::BackendPolicy::Host {
            // A DPU is a chassis of the cluster's OVN: node networks have
            // none (spec/31-dpu.md decision 6, §12.1).
            return Err(NetError::Invalid(format!(
                "backend {:?} needs a cluster network (scope cluster, on a cluster with OVN); missing: cluster",
                req.backend
            ).to_lowercase())
            .into());
        }
        let mut net = req.to_network()?;
        net.project = project.map(str::to_string);
        access.apply(&mut net);
        // Another node's network: that node's network controller makes its
        // bridge and NAT, as it re-creates them after netd loses them. Only
        // this node's netd is in reach here.
        let me = self.local_node_id();
        let node = match &req.node {
            Some(want) => self.resolve_node(want)?,
            None => me.clone(),
        };
        let remote = node != me;
        if remote && net.mode == NetworkMode::Bridged {
            return Err(NetError::Invalid(format!(
                "a bridged network uses a bridge on its node: create it on {node}"
            ))
            .into());
        }
        if remote && req.subnet.is_some() {
            return Err(NetError::Invalid(format!(
                "a subnet is chosen on the network's node: leave it out, or create the network on {node}"
            ))
            .into());
        }
        net.node = Some(node);
        if let Some(why) = self.network_name_taken(&net.name, project)? {
            return Err(NetError::Conflict(why).into());
        }
        if let Some(other) = self
            .networks
            .list()?
            .into_iter()
            .find(|n| n.bridge == net.bridge)
        {
            return Err(NetError::Conflict(format!(
                "bridge '{}' already belongs to network '{}'",
                net.bridge, other.name
            ))
            .into());
        }
        match net.mode {
            _ if remote => net.phase = network::NetworkPhase::Pending,
            NetworkMode::Nat | NetworkMode::Isolated => {
                let datapath = match net.port_type {
                    VmPortKind::VhostUser => Datapath::Netdev,
                    VmPortKind::Tap => Datapath::System,
                };
                let _: BridgeRecord = self.netd.call(Op::EnsureBridge(BridgeSpec {
                    name: net.bridge.clone(),
                    datapath,
                    mtu: net.mtu,
                    adopt: false,
                    // netd fences an isolated network's bridge off from the host.
                    isolated: net.mode == NetworkMode::Isolated,
                }))?;
                if net.mode == NetworkMode::Nat {
                    let res: Result<NatInfo, NetError> = self.netd.call(Op::EnsureNat(NatSpec {
                        bridge: net.bridge.clone(),
                        subnet: req.subnet,
                        dns: req.dns,
                        host_api_ports: self.host_api_ports(&net),
                    }));
                    if let Err(e) = res {
                        let _ = self.netd.call::<serde_json::Value>(Op::DeleteBridge {
                            name: net.bridge.clone(),
                        });
                        return Err(e.into());
                    }
                }
            }
            NetworkMode::Bridged => {
                let bridges: Vec<BridgeRecord> = self.netd.call(Op::ListBridges)?;
                if !bridges.iter().any(|b| b.spec.name == net.bridge) {
                    return Err(NetError::Invalid(format!(
                        "bridge '{}' is not a glidex bridge; create it (with an uplink) first",
                        net.bridge
                    ))
                    .into());
                }
            }
        }
        self.networks.insert(&net)?;
        tracing::info!(network = %net.name, id = %net.id, bridge = %net.bridge, mode = ?net.mode, "network created");
        self.queue.add(Key::Network(net.id.clone()));
        Ok(net)
    }

    /// VMs whose spec or live NICs use network `id`.
    pub(crate) fn network_users(vms: &HashMap<String, Vm>, id: &str) -> Vec<String> {
        vms.values()
            .filter(|vm| {
                vm.config().networks.iter().any(|a| a.network == id)
                    || vm.status.nics.iter().any(|n| n.network == id)
            })
            .map(|vm| vm.name.clone())
            .collect()
    }

    /// Delete a network: refused while a VM uses it; otherwise a deletion
    /// request the network controller finishes (netd's NAT and bridge for a
    /// network glidex created, then the record). Returns the network while
    /// that is still under way (netd unreachable, say), `None` once gone.
    pub async fn delete_network(&self, id: &str) -> Result<Option<Network>, VmManagerError> {
        {
            // Write lock: no VM may attach to it while it starts going away.
            let vms = self.vms.write().await;
            let mut net = self.get_network(id)?;
            let users = Self::network_users(&vms, id);
            if !users.is_empty() {
                return Err(NetError::Conflict(format!(
                    "network '{}' is used by VM(s): {}",
                    net.name,
                    users.join(", ")
                ))
                .into());
            }
            if net.deletion_requested_at.is_none() {
                net.deletion_requested_at = Some(tenancy::now());
                self.networks.put(&net)?;
            }
        }
        self.reconcile_network(id).await?;
        Ok(self.networks.get(id)?)
    }

    /// Create a host network usable by `grants` (or every project).
    pub async fn create_host_network(
        &self,
        req: CreateNetworkRequest,
        grants: Vec<String>,
        tenant_grants: Vec<String>,
        all_projects: bool,
    ) -> Result<Network, VmManagerError> {
        for g in &grants {
            if self.projects.get(g)?.is_none() {
                return Err(TenancyError::NotFound(g.clone()).into());
            }
        }
        if req.router.is_some() {
            return Err(NetError::Invalid(
                "a VPC router belongs to a project: attach project networks to it".into(),
            )
            .into());
        }
        // On the record from its first write: written after it, they could
        // be lost to the network controller's first round, which writes
        // back the record it read (#742).
        let access = NetworkAccess {
            grants,
            tenant_grants,
            all_projects,
        };
        self.create_network(req, None, access).await
    }

    /// Create a network private to `project` (spec/11-security.md §6.2):
    /// NAT or isolated (no uplink), either port type, generated bridge
    /// name, counted against the `networks` quota.
    pub async fn create_project_network(
        &self,
        project: &str,
        mut req: CreateNetworkRequest,
        quota: QuotaMode,
    ) -> Result<(Network, Vec<QuotaOverrun>), VmManagerError> {
        let p = self
            .projects
            .get(project)?
            .ok_or_else(|| TenancyError::NotFound(project.to_string()))?;
        if req.mode == NetworkMode::Bridged {
            return Err(NetError::Invalid(
                "project networks are NAT or isolated; bridged networks are host networks".into(),
            )
            .into());
        }
        if req.bridge.is_some() || req.vlan.is_some() {
            return Err(NetError::Invalid(
                "project networks choose their own bridge; bridge and vlan can't be set".into(),
            )
            .into());
        }
        if let Some(name) = req.router.clone() {
            // By name in the project; the record holds the router's id.
            let r = crate::router::find(&self.store.database(), project, &name)
                .map_err(router_err)?
                .ok_or_else(|| {
                    NetError::Invalid(format!("router '{name}' not found in this project"))
                })?;
            req.router = Some(r.id);
        }
        let vms = self.vms.write().await;
        let mut bypassed = Vec::new();
        let usage = self.usage_locked(project, &vms)?;
        self.apply_quotas(
            &p,
            &usage,
            &Delta {
                networks: 1,
                ..Default::default()
            },
            quota,
            &mut bypassed,
            &vms,
        )?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        // Cluster networks have no bridge of their own: they sit on br-int.
        if !(req.scope == Some(crate::network::NetworkScope::Cluster)
            || (req.scope.is_none() && self.ovn_enabled()))
        {
            req.bridge = Some(format!("gxp-{}", &id[..8]));
        }
        let net = self
            .create_network(req, Some(project), NetworkAccess::default())
            .await?;
        drop(vms);
        Ok((net, bypassed))
    }

    // ---- VPC routers (spec/14-clustering.md §11.2a) -------------------------

    pub fn list_routers(
        &self,
        project: &str,
    ) -> Result<Vec<crate::router::Router>, VmManagerError> {
        Ok(crate::router::list(&self.store.database())
            .map_err(router_err)?
            .into_iter()
            .filter(|r| r.project == project)
            .collect())
    }

    pub fn get_router(
        &self,
        project: &str,
        name: &str,
    ) -> Result<crate::router::Router, VmManagerError> {
        crate::router::find(&self.store.database(), project, name)
            .map_err(router_err)?
            .ok_or_else(|| NetError::NotFound(format!("router {name}")).into())
    }

    /// Create a router, counting it (and its external address) against the
    /// project's quotas in the same admission write as the address.
    pub async fn create_router(
        &self,
        project: &str,
        spec: crate::router::RouterSpec,
        quota: QuotaMode,
    ) -> Result<(crate::router::Router, Vec<QuotaOverrun>), VmManagerError> {
        if !self.ovn_enabled() {
            return Err(NetError::Invalid(
                "VPC routers need OVN: enable cluster.ovn on a cluster".into(),
            )
            .into());
        }
        let p = self
            .projects
            .get(project)?
            .ok_or_else(|| TenancyError::NotFound(project.to_string()))?;
        let ovn = self.ovn.load_full();
        let edge = ovn.edge.as_ref();
        let pool: Option<glidex_ovs::net::Ipv4Net> = edge
            .and_then(|e| e.external_pool.as_deref())
            .and_then(|p| p.parse().ok());
        let mut exclude = Vec::new();
        if let Some(e) = edge {
            exclude.extend(
                [e.external_ip, e.gateway]
                    .into_iter()
                    .filter_map(|a| match a {
                        std::net::IpAddr::V4(a) => Some(a),
                        _ => None,
                    }),
            );
        }
        let vms = self.vms.write().await;
        let mut bypassed = Vec::new();
        let usage = self.usage_locked(project, &vms)?;
        self.apply_quotas(
            &p,
            &usage,
            &Delta {
                routers: 1,
                external_ips: spec.external as u64,
                ..Default::default()
            },
            quota,
            &mut bypassed,
            &vms,
        )?;
        let site = crate::router::Site {
            pool,
            exclude: &exclude,
            zones: ovn.snat_ct_zones.unwrap_or((60000, 64999)),
        };
        let r = crate::router::create(&self.store.database(), project, spec, &site)
            .map_err(router_err)?;
        drop(vms);
        tracing::info!(router = %r.id, project, external_ip = ?r.status.external_ip, "VPC router created");
        Ok((r, bypassed))
    }

    /// Delete a router: refused while networks are attached. Its OVN
    /// objects go with the next network-controller pass.
    pub async fn delete_router(&self, project: &str, name: &str) -> Result<(), VmManagerError> {
        let r = self.get_router(project, name)?;
        // The VM lock keeps a network from attaching while it goes.
        let _vms = self.vms.write().await;
        if let Some(n) = self
            .networks
            .list()?
            .iter()
            .find(|n| n.router.as_deref() == Some(r.id.as_str()))
        {
            return Err(NetError::Conflict(format!(
                "router '{name}' still has network '{}' attached",
                n.name
            ))
            .into());
        }
        crate::router::delete(&self.store.database(), &r.id).map_err(router_err)?;
        Ok(())
    }

    /// Put an existing NAT or isolated network of `project` on one of its
    /// routers, or (`None`) back on the shared edge (an isolated network:
    /// back to no router). The network keeps its gateway
    /// address and MAC, so its VMs keep working; the network controller
    /// moves its router port and SNAT on its next pass.
    pub async fn set_network_router(
        &self,
        project: &str,
        network: &str,
        router: Option<&str>,
    ) -> Result<Network, VmManagerError> {
        // The VM lock keeps a router from going while a network attaches.
        let _vms = self.vms.write().await;
        let mut net = self
            .networks
            .get(network)?
            .filter(|n| n.project.as_deref() == Some(project))
            .ok_or_else(|| NetError::NotFound(network.to_string()))?;
        // An isolated network on a router is routed like a NAT one there,
        // and isolated again once it leaves.
        let network = net.name.clone();
        if net.scope != network::NetworkScope::Cluster || net.mode == NetworkMode::Bridged {
            return Err(NetError::Invalid(format!("only a NAT or isolated network that spans the nodes goes on a router; '{network}' is {:?} on {:?} scope", net.mode, net.scope).to_lowercase()).into());
        }
        if net.deletion_requested_at.is_some() {
            return Err(NetError::Conflict(format!("network '{network}' is being deleted")).into());
        }
        let id = match router {
            Some(name) => Some(
                crate::router::find(&self.store.database(), project, name)
                    .map_err(router_err)?
                    .ok_or_else(|| {
                        NetError::Invalid(format!("router '{name}' not found in this project"))
                    })?
                    .id,
            ),
            None => None,
        };
        if net.router != id {
            tracing::info!(network = %net.id, from = ?net.router, to = ?id, "network moves router");
            net.router = id;
            self.networks.put(&net)?;
        }
        Ok(net)
    }

    /// Set which projects may use a host network.
    /// The host's ports netd opens to `net`'s guests: the API's, on a node
    /// NAT network with `host_api` or on a host with `nat_host_api`
    /// (spec/29-workload-identity.md §15).
    pub(crate) fn host_api_ports(&self, net: &Network) -> Vec<u16> {
        let s = self.settings();
        if net.mode == NetworkMode::Nat && (net.host_api || s.nat_host_api) {
            s.api_ports.clone()
        } else {
            Vec::new()
        }
    }

    /// Open (or close) this host's API to `id`'s guests: a node NAT
    /// network's `host_api`, applied by its controller.
    pub fn set_network_host_api(
        &self,
        id: &str,
        host_api: bool,
    ) -> Result<Network, VmManagerError> {
        let mut net = self.get_network(id)?;
        if net.mode != NetworkMode::Nat || net.scope != crate::network::NetworkScope::Node {
            return Err(NetError::Invalid(
                "only a node NAT network's guests are kept from the host's API".into(),
            )
            .into());
        }
        net.host_api = host_api;
        self.networks.put(&net)?;
        self.queue
            .add(crate::controller::queue::Key::Network(net.id.clone()));
        Ok(net)
    }

    /// Change where a cluster network's NICs are switched. NICs placed
    /// before keep their backend until their VM's next placement
    /// (spec/31-dpu.md decision 8).
    pub fn set_network_backend(
        &self,
        id: &str,
        backend: crate::network::BackendPolicy,
    ) -> Result<Network, VmManagerError> {
        let mut net = self.get_network(id)?;
        if backend != crate::network::BackendPolicy::Host {
            if net.scope != crate::network::NetworkScope::Cluster {
                return Err(NetError::Invalid(
                    format!("backend {backend:?} needs a cluster network; missing: cluster")
                        .to_lowercase(),
                )
                .into());
            }
            if net.mode == NetworkMode::Bridged {
                return Err(NetError::Invalid(
                    "a provider network's NICs are on the host's chassis: backend dpu and auto are for NAT and isolated networks (spec/31-dpu.md O18)".into(),
                )
                .into());
            }
        }
        if net.backend != backend {
            tracing::info!(network = %net.id, from = ?net.backend, to = ?backend, "network backend changes");
            net.backend = backend;
            self.networks.put(&net)?;
        }
        Ok(net)
    }

    pub fn grant_network(
        &self,
        id: &str,
        grants: Vec<String>,
        tenant_grants: Vec<String>,
        all_projects: bool,
    ) -> Result<Network, VmManagerError> {
        let mut net = self.get_network(id)?;
        if net.project.is_some() {
            return Err(
                NetError::Invalid("project networks are shared, not granted".into()).into(),
            );
        }
        for g in &grants {
            if self.projects.get(g)?.is_none() {
                return Err(TenancyError::NotFound(g.clone()).into());
            }
        }
        net.grants = grants;
        net.tenant_grants = tenant_grants;
        net.all_projects = all_projects;
        self.networks.put(&net)?;
        Ok(net)
    }

    /// Offer a project network to `target`. Silently succeeds when the
    /// target doesn't exist, so offers can't probe for projects.
    pub fn offer_network_share(
        &self,
        id: &str,
        target: &str,
        by: &str,
    ) -> Result<(), VmManagerError> {
        let mut net = self.get_network(id)?;
        if net.project.is_none() {
            return Err(NetError::Invalid("only project networks can be shared".into()).into());
        }
        if self.projects.get(target)?.is_none() || net.shares.iter().any(|s| s == target) {
            return Ok(());
        }
        let now = tenancy::now();
        net.share_offers
            .retain(|o| o.project != target && o.expires_at > now);
        net.share_offers.push(network::ShareOffer {
            project: target.to_string(),
            offered_by: by.to_string(),
            offered_at: now,
            expires_at: now + network::SHARE_OFFER_SECS,
        });
        self.networks.put(&net)?;
        Ok(())
    }

    /// Networks with an open offer to, or an accepted share with, `project`.
    pub fn network_shares_for(&self, project: &str) -> Result<Vec<Network>, VmManagerError> {
        let now = tenancy::now();
        Ok(self
            .networks
            .list()?
            .into_iter()
            .filter(|n| {
                n.shares.iter().any(|s| s == project)
                    || n.share_offers
                        .iter()
                        .any(|o| o.project == project && o.expires_at > now)
            })
            .collect())
    }

    /// Accept an open offer of network `id` to `project`.
    pub fn accept_network_share(&self, project: &str, id: &str) -> Result<Network, VmManagerError> {
        let mut net = self.get_network(id)?;
        let now = tenancy::now();
        let Some(pos) = net
            .share_offers
            .iter()
            .position(|o| o.project == project && o.expires_at > now)
        else {
            return Err(NetError::NotFound(format!(
                "no open share offer of network '{}' to this project",
                net.name
            ))
            .into());
        };
        net.share_offers.remove(pos);
        if !net.shares.iter().any(|s| s == project) {
            net.shares.push(project.to_string());
        }
        self.networks.put(&net)?;
        Ok(net)
    }

    /// End a share (unshare by the owner, or leave by the target).
    /// Refused while VMs of `project` use the network.
    pub async fn end_network_share(&self, id: &str, project: &str) -> Result<(), VmManagerError> {
        let vms = self.vms.read().await;
        let mut net = self.get_network(id)?;
        let name = net.name.clone();
        let users: Vec<String> = vms
            .values()
            .filter(|vm| {
                vm.project == project && vm.config().networks.iter().any(|a| a.network == id)
            })
            .map(|vm| vm.name.clone())
            .collect();
        if !users.is_empty() {
            return Err(NetError::Conflict(format!(
                "network '{}' is used by VM(s) of that project: {}",
                name,
                users.join(", ")
            ))
            .into());
        }
        let before = (net.shares.len(), net.share_offers.len());
        net.shares.retain(|s| s != project);
        net.share_offers.retain(|o| o.project != project);
        if before == (net.shares.len(), net.share_offers.len()) {
            return Err(NetError::NotFound(format!(
                "network '{}' isn't shared with that project",
                name
            ))
            .into());
        }
        self.networks.put(&net)?;
        Ok(())
    }

    /// The control-plane database (shared with the identity store).
    pub fn database(&self) -> Arc<crate::store::Db> {
        self.store.database()
    }

    pub fn netd(&self) -> &Netd {
        &self.netd
    }

    // ---- credentials -----------------------------------------------------

    /// Credentials of `project`, or of every project.
    pub fn list_credentials_in(
        &self,
        project: Option<&str>,
    ) -> Result<Vec<Credential>, VmManagerError> {
        Ok(self.credentials.list(project)?)
    }

    pub fn list_credentials(&self) -> Result<Vec<Credential>, VmManagerError> {
        self.list_credentials_in(Some(&self.default_project_id()))
    }

    pub fn get_credential_in(
        &self,
        project: &str,
        username: &str,
    ) -> Result<Credential, VmManagerError> {
        Ok(self.credentials.get(project, username)?)
    }

    pub fn get_credential(&self, username: &str) -> Result<Credential, VmManagerError> {
        self.get_credential_in(&self.default_project_id(), username)
    }

    pub fn create_credential_in(
        &self,
        project: &str,
        req: CreateCredentialRequest,
    ) -> Result<Credential, VmManagerError> {
        if self.projects.get(project)?.is_none() {
            return Err(TenancyError::NotFound(project.to_string()).into());
        }
        let cred = self.credentials.create(project, req)?;
        tracing::info!(username = %cred.username, project, "Credential created");
        Ok(cred)
    }

    pub fn create_credential(
        &self,
        req: CreateCredentialRequest,
    ) -> Result<Credential, VmManagerError> {
        self.create_credential_in(&self.default_project_id(), req)
    }

    /// Changes reach a VM only on its first boot: cloud-init provisions
    /// users once per instance-id, and a VM keeps its id for life.
    pub fn update_credential_in(
        &self,
        project: &str,
        username: &str,
        req: UpdateCredentialRequest,
    ) -> Result<Credential, VmManagerError> {
        let cred = self.credentials.update(project, username, req)?;
        tracing::info!(username = %cred.username, project, "Credential updated");
        Ok(cred)
    }

    pub fn update_credential(
        &self,
        username: &str,
        req: UpdateCredentialRequest,
    ) -> Result<Credential, VmManagerError> {
        self.update_credential_in(&self.default_project_id(), username, req)
    }

    /// Refuses to delete a credential still referenced by a VM.
    pub async fn delete_credential_in(
        &self,
        project: &str,
        username: &str,
    ) -> Result<(), VmManagerError> {
        let vms = self.vms.read().await;
        let users: Vec<String> = vms
            .values()
            .filter(|vm| {
                vm.project == project && vm.config().credential.as_deref() == Some(username)
            })
            .map(|vm| vm.name.clone())
            .collect();
        if !users.is_empty() {
            return Err(VmManagerError::CredentialInUse {
                username: username.to_string(),
                vms: users,
            });
        }
        self.credentials.delete(project, username)?;
        tracing::info!(username = %username, project, "Credential deleted");
        Ok(())
    }

    pub async fn delete_credential(&self, username: &str) -> Result<(), VmManagerError> {
        self.delete_credential_in(&self.default_project_id(), username)
            .await
    }

    // ---- projects and quotas (spec/11-security.md §6) ---------------------

    pub fn projects(&self) -> &ProjectStore {
        &self.projects
    }

    pub fn default_project_id(&self) -> String {
        self.projects.default_project_id()
    }

    /// Assign records from before projects to the default project, once.
    fn adopt_into_default_project(&self) -> Result<(), VmManagerError> {
        if self.projects.meta(tenancy::META_TENANCY_V1)?.is_some() {
            return Ok(());
        }
        let default = self.default_project_id();
        for mut d in self.images.list_disks() {
            if d.project.is_empty() {
                d.project = default.clone();
                self.images.put_disk(&d)?;
            }
        }
        let moved = self.credentials.adopt_unscoped(&default)?;
        let mut nets = 0;
        for mut n in self.networks.list()? {
            if n.project.is_none() && !n.all_projects && n.grants.is_empty() {
                n.grants.push(default.clone());
                self.networks.put(&n)?;
                nets += 1;
            }
        }
        self.projects.set_meta(tenancy::META_TENANCY_V1, b"1")?;
        tracing::info!(
            credentials = moved,
            networks = nets,
            "assigned existing resources to the default project"
        );
        Ok(())
    }

    /// A project's current use. `running_vms` counts VMs whose desired
    /// state is not `stopped` (§12.2), so crash loops and host reboots can
    /// never exceed it.
    fn usage_locked(
        &self,
        project: &str,
        vms: &HashMap<String, Vm>,
    ) -> Result<Usage, VmManagerError> {
        let mut u = Usage::default();
        for vm in vms.values().filter(|vm| vm.project == project) {
            u.vms += 1;
            u.vcpus += vm.config().vcpu_count as u64;
            u.memory_mib += vm.config().mem_size_mib as u64;
            if vm.spec.power != PowerState::Stopped {
                u.running_vms += 1;
            }
            for d in &vm.config().devices {
                *u.devices.entry(d.pool.clone()).or_default() += d.count as u64;
            }
        }
        u.disk_gib = self
            .images
            .list_disks()
            .iter()
            .filter(|d| d.project == project)
            .map(|d| gib_ceil(d.size_bytes))
            .sum();
        u.networks = self
            .networks
            .list()?
            .iter()
            .filter(|n| n.project.as_deref() == Some(project))
            .count() as u64;
        for r in crate::router::list(&self.store.database())
            .map_err(router_err)?
            .iter()
            .filter(|r| r.project == project)
        {
            u.routers += 1;
            u.external_ips += r.status.external_ip.is_some() as u64;
        }
        // The project's own images, an open upload by its declared size
        // (spec/36-image-service.md I9).
        u.image_gib = gib_ceil(
            self.images
                .list_images()
                .iter()
                .filter(|i| i.project.as_deref() == Some(project))
                .map(|i| {
                    i.upload
                        .as_ref()
                        .map_or(i.file_size_bytes, |u| u.size_bytes)
                })
                .sum(),
        );
        Ok(u)
    }

    pub async fn usage(&self, project: &str) -> Result<Usage, VmManagerError> {
        let vms = self.vms.read().await;
        self.usage_locked(project, &vms)
    }

    /// Refuse `delta` if it goes over `quotas`, unless the caller may
    /// exceed them; then record what was exceeded in `bypassed`.
    fn apply_quota(
        quotas: &tenancy::Quotas,
        usage: &Usage,
        delta: &Delta,
        mode: QuotaMode,
        bypassed: &mut Vec<QuotaOverrun>,
    ) -> Result<(), VmManagerError> {
        let over = tenancy::overruns(quotas, usage, delta);
        if over.is_empty() {
            return Ok(());
        }
        match mode {
            QuotaMode::Enforce => Err(VmManagerError::QuotaExceeded(over)),
            QuotaMode::MayExceed => {
                bypassed.extend(over);
                Ok(())
            }
        }
    }

    /// The project's quotas, then its tenant's cap on this cluster: the
    /// tenant's use is the sum over its projects here (spec/19-tenancy.md D19).
    #[allow(clippy::too_many_arguments)]
    fn apply_quotas(
        &self,
        p: &tenancy::Project,
        usage: &Usage,
        delta: &Delta,
        mode: QuotaMode,
        bypassed: &mut Vec<QuotaOverrun>,
        vms: &HashMap<String, Vm>,
    ) -> Result<(), VmManagerError> {
        Self::apply_quota(&p.quotas, usage, delta, mode, bypassed)?;
        self.apply_tenant_pools(p, delta, mode, bypassed, vms)?;
        let Some(admission) = self
            .tenants
            .admission(&p.tenant_id)
            .map_err(|e| VmManagerError::Tenancy(TenancyError::Storage(e.to_string())))?
        else {
            return Ok(());
        };
        let mut total = Usage::default();
        for other in self
            .projects
            .list()?
            .iter()
            .filter(|o| o.tenant_id == p.tenant_id)
        {
            total.add(&self.usage_locked(&other.id, vms)?);
        }
        let over = tenancy::overruns(&admission.cap, &total, delta);
        if over.is_empty() {
            return Ok(());
        }
        match mode {
            QuotaMode::Enforce => Err(VmManagerError::TenantQuotaExceeded(over)),
            QuotaMode::MayExceed => {
                bypassed.extend(over);
                Ok(())
            }
        }
    }

    /// The `max` of each tenant pool `delta` asks of, over the VMs of all
    /// the tenant's projects (spec/22-host-topology.md §9.1a).
    fn apply_tenant_pools(
        &self,
        p: &tenancy::Project,
        delta: &Delta,
        mode: QuotaMode,
        bypassed: &mut Vec<QuotaOverrun>,
        vms: &HashMap<String, Vm>,
    ) -> Result<(), VmManagerError> {
        if delta.tenant_pools.is_empty() {
            return Ok(());
        }
        let storage = |e: crate::tenants::TenantError| {
            VmManagerError::Tenancy(TenancyError::Storage(e.to_string()))
        };
        let used = self.tenant_pool_use(&p.tenant_id, vms)?;
        let mut over = Vec::new();
        for (name, &n) in &delta.tenant_pools {
            let tp = self
                .tenants
                .device_pool(&p.tenant_id, name)
                .map_err(storage)?
                .ok_or_else(|| invalid(format!("no device pool {name}")))?;
            let used = used.get(name).copied().unwrap_or(0);
            if used + n > tp.max as u64 {
                over.push(QuotaOverrun {
                    resource: format!("tenant_pool.{name}"),
                    limit: tp.max as u64,
                    used,
                    requested: n,
                });
            }
        }
        if over.is_empty() {
            return Ok(());
        }
        match mode {
            QuotaMode::Enforce => Err(VmManagerError::TenantQuotaExceeded(over)),
            QuotaMode::MayExceed => {
                bypassed.extend(over);
                Ok(())
            }
        }
    }

    /// Devices asked of each of `tenant`'s tenant pools by its VMs.
    fn tenant_pool_use(
        &self,
        tenant: &str,
        vms: &HashMap<String, Vm>,
    ) -> Result<BTreeMap<String, u64>, VmManagerError> {
        let projects: std::collections::HashSet<String> = self
            .projects
            .list()?
            .into_iter()
            .filter(|o| o.tenant_id == tenant)
            .map(|o| o.id)
            .collect();
        let mut out = BTreeMap::new();
        for vm in vms.values().filter(|vm| projects.contains(&vm.project)) {
            for (name, n) in tenant_pool_counts(&vm.config().devices) {
                *out.entry(name).or_default() += n;
            }
        }
        Ok(out)
    }

    /// [`Self::tenant_pool_use`], for the tenant pool listing.
    pub async fn tenant_pools_used(
        &self,
        tenant: &str,
    ) -> Result<BTreeMap<String, u64>, VmManagerError> {
        let vms = self.vms.read().await;
        self.tenant_pool_use(tenant, &vms)
    }

    /// Whether a project still owns anything (it can't be deleted then).
    pub async fn project_in_use(&self, project: &str) -> Result<Option<String>, VmManagerError> {
        let vms = self.vms.read().await;
        if let Some(vm) = vms.values().find(|vm| vm.project == project) {
            return Ok(Some(format!("VM {}", vm.name)));
        }
        if let Some(d) = self
            .images
            .list_disks()
            .iter()
            .find(|d| d.project == project)
        {
            return Ok(Some(format!("disk {}", d.name)));
        }
        if let Some(c) = self.credentials.list(Some(project))?.first() {
            return Ok(Some(format!("credential {}", c.username)));
        }
        if let Some(n) = self
            .networks
            .list()?
            .iter()
            .find(|n| n.project.as_deref() == Some(project))
        {
            return Ok(Some(format!("network {}", n.name)));
        }
        if let Some(r) = crate::router::list(&self.store.database())
            .map_err(router_err)?
            .iter()
            .find(|r| r.project == project)
        {
            return Ok(Some(format!("router {}", r.spec.name)));
        }
        Ok(None)
    }

    /// Remove a deleted project from network grants and shares.
    pub fn forget_project(&self, project: &str) -> Result<(), VmManagerError> {
        for mut n in self.networks.list()? {
            let before = (n.grants.len(), n.shares.len(), n.share_offers.len());
            n.grants.retain(|p| p != project);
            n.shares.retain(|p| p != project);
            n.share_offers.retain(|o| o.project != project);
            if before != (n.grants.len(), n.shares.len(), n.share_offers.len()) {
                self.networks.put(&n)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn power_name(p: PowerState) -> &'static str {
    match p {
        PowerState::Running => "running",
        PowerState::Paused => "paused",
        PowerState::Stopped => "stopped",
    }
}

/// Run blocking image work off the async runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ImageError> + Send + 'static,
) -> Result<T, ImageError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ImageError::Io(format!("task failed: {}", e)))?
}

/// Size in GiB, rounded up.
/// Devices asked of each tenant pool.
fn tenant_pool_counts(devices: &[crate::models::DeviceRequest]) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for d in devices {
        if let Some(t) = &d.tenant_pool {
            *out.entry(t.clone()).or_default() += d.count as u64;
        }
    }
    out
}

/// Devices asked of each pool.
fn pool_counts(devices: &[crate::models::DeviceRequest]) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for d in devices {
        *out.entry(d.pool.clone()).or_default() += d.count as u64;
    }
    out
}

/// A new upload (spec/36-image-service.md §4): what the caller declares.
#[derive(Debug, Clone)]
pub struct NewUpload {
    pub name: String,
    /// A disk image's size, or a kernel's alone.
    pub size_bytes: u64,
    /// A disk image's sha256, or a kernel's.
    pub sha256: Option<String>,
    pub arch: crate::images::catalog::Arch,
    /// `Disk` or `Kernel`; firmware is operators' (I8).
    pub kind: crate::images::ImageKind,
    /// A kernel's initramfs, sent after the kernel in the same upload.
    pub initrd_size_bytes: Option<u64>,
    pub initrd_sha256: Option<String>,
    /// A kernel image's default `kernel_args`.
    pub cmdline: Option<String>,
}

/// Uploads into a project (spec/36-image-service.md I4, §5): the record
/// here, the bytes on the node that stages them (`images/upload.rs`),
/// reached over the cluster port when it isn't this one.
impl VmManager {
    /// Starts an upload into `project`: a disk image `Uploading`, staged on
    /// this node (the leader, which runs every API write). Its name may not
    /// be a cluster image's (I2); its size counts against `image_gib` (I9).
    pub async fn create_upload(
        &self,
        project: &str,
        req: NewUpload,
        quota: QuotaMode,
    ) -> Result<(ImageResponse, Vec<QuotaOverrun>), VmManagerError> {
        use crate::images::{Image, ImageKind, ImageSource, ImageStatus, UploadInfo};
        let p = self
            .projects
            .get(project)?
            .ok_or_else(|| TenancyError::NotFound(project.to_string()))?;
        crate::images::validate_name("image", &req.name)?;
        let settings = &self.images.settings;
        let kernel = match req.kind {
            ImageKind::Disk => false,
            ImageKind::Kernel => true,
            ImageKind::Firmware => {
                return Err(invalid(
                    "firmware isn't uploaded into a project: an operator pulls it (spec/36-image-service.md I8)",
                ));
            }
        };
        let (max, what) = if kernel {
            (settings.max_kernel_size, "GLIDEX_MAX_KERNEL_SIZE")
        } else {
            (settings.max_image_size, "GLIDEX_MAX_IMAGE_SIZE")
        };
        if req.size_bytes == 0 || req.size_bytes > max {
            return Err(invalid(format!(
                "the upload is 1 byte to {} MiB ({what})",
                max >> 20
            )));
        }
        if !kernel && (req.initrd_size_bytes.is_some() || req.cmdline.is_some()) {
            return Err(invalid(
                "an initramfs and a command line go with a kernel upload",
            ));
        }
        let initrd = req.initrd_size_bytes.unwrap_or(0);
        if initrd > settings.max_initrd_size {
            return Err(invalid(format!(
                "the initramfs is up to {} MiB (GLIDEX_MAX_INITRD_SIZE)",
                settings.max_initrd_size >> 20
            )));
        }
        let sha = |v: &Option<String>| -> Result<Option<String>, VmManagerError> {
            match v {
                Some(s) => {
                    let s = s.trim().to_ascii_lowercase();
                    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(invalid("a sha256 is 64 hex characters"));
                    }
                    Ok(Some(s))
                }
                None => Ok(None),
            }
        };
        let declared = sha(&req.sha256)?;
        let initrd_sha = sha(&req.initrd_sha256)?;
        if initrd == 0 && initrd_sha.is_some() {
            return Err(invalid("initrd_sha256 goes with initrd_size_bytes"));
        }
        let total = req.size_bytes + initrd;
        let vms = self.vms.write().await;
        self.images.project_image_name_free(project, &req.name)?;
        let usage = self.usage_locked(project, &vms)?;
        let mut bypassed = Vec::new();
        let delta = Delta {
            image_gib: gib_ceil(total),
            ..Default::default()
        };
        self.apply_quotas(&p, &usage, &delta, quota, &mut bypassed, &vms)?;
        let mut img: Image = serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "name": req.name,
            "kind": req.kind,
            "source": ImageSource::Upload { declared_sha256: declared },
            "status": ImageStatus::Uploading,
            "format": if kernel {
                crate::images::qemu_img::DiskFormat::Raw
            } else {
                crate::images::qemu_img::DiskFormat::Qcow2
            },
            "virtual_size_bytes": 0,
            "file_size_bytes": 0,
            "sha256": "",
            "arch": req.arch,
            "created_at": crate::images::now(),
            "project": project,
            "upload": UploadInfo {
                node: if self.cluster().is_some() { self.local_node_id() } else { String::new() },
                size_bytes: total,
                kernel_bytes: kernel.then_some(req.size_bytes),
            },
        }))
        .map_err(|e| VmManagerError::Image(ImageError::Io(e.to_string())))?;
        img.cmdline = req.cmdline;
        img.download.initrd_sha256 = initrd_sha;
        self.images.insert_image_with(&img, None)?;
        drop(vms);
        let images = self.images.clone();
        let _ = tokio::task::spawn_blocking(move || images.sweep_uploads()).await;
        Ok((self.images.image_response(&img, false), bypassed))
    }

    /// The upload `id` names, if it is one.
    fn upload_of(&self, id: &str) -> Result<crate::images::Image, VmManagerError> {
        let img = self.images.get_image(id)?;
        if img.upload.is_none() || img.status != crate::images::ImageStatus::Uploading {
            return Err(
                ImageError::NotReady(format!("image {} isn't being uploaded", img.name)).into(),
            );
        }
        Ok(img)
    }

    /// Records this node's copy of a finished upload it staged, before the
    /// image is written `Ready`: a leader without the file that saw it
    /// `Ready` with no copy anywhere would mark it `Missing`.
    fn record_staged_copy(
        &self,
        id: &str,
        finished: &crate::images::upload::Finished,
    ) -> Result<(), VmManagerError> {
        use crate::controller::image_cache::{CachePhase, CacheRow};
        self.put_cache_row(
            id,
            Some(CacheRow {
                phase: CachePhase::Ready,
                bytes: finished.file_size,
                verified_at: crate::tenancy::now(),
                error: String::new(),
                extracted: None,
                home: false,
                raw_sha256: None,
                volume: None,
                derived: false,
                idle: false,
            }),
        )
    }

    /// Whether `img`'s bytes are staged on this node.
    fn staged_here(&self, img: &crate::images::Image) -> bool {
        img.upload
            .as_ref()
            .is_some_and(|u| u.node.is_empty() || u.node == self.local_node_id())
    }

    /// One request to the node staging an upload (§5): its answer, or its
    /// error as this node's.
    async fn upload_peer(
        &self,
        img: &crate::images::Image,
        method: axum::http::Method,
        path: String,
        body: axum::body::Bytes,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value, VmManagerError> {
        let node = img
            .upload
            .as_ref()
            .map(|u| u.node.clone())
            .unwrap_or_default();
        let gone = || {
            ImageError::NotReady(format!(
                "node {node}, which holds this upload's bytes, can't be reached: start the upload again"
            ))
        };
        let cluster = self.cluster().ok_or_else(gone)?;
        let addr = self
            .nodes()
            .get(&node)
            .ok()
            .flatten()
            .and_then(|r| r.status.advertise)
            .ok_or_else(gone)?;
        let reply = cluster
            .client
            .request_timeout(
                crate::cluster::net::Target::node(node.clone(), addr),
                method,
                &path,
                &[],
                body,
                timeout,
            )
            .await
            .map_err(|_| gone())?;
        let v: serde_json::Value = serde_json::from_slice(&reply.body).unwrap_or_default();
        if reply.status.is_success() {
            return Ok(v);
        }
        let msg = v["message"]
            .as_str()
            .unwrap_or("the upload's node refused")
            .to_string();
        Err(match reply.status.as_u16() {
            400 => ImageError::InvalidImage(msg),
            404 => ImageError::NotFound(msg),
            409 => ImageError::NotReady(msg),
            _ => ImageError::Io(msg),
        }
        .into())
    }

    /// Writes a range of upload `id` (§5), on the node staging it.
    pub async fn upload_range(
        &self,
        id: &str,
        offset: u64,
        bytes: axum::body::Bytes,
    ) -> Result<crate::images::upload::UploadState, VmManagerError> {
        let img = self.upload_of(id)?;
        if self.staged_here(&img) {
            let images = self.images.clone();
            return tokio::task::spawn_blocking(move || images.upload_range(&img, offset, &bytes))
                .await
                .map_err(|e| VmManagerError::Image(ImageError::Io(e.to_string())))?
                .map_err(Into::into);
        }
        let path = format!("/cluster/v1/uploads/{}?offset={offset}", img.id);
        let v = self
            .upload_peer(
                &img,
                axum::http::Method::PUT,
                path,
                bytes,
                std::time::Duration::from_secs(120),
            )
            .await?;
        serde_json::from_value(v).map_err(|e| VmManagerError::Image(ImageError::Io(e.to_string())))
    }

    /// What upload `id` has received, from the node staging it.
    pub async fn upload_state(
        &self,
        id: &str,
    ) -> Result<crate::images::upload::UploadState, VmManagerError> {
        let img = self.upload_of(id)?;
        if self.staged_here(&img) {
            return Ok(self.images.upload_state(&img)?);
        }
        let path = format!("/cluster/v1/uploads/{}", img.id);
        let v = self
            .upload_peer(
                &img,
                axum::http::Method::GET,
                path,
                Default::default(),
                std::time::Duration::from_secs(30),
            )
            .await?;
        serde_json::from_value(v).map_err(|e| VmManagerError::Image(ImageError::Io(e.to_string())))
    }

    /// Ends upload `id` (§5): once every byte has come, the node staging it
    /// checks it (I5) and installs it, and the image is `Ready`; a refusal
    /// fails the image with the reason. Missing bytes end nothing.
    pub async fn finish_upload(&self, id: &str) -> Result<ImageResponse, VmManagerError> {
        let img = self.upload_of(id)?;
        let state = self.upload_state(id).await?;
        if let Some((s, e)) = crate::images::upload::first_gap(&state.received, state.size_bytes) {
            return Err(ImageError::NotReady(format!(
                "bytes {s}–{e} of the {} haven't come: send them, then finish",
                state.size_bytes
            ))
            .into());
        }
        let done = if self.staged_here(&img) {
            match self.images.finish_upload_files(&img).await {
                Ok(f) => self
                    .record_staged_copy(id, &f)
                    .map(|()| f)
                    .map_err(|e| ImageError::Io(e.to_string())),
                Err(e) => Err(e),
            }
        } else {
            let path = format!("/cluster/v1/uploads/{}/finish", img.id);
            match self
                .upload_peer(
                    &img,
                    axum::http::Method::POST,
                    path,
                    Default::default(),
                    std::time::Duration::from_secs(3 * 3600),
                )
                .await
            {
                Ok(v) => serde_json::from_value::<crate::images::upload::Finished>(v)
                    .map_err(|e| ImageError::Io(format!("the upload's node answered: {e}"))),
                Err(VmManagerError::Image(e)) => Err(e),
                Err(e) => Err(ImageError::Io(e.to_string())),
            }
        };
        let mut now = self.images.get_image(id)?;
        now.upload = None;
        let result = match done {
            Ok(finished) => {
                finished.apply(&mut now);
                Ok(())
            }
            Err(e) => {
                now.status = crate::images::ImageStatus::Failed {
                    reason: e.to_string(),
                };
                Err(e)
            }
        };
        self.images.put_image(&now)?;
        result?;
        Ok(self.images.image_response(&now, false))
    }
}

fn gib_ceil(bytes: u64) -> u64 {
    bytes.div_ceil(1 << 30)
}

/// The node-side answers to relayed requests, backed by the manager.
struct HandlersOf(Weak<VmManager>);

/// An upload this node stages, or why not (status, message).
fn staged_upload(m: &VmManager, id: &str) -> Result<crate::images::Image, (u16, String)> {
    let img = m.upload_of(id).map_err(|e| (409, e.to_string()))?;
    if !m.staged_here(&img) {
        return Err((409, format!("this node doesn't stage upload {id}")));
    }
    Ok(img)
}

/// What an image's copy row shows (`GET /images/{id}`'s `copies`); the
/// caller says whose copy it is.
fn copy_of_row(row: crate::controller::image_cache::CacheRow) -> images::ImageCopy {
    use crate::controller::image_cache::CachePhase;
    images::ImageCopy {
        node: String::new(),
        node_name: None,
        state: match row.phase {
            CachePhase::Downloading => "downloading",
            CachePhase::Ready => "ready",
            CachePhase::Failed => "failed",
        }
        .to_string(),
        bytes: row.bytes,
        error: row.error,
        pinned: false,
        datastore: None,
        datastore_name: None,
        home: false,
        raw_sha256: row.raw_sha256,
        derived: row.derived,
        idle: row.idle,
    }
}

fn upload_err(e: ImageError) -> (u16, String) {
    let code = match &e {
        ImageError::InvalidImage(_) => 400,
        ImageError::NotFound(_) => 404,
        ImageError::NotReady(_) | ImageError::Busy(_) => 409,
        _ => 500,
    };
    (code, e.to_string())
}

impl crate::cluster::runtime::NodeHandlers for HandlersOf {
    fn upload_range<'a>(
        &'a self,
        id: &'a str,
        offset: u64,
        bytes: bytes::Bytes,
    ) -> crate::cluster::runtime::UploadReply<'a> {
        Box::pin(async move {
            let m = self.0.upgrade().ok_or((503, "shutting down".to_string()))?;
            let img = staged_upload(&m, id)?;
            let images = m.images.clone();
            let state =
                tokio::task::spawn_blocking(move || images.upload_range(&img, offset, &bytes))
                    .await
                    .map_err(|e| (500, e.to_string()))?
                    .map_err(upload_err)?;
            serde_json::to_value(state).map_err(|e| (500, e.to_string()))
        })
    }

    fn upload_state<'a>(&'a self, id: &'a str) -> crate::cluster::runtime::UploadReply<'a> {
        Box::pin(async move {
            let m = self.0.upgrade().ok_or((503, "shutting down".to_string()))?;
            let img = staged_upload(&m, id)?;
            let state = m.images.upload_state(&img).map_err(upload_err)?;
            serde_json::to_value(state).map_err(|e| (500, e.to_string()))
        })
    }

    fn upload_finish<'a>(&'a self, id: &'a str) -> crate::cluster::runtime::UploadReply<'a> {
        Box::pin(async move {
            let m = self.0.upgrade().ok_or((503, "shutting down".to_string()))?;
            let img = staged_upload(&m, id)?;
            let finished = m
                .images
                .finish_upload_files(&img)
                .await
                .map_err(upload_err)?;
            m.record_staged_copy(id, &finished)
                .map_err(|e| (500, e.to_string()))?;
            serde_json::to_value(finished).map_err(|e| (500, e.to_string()))
        })
    }

    fn vm_stats(&self, vm_id: &str) -> Option<serde_json::Value> {
        let m = self.0.upgrade()?;
        let meter = m.meter()?;
        Some(crate::api::live_vm_stats(&meter, vm_id))
    }

    fn image_file(&self, id: &str, part: &str) -> Option<std::path::PathBuf> {
        let m = self.0.upgrade()?;
        let img = m.images.get_image(id).ok()?;
        let p = match (part, img.kind) {
            // Without a copy of its own, a node serves a shared datastore's
            // it reaches, the images' home first (spec/36-image-service.md §7).
            ("main", _) => {
                // A copy converted from a raw copy is not the image's
                // bytes (I13).
                let own = m.images.image_file(&img);
                if own.exists() && !m.own_copy_derived(&img.id) {
                    return Some(own);
                }
                return m.shared_file_here(&img.id);
            }
            ("vars", crate::images::ImageKind::Firmware) => {
                m.images.firmware_vars_template(&img.id)
            }
            ("initrd", crate::images::ImageKind::Kernel) => m.images.kernel_initrd_path(&img.id),
            _ => return None,
        };
        // Likewise a firmware's template and a kernel's initramfs (I16).
        if p.exists() {
            return Some(p);
        }
        if m.images.image_file(&img).exists() {
            return None;
        }
        m.shared_part_here(&img, part)
    }

    fn ovn_status<'a>(
        &'a self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            let m = self.0.upgrade().ok_or("shutting down")?;
            m.local_ovn_status().await
        })
    }

    fn topology(&self) -> Option<serde_json::Value> {
        let m = self.0.upgrade()?;
        serde_json::to_value(m.local_topology()).ok()
    }

    fn device_op(&self, address: &str, op: &str) -> Result<serde_json::Value, (String, String)> {
        let m = self
            .0
            .upgrade()
            .ok_or(("unavailable".to_string(), "shutting down".to_string()))?;
        m.local_device_op(address, op).map_err(|e| match e {
            VmManagerError::Network(NetError::Netd(b)) => (b.code, b.message),
            e => ("internal".to_string(), e.to_string()),
        })
    }

    fn left_ovn<'a>(
        &'a self,
        node: &'a crate::node::Node,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if let Some(m) = self.0.upgrade()
                && let Err(e) = m.leave_ovn_membership(node, true).await
            {
                tracing::warn!(node = %node.spec.name, "taking a departed node out of OVN: {}", e);
            }
        })
    }

    fn departed(&self) {
        if crate::cluster::departure::EXIT_ON_DEPARTURE.load(std::sync::atomic::Ordering::Relaxed) {
            // The service manager starts it again, and startup finishes the switch.
            tracing::warn!("restarting to continue as a standalone host");
            // A non-zero status: the unit restarts on failure.
            std::process::exit(75);
        }
    }
}

/// `prepare` or `release` PCI device `address` through `netd`
/// (spec/22-host-topology.md §5.3), or `sriov-<N>`: give the PF N VFs
/// (§10.1).
fn device_op_on(netd: &Netd, address: &str, op: &str) -> Result<serde_json::Value, VmManagerError> {
    let address = address.to_string();
    let r = match op {
        "prepare" | "prepare-rescan" => netd.call(Op::PrepareDevice {
            rescan: op == "prepare-rescan",
            address,
            bar_mib: None,
        }),
        "release" => netd.call(Op::ReleaseDevice { address }),
        // The node's DPU, by its `dpu.json` id (spec/31-dpu.md §12.4):
        // read-only, through the same node API as its other devices.
        "dpu-probe" => netd.call(Op::DpuProbe { id: Some(address) }),
        "dpu-ports" => netd.call(Op::DpuListPorts),
        _ if let Some(vfs) = op.strip_prefix("sriov-").and_then(|n| n.parse().ok()) => {
            netd.call(Op::SetSriovVfs { address, vfs })
        }
        _ => {
            return Err(VmManagerError::Network(NetError::Invalid(format!(
                "no device op {op}"
            ))));
        }
    };
    r.map_err(VmManagerError::Network)
}

/// Give each NIC without a MAC the one derived from the VM id and the
/// lowest NIC index whose MAC no other NIC has: after a detach, a new NIC
/// mustn't take the MAC a kept one already has. Nor one `taken` says
/// another VM has on the NIC's network.
fn fill_macs(vm_id: &str, networks: &mut [NetworkAttachment], taken: impl Fn(&str, &str) -> bool) {
    for i in 0..networks.len() {
        if networks[i].mac.is_some() {
            continue;
        }
        let network = &networks[i].network;
        let mac = (0..glidex_ovs::names::MAX_NICS)
            .filter_map(|n| glidex_ovs::names::mac_address(vm_id, n).ok())
            .find(|m| {
                !networks
                    .iter()
                    .any(|a| a.mac.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(m)))
                    && !taken(network, m)
            });
        networks[i].mac = mac;
    }
}

/// What to say about bare project names in device grants that several
/// projects have (spec/22-host-topology.md H26).
pub fn ambiguous_grant_message(what: &str, bad: &[(String, usize)]) -> String {
    let names: Vec<String> = bad
        .iter()
        .map(|(name, n)| format!("{name} ({n} projects)"))
        .collect();
    format!(
        "{what} names projects by a name that several projects have: {}. Name each as <tenant>/<project> or by its id",
        names.join(", ")
    )
}

/// [`VmManager::probe_dpus`], for a caller that holds only netd.
pub(crate) fn probe_dpus(netd: &Netd) -> Option<Vec<crate::node::DpuStatus>> {
    match netd.call::<serde_json::Value>(Op::DpuProbe { id: None }) {
        Ok(p) => {
            let id = p.get("id").and_then(|v| v.as_str()).map(String::from);
            let ovn = id.as_ref().and_then(|id| {
                netd.call::<serde_json::Value>(Op::DpuOvnStatus { id: id.clone() })
                    .ok()
            });
            let (chassis, connected) = dpu_chassis_connected(ovn.as_ref());
            Some(
                crate::node::DpuStatus::from_probe(&p, chassis, connected)
                    .into_iter()
                    .collect(),
            )
        }
        Err(NetError::Netd(b)) if b.code == "unsupported" => Some(Vec::new()),
        Err(_) => None,
    }
}

/// A DPU's chassis and whether it is connected, from its OVN status: a
/// chassis whose controller runs and holds its SB connection. A controller
/// the SB refuses (its CA rotated away) is not connected, so the next OVN
/// pass enrols the DPU again with the current CA (spec/31-dpu.md §8.3). An
/// agent that doesn't report the connection is taken at its controller.
fn dpu_chassis_connected(ovn: Option<&serde_json::Value>) -> (Option<String>, bool) {
    let field = |k: &str| ovn.and_then(|o| o.get(k));
    let chassis = field("chassis").and_then(|c| c.as_str()).map(String::from);
    let running = field("controller_running").and_then(|v| v.as_bool()) == Some(true);
    let sb = field("sb_connected")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let connected = chassis.is_some() && running && sb;
    (chassis, connected)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy shows a raw home copy's digest and whether it was converted
    /// from one (spec/36-image-service.md I12, I13), so a check can see
    /// which nodes hold the original bytes.
    #[test]
    fn a_copy_shows_its_raw_digest_and_whether_it_was_converted() {
        use crate::controller::image_cache::{CachePhase, CacheRow};
        let row = |raw: Option<&str>, derived| CacheRow {
            phase: CachePhase::Ready,
            bytes: 10,
            verified_at: 0,
            error: String::new(),
            extracted: None,
            home: false,
            raw_sha256: raw.map(str::to_string),
            volume: None,
            derived,
            idle: false,
        };
        let home = copy_of_row(row(Some("abc"), false));
        assert_eq!(home.state, "ready");
        assert_eq!(home.raw_sha256.as_deref(), Some("abc"));
        assert!(!home.derived);
        let converted = copy_of_row(row(None, true));
        assert!(converted.derived);
        let v = serde_json::to_value(&converted).unwrap();
        assert_eq!(v["derived"], true);
        assert!(v.get("raw_sha256").is_none());
        let original = serde_json::to_value(copy_of_row(row(None, false))).unwrap();
        assert!(original.get("derived").is_none(), "{original}");
    }

    /// A DPU whose controller runs but has lost the SB is not connected, so
    /// it is enrolled again; an agent that predates the field is taken at
    /// its controller.
    #[test]
    fn a_dpu_chassis_is_connected_only_while_its_controller_holds_the_sb() {
        let st = |v: serde_json::Value| dpu_chassis_connected(Some(&v));
        let c = Some("node:n1-dpu".to_string());
        let up = serde_json::json!({"chassis": "node:n1-dpu", "controller_running": true, "sb_connected": true});
        assert_eq!(st(up), (c.clone(), true));
        let refused = serde_json::json!({"chassis": "node:n1-dpu", "controller_running": true, "sb_connected": false});
        assert_eq!(st(refused), (c.clone(), false));
        let older = serde_json::json!({"chassis": "node:n1-dpu", "controller_running": true});
        assert_eq!(st(older), (c.clone(), true));
        let stopped = serde_json::json!({"chassis": "node:n1-dpu", "controller_running": false, "sb_connected": false});
        assert_eq!(st(stopped), (c, false));
        assert_eq!(
            st(serde_json::json!({"controller_running": true, "sb_connected": true})),
            (None, false)
        );
        assert_eq!(dpu_chassis_connected(None), (None, false));
    }

    /// A generated MAC another VM has on the NIC's network is passed over.
    #[test]
    fn generated_macs_pass_over_taken_ones() {
        let id = "0123456789abcdef";
        let derived = |n| glidex_ovs::names::mac_address(id, n).unwrap();
        let mut nets = vec![
            NetworkAttachment {
                network: "a".into(),
                mac: None,
                queue_pairs: None,
                port_security: true,
                allowed_addresses: vec![],
                down: false,
            },
            NetworkAttachment {
                network: "b".into(),
                mac: None,
                queue_pairs: None,
                port_security: true,
                allowed_addresses: vec![],
                down: false,
            },
        ];
        let first = derived(0);
        fill_macs(id, &mut nets, |n, m| {
            n == "a" && m.eq_ignore_ascii_case(&first)
        });
        assert_eq!(nets[0].mac.as_deref(), Some(derived(1).as_str()));
        // On b the first is free, and no two NICs share one.
        assert_eq!(nets[1].mac.as_deref(), Some(derived(0).as_str()));
    }

    /// #322: a restart's probe, run before `initialize` has loaded the VMs,
    /// let go of the holds of VMs running here. Until the VMs are loaded no
    /// disk has a node; after, only a VM placed on a node gives one.
    #[test]
    fn holds_name_a_node_only_for_a_loaded_vm_with_a_placement() {
        use crate::images::qemu_img::DiskFormat;
        use crate::images::{Disk, DiskOrigin};
        let dir = tempfile::tempdir().unwrap();
        let manager = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
        let disk = |id: &str, vm: Option<&str>| {
            let mut d = Disk::new(
                id.into(),
                id.into(),
                String::new(),
                DiskFormat::Qcow2,
                1 << 20,
                DiskOrigin::Blank,
            );
            d.datastore = "hs".into();
            d.attached_to = vm.map(String::from);
            manager.images.put_disk(&d).unwrap();
            crate::datastore::hyperstor::volume_id(&d)
        };
        let here = disk("d-here", Some("vm-here"));
        let away = disk("d-away", Some("vm-away"));
        let starting = disk("d-starting", Some("vm-starting"));
        let unknown = disk("d-unknown", Some("vm-unknown"));
        let loose = disk("d-loose", None);
        let attached = vec![
            here.clone(),
            away.clone(),
            starting.clone(),
            unknown.clone(),
            loose.clone(),
        ];

        // Before the VMs are loaded: nothing to go on.
        assert!(manager.hold_nodes("hs").is_none());

        let config = test_config(serde_json::json!({
            "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": ""
        }));
        let placed = |node: &str| crate::models::Placement {
            node: node.into(),
            at: 0,
            page_kib: None,
            numa_node: None,
            numa: Vec::new(),
            cpus: Vec::new(),
            pool_devices: Vec::new(),
            dpu_nics: Vec::new(),
        };
        {
            let mut vms = manager.vms.blocking_write();
            for (id, node) in [
                ("vm-here", Some("node-a")),
                ("vm-away", Some("node-b")),
                ("vm-starting", None),
            ] {
                let mut vm = Vm::new(id.into(), config.clone());
                vm.id = id.into();
                vm.status.placement = node.map(placed);
                vms.insert(id.into(), vm);
            }
        }
        // Loaded but not marked: still nothing.
        assert!(manager.hold_nodes("hs").is_none());
        manager
            .vms_loaded
            .store(true, std::sync::atomic::Ordering::Release);

        let disks = manager.hold_nodes("hs").unwrap();
        let node_of = |v: &str| {
            disks
                .iter()
                .find(|(d, _)| d == v)
                .map(|(_, n)| n.clone())
                .unwrap()
        };
        assert_eq!(node_of(&here).as_deref(), Some("node-a"));
        assert_eq!(node_of(&away).as_deref(), Some("node-b"));
        assert_eq!(node_of(&starting), None, "a VM placed nowhere");
        assert_eq!(node_of(&unknown), None, "a VM not known here");
        assert_eq!(node_of(&loose), None, "a disk attached to no VM");
        assert!(manager.hold_nodes("other").unwrap().is_empty());
        // Only the disk of the VM placed on another node is let go.
        assert_eq!(
            crate::datastore::hyperstor::stale_here(&attached, &disks, "node-a"),
            [away]
        );
    }

    fn test_config(json: serde_json::Value) -> VmConfig {
        serde_json::from_value(json).unwrap()
    }

    /// #769: a status write that reached the store but not yet the cache
    /// (another node's, through Raft) outlives a spec write made from the
    /// cache in between.
    #[tokio::test]
    async fn a_spec_write_keeps_a_status_stored_behind_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
        let mut vm = Vm::new(
            "v".into(),
            test_config(serde_json::json!({
                "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": ""
            })),
        );
        vm.spec.power = PowerState::Running;
        manager.store.save(&vm).unwrap();
        manager.vms.write().await.insert(vm.id.clone(), vm.clone());

        // The VM's node reports it running: in the store only.
        let mut reported = vm.clone();
        reported.status.phase = VmPhase::Running;
        reported.status.observed_generation = vm.generation;
        reported.status.launch_failures = 3;
        reported.resource_version += 1;
        manager.store.save(&reported).unwrap();

        let (out, _) = manager
            .set_power(
                &vm.id,
                PowerState::Stopped,
                Some(5),
                QuotaMode::MayExceed,
                "t",
                None,
            )
            .await
            .unwrap();
        let stored = manager
            .store
            .load_all()
            .unwrap()
            .into_iter()
            .find(|v| v.id == vm.id)
            .unwrap();
        assert_eq!(stored, out, "the cache holds what was written");
        assert_eq!(stored.status, reported.status, "the reported status stays");
        assert_eq!(stored.spec.power, PowerState::Stopped);
        assert_eq!(stored.spec.stop_grace_secs, 5);
        assert_eq!(stored.generation, vm.generation + 1);
        assert_eq!(stored.resource_version, reported.resource_version + 1);
    }

    /// spec/31-dpu.md §12.2: a DPU NIC's VF is held like a VFIO device, so
    /// another VM can't be given it.
    #[tokio::test]
    async fn a_dpu_nics_vf_is_held_by_its_vm() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
        let config = || {
            test_config(serde_json::json!({
                "vcpu_count": 1, "mem_size_mib": 256,
                "kernel_image_path": "/k", "rootfs_path": "/r", "kernel_args": ""
            }))
        };
        let web = manager.create_vm("web".into(), config()).await.unwrap();
        let other = manager.create_vm("other".into(), config()).await.unwrap();
        {
            let mut vms = manager.vms.write().await;
            vms.get_mut(&web.id).unwrap().status.nics = vec![crate::models::NicStatus {
                network: "n".into(),
                nic_index: 1,
                mac: "02:00:00:00:00:02".into(),
                port: Some("en3f0pf0sf3000".into()),
                ipv4: None,
                port_ok: true,
                metadata_index: None,
                backend: Some(glidex_dpu::Backend::Dpu),
                vfio: Some("0000:61:02.3".into()),
                down: false,
            }];
        }
        let claims = manager.local_device_claims().await;
        assert_eq!(claims["0000:61:02.3"], "web (dpu port web/1)");

        let err = manager
            .attach_device(&other.id, "/sys/bus/pci/devices/0000:61:02.3".into(), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("0000:61:02.3") && err.contains("dpu port web/1"),
            "{err}"
        );
        // The VM that holds it isn't refused its own VF (a restart).
        assert!(
            manager
                .refuse_claimed_devices(
                    &*manager.vms.read().await,
                    &manager.local_node_id(),
                    &["0000:61:02.3".into()],
                    Some(&web.id),
                )
                .is_ok()
        );
    }

    /// §7.7: a VM being deleted keeps its name until it is gone, so neither
    /// a rename nor a create takes it, and the VM itself can't be renamed.
    #[tokio::test]
    async fn a_vm_being_deleted_keeps_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
        let config = || {
            test_config(serde_json::json!({
                "vcpu_count": 1, "mem_size_mib": 256,
                "kernel_image_path": "/k", "rootfs_path": "/r", "kernel_args": ""
            }))
        };
        let going = manager.create_vm("going".into(), config()).await.unwrap();
        let other = manager.create_vm("other".into(), config()).await.unwrap();
        // As delete_vm leaves a VM whose instance the controller must stop.
        manager
            .vms
            .write()
            .await
            .get_mut(&going.id)
            .unwrap()
            .deletion_requested_at = Some(tenancy::now());
        async fn rename(m: &VmManager, id: &str, name: &str) -> Result<Vm, VmManagerError> {
            let patch = VmPatch {
                name: Some(name.into()),
                ..Default::default()
            };
            m.patch_vm(id, patch, QuotaMode::Enforce, "test", None)
                .await
                .map(|(vm, _)| vm)
        }

        let err = rename(&manager, &other.id, "going").await.unwrap_err();
        assert!(
            matches!(err, VmManagerError::VmAlreadyExists(ref n) if n == "going"),
            "{err}"
        );
        let err = manager
            .create_vm("going".into(), config())
            .await
            .unwrap_err();
        assert!(matches!(err, VmManagerError::VmAlreadyExists(_)), "{err}");
        let err = rename(&manager, &going.id, "gone").await.unwrap_err();
        assert!(matches!(err, VmManagerError::Deleting(_)), "{err}");
        assert_eq!(manager.get_vm(&going.id).await.unwrap().name, "going");
    }

    #[test]
    fn elasticity_checks_bounds() {
        let ok = test_config(serde_json::json!({
            "vcpu_count": 4, "min_vcpus": 2, "max_vcpus": 8, "cpu_weight": 200,
            "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        assert!(VmManager::check_elasticity(&ok).is_ok());

        let bad_min = test_config(serde_json::json!({
            "vcpu_count": 2, "min_vcpus": 4, "max_vcpus": 8,
            "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        assert!(VmManager::check_elasticity(&bad_min).is_err());

        let bad_max = test_config(serde_json::json!({
            "vcpu_count": 8, "min_vcpus": 2, "max_vcpus": 4,
            "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        assert!(VmManager::check_elasticity(&bad_max).is_err());
    }

    #[test]
    fn scale_to_zero_pylon_only() {
        let pylon = test_config(serde_json::json!({
            "vcpu_count": 2, "min_vcpus": 0, "max_vcpus": 4, "hypervisor": "pylon",
            "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        assert!(VmManager::check_elasticity(&pylon).is_ok());

        let ch = test_config(serde_json::json!({
            "vcpu_count": 2, "min_vcpus": 0, "max_vcpus": 4, "hypervisor": "cloudhypervisor",
            "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        let err = VmManager::check_elasticity(&ch).unwrap_err();
        assert!(err.to_string().contains("scale-to-zero"), "{err}");
    }

    /// P25: aarch64 VMs have fixed vCPUs.
    #[test]
    fn aarch64_vms_are_not_elastic() {
        let elastic = test_config(serde_json::json!({
            "vcpu_count": 2, "min_vcpus": 1, "max_vcpus": 4,
            "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        let fixed = test_config(serde_json::json!({
            "vcpu_count": 2, "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        assert!(VmManager::check_vcpus_resizable(&elastic, "aarch64").is_err());
        assert!(VmManager::check_vcpus_resizable(&elastic, "x86_64").is_ok());
        assert!(VmManager::check_vcpus_resizable(&elastic, "").is_ok());
        assert!(VmManager::check_vcpus_resizable(&fixed, "aarch64").is_ok());
    }

    #[test]
    fn pylon_max_vcpus_cap() {
        let over = test_config(serde_json::json!({
            "vcpu_count": 2, "min_vcpus": 1, "max_vcpus": 128, "hypervisor": "pylon",
            "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        assert!(VmManager::check_elasticity(&over).is_err());
    }

    #[test]
    fn cpu_weight_bounds() {
        let zero = test_config(serde_json::json!({
            "vcpu_count": 2, "cpu_weight": 0,
            "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        assert!(VmManager::check_elasticity(&zero).is_err());

        let high = test_config(serde_json::json!({
            "vcpu_count": 2, "cpu_weight": 20000,
            "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        assert!(VmManager::check_elasticity(&high).is_err());
    }

    #[test]
    fn dedicated_cannot_be_elastic() {
        let ded = test_config(serde_json::json!({
            "vcpu_count": 2, "min_vcpus": 1, "max_vcpus": 4, "cpu_policy": "dedicated",
            "mem_size_mib": 1024, "rootfs_path": "/r", "kernel_args": ""
        }));
        assert!(VmManager::check_elasticity(&ded).is_err());
    }
}
