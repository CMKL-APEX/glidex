use crate::hypervisor::HypervisorType;
use glidex_ovs::vm_port::VmPortBinding;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use uuid::Uuid;

/// Expand a leading `~` or `~/` to the user's home directory. Hypervisors
/// don't do shell-style expansion themselves, so paths like
/// `~/.glidex/rootfs.ext4` need to be resolved before being passed to
/// qemu-system-x86_64 / cloud-hypervisor.
pub(crate) fn expand_tilde(path: String) -> String {
    if path == "~" {
        return dirs::home_dir()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or(path);
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    path
}

/// A VM's state as the API shows it, derived from the observed
/// [`VmPhase`] (spec/12-reconciliation.md §7.4).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum VmState {
    Created,
    Starting,
    Running,
    Paused,
    Stopping,
    Stopped,
    Failed,
    Unknown,
}

impl std::fmt::Display for VmState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = serde_json::to_value(self)
            .ok()
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        f.write_str(&s)
    }
}

/// What the user wants the VM to be doing (`spec.power`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PowerState {
    Running,
    Paused,
    #[default]
    Stopped,
}

/// What to do when the hypervisor dies without being asked to (§7.5).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RestartPolicy {
    #[default]
    OnFailure,
    Never,
}

/// What to do with a VM that should be running after a host reboot (D10).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum HostBootPolicy {
    #[default]
    Resume,
    Stop,
}

/// What the VM controller last observed (§7.2).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VmPhase {
    #[default]
    Stopped,
    Provisioning,
    Starting,
    Running,
    Paused,
    Stopping,
    Failed,
    Unknown,
}

/// The longest grace a stop may give the guest (§7.1).
pub const MAX_STOP_GRACE_SECS: u32 = 300;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VmConfig {
    pub vcpu_count: u8,
    /// Minimum active vCPUs (`0..=vcpu_count` on Pylon; `1..=vcpu_count` on CH/QEMU).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_vcpus: Option<u8>,
    /// Maximum active vCPUs (`vcpu_count..=64` on Pylon; `vcpu_count..=255` on CH/QEMU).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vcpus: Option<u8>,
    /// Relative CPU scheduling weight (`1..=10000`, default 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_weight: Option<u32>,
    pub mem_size_mib: u32,
    #[serde(default)]
    pub kernel_image_path: String,
    /// initramfs loaded with `kernel_image_path` (kernel boot only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initrd_path: Option<String>,
    /// UEFI firmware: Cloud Hypervisor's `CLOUDHV.fd`, or an OVMF code
    /// image (`OVMF_CODE*.fd`) for QEMU. When set, the guest boots from its
    /// disk's bootloader and `kernel_image_path` / `kernel_args` are
    /// ignored. For a firmware image (`firmware_image`) this is the image's
    /// file, so backends see one field either way: stored as the creating
    /// server's path, and replaced at launch with the placed node's copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_path: Option<String>,
    /// Firmware image (id) the VM boots through; see spec/10-images.md §7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_image: Option<String>,
    /// Kernel image (id) the VM boots directly (spec/23-kernel-boot.md §6).
    /// Its files fill `kernel_image_path` and `initrd_path`, as a firmware
    /// image fills `firmware_path`: replaced at launch with the placed
    /// node's copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_image: Option<String>,
    /// cloud-init NoCloud seed disk attached alongside the rootfs. Without
    /// one, a default seed is generated at start time (`cloud_init.rs`)
    /// when [`Self::generates_seed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_init_path: Option<String>,
    /// Whether the VM controller generates the seed (spec/23-kernel-boot.md
    /// K4), fixed at create. Absent in older records: firmware boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generate_seed: Option<bool>,
    /// Boot the kernel the guest installed: extract it from the root disk
    /// before a launch when the disk changed (spec/23-kernel-boot.md K11,
    /// §10.5). `kernel_image` is the kernel until the first extraction,
    /// and the fallback.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kernel_from_disk: bool,
    /// Username of a stored credential (`credentials.rs`) that the
    /// generated cloud-init seed provisions as the guest login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// The service account (a `SERVICE_ACCOUNT` token's id, of a project of
    /// the VM's tenant) whose glidex tokens the VM gets from its metadata
    /// endpoint (spec/29-workload-identity.md W5, W6). Changing it needs no
    /// restart: it applies to the next token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_account: Option<String>,
    /// `Some(false)`: the generated seed leaves out `glidex-meta`, the
    /// guest helper for the vsock metadata channel
    /// (spec/29-workload-identity.md W16). Unset: it goes on the seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_helper: Option<bool>,
    /// `Some(false)`: the generated seed leaves out `glidex-agent`, the
    /// guest agent (spec/33-agent-sandboxes.md D26). Unset: it goes on
    /// the seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_agent: Option<bool>,
    /// Path of the boot disk. For a managed root disk (`root_disk`) this
    /// is that disk's file, so backends see one field either way.
    pub rootfs_path: String,
    pub kernel_args: String,
    #[serde(default)]
    pub hypervisor: HypervisorType,
    /// Managed disk (id) the VM boots from; see spec/10-images.md §7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_disk: Option<String>,
    /// Managed data disks (ids), attached in order after the root disk.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_disks: Vec<String>,
    /// The root disk was created for this VM and is deleted with it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owns_root_disk: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vfio_devices: Vec<String>,
    /// Networks the VM's NICs attach to, in NIC order (spec §11.1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<NetworkAttachment>,
    /// Back guest RAM with hugepages (implies shared memory). Unset: only
    /// when its node has them to give a VM that gains from them
    /// ([`Self::implicit_hugepages`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hugepages: Option<bool>,
    /// `2M` or `1G`: the hugepage size for `hugepages`; absent: the node's
    /// default size (spec/22-host-topology.md §8a.3). At launch, the size the
    /// scheduler counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hugepage_size: Option<String>,
    /// Keep the VM's memory, CPUs and devices on one host NUMA node
    /// (spec/22-host-topology.md H5).
    #[serde(default, skip_serializing_if = "NumaPolicy::is_none")]
    pub numa_policy: NumaPolicy,
    /// Dedicated: each vCPU on a host CPU of its own (H6).
    #[serde(default, skip_serializing_if = "CpuPolicy::is_shared")]
    pub cpu_policy: CpuPolicy,
    /// Devices asked for by pool (spec/22-host-topology.md §6, §9); the
    /// scheduler picks them, `vfio_devices` names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<DeviceRequest>,
    /// `gpus`, as asked: already expanded into `devices`, the policies and
    /// the sizing; kept to show and to expand again (spec/27-gpu-vms.md §3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpus: Option<GpuRequest>,
    /// At launch: the host NUMA node guest RAM is bound to, and the host
    /// CPU of each vCPU (dedicated), from the placement. Never persisted.
    #[serde(skip)]
    pub host_numa_node: Option<u32>,
    /// At launch, `aligned` over several NUMA nodes: the placement's shares,
    /// one guest NUMA node each. Never persisted.
    #[serde(skip)]
    pub host_numa: Vec<NumaShare>,
    #[serde(skip)]
    pub vcpu_pins: Vec<u32>,
    /// At launch: the VFIO devices that share a switch on the host, a
    /// group each (spec/27-gpu-vms.md G21). Never persisted.
    #[serde(skip)]
    pub vfio_switch_groups: Vec<Vec<String>>,
    /// Host-side NIC bindings from glidex-netd, filled in by `start_vm`
    /// for the hypervisor; never persisted.
    #[serde(skip)]
    pub nic_bindings: Vec<NicBinding>,
    /// Format etc. of a managed root disk, filled in by `start_vm`; never
    /// persisted. `None`: user-supplied `rootfs_path`, format probed.
    #[serde(skip)]
    pub root_disk_binding: Option<VolumeBinding>,
    /// Managed data disks, filled in by `start_vm`; never persisted.
    #[serde(skip)]
    pub data_disk_bindings: Vec<VolumeBinding>,
    /// This VM's own copy of the OVMF variable store (QEMU firmware boot),
    /// filled in by `start_vm`; never persisted.
    #[serde(skip)]
    pub firmware_vars_path: Option<String>,
    /// The pristine variable store of a firmware image, filled in by
    /// `start_vm`; never persisted. `None`: found next to the code file.
    #[serde(skip)]
    pub firmware_vars_template: Option<String>,
    /// The VM's vsock device (spec/29-workload-identity.md §7.2), filled
    /// in by `start_vm`; never persisted. `None`: no device.
    #[serde(skip)]
    pub vsock: Option<VsockBinding>,
}

/// A VM's vsock device: its guest CID and, under Cloud Hypervisor, the
/// host's Unix socket for it (`crate::vsock`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VsockBinding {
    pub cid: u32,
    /// Cloud Hypervisor's hybrid vsock; `None` under QEMU (`vhost-vsock`).
    pub socket: Option<String>,
}

impl VmConfig {
    /// Minimum active vCPUs, defaulting to `vcpu_count`.
    pub fn effective_min_vcpus(&self) -> u8 {
        self.min_vcpus.unwrap_or(self.vcpu_count)
    }

    /// Maximum active vCPUs, defaulting to `vcpu_count`.
    pub fn effective_max_vcpus(&self) -> u8 {
        self.max_vcpus.unwrap_or(self.vcpu_count)
    }

    /// Relative CPU weight for cgroup / pylond, defaulting to 100.
    pub fn effective_cpu_weight(&self) -> u32 {
        self.cpu_weight.unwrap_or(100)
    }

    /// Whether guest RAM in hugepages was asked for.
    pub fn wants_hugepages(&self) -> bool {
        self.hugepages == Some(true)
    }

    /// Whether it has VFIO devices, by path or from a pool: the hypervisor
    /// then pins all of its memory.
    pub fn has_passthrough(&self) -> bool {
        !self.vfio_devices.is_empty() || !self.devices.is_empty()
    }

    /// Whether it may get hugepages without asking. A passthrough VM's
    /// `hugepages: false` keeps ordinary memory (spec/22-host-topology.md
    /// H36).
    pub fn implicit_hugepages(&self) -> bool {
        !self.wants_hugepages() && !(self.has_passthrough() && self.hugepages == Some(false))
    }

    /// True if the VM is configured to scale elastically.
    pub fn is_elastic(&self) -> bool {
        self.effective_min_vcpus() < self.effective_max_vcpus()
    }

    /// Whether the VM controller generates a cloud-init seed for it: never
    /// with a custom `cloud_init_path`; else as recorded at create, or,
    /// for records from before that, on firmware boot.
    pub fn generates_seed(&self) -> bool {
        self.cloud_init_path.is_none() && self.generate_seed.unwrap_or(self.firmware_path.is_some())
    }
}

/// What a hypervisor needs to open one managed disk (spec/24-storage.md §7).
pub use crate::datastore::VolumeBinding;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkAttachment {
    pub network: String,
    /// Filled in at create time (stable, derived from the VM id) if omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_pairs: Option<u8>,
    /// `false`: no port-security rules on this NIC's port
    /// (spec/09-networking.md decision 19); setting it is `setPortSecurity`.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub port_security: bool,
    /// Addresses or prefixes the NIC may send from besides its own
    /// (spec/09-networking.md decision 20); empty: none given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_addresses: Vec<String>,
    /// Held down: its port is plugged in but carries nothing until it is
    /// brought up (a fork's NIC; spec/33-agent-sandboxes.md D14).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub down: bool,
}

fn default_true() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

impl Default for NetworkAttachment {
    fn default() -> Self {
        Self {
            network: String::new(),
            mac: None,
            queue_pairs: None,
            port_security: true,
            allowed_addresses: Vec::new(),
            down: false,
        }
    }
}

/// What the hypervisor needs for one NIC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicBinding {
    pub id: String,
    pub mac: String,
    pub binding: VmPortBinding,
    pub queue_pairs: u8,
    pub mtu: Option<u16>,
}

/// The VM resource (spec/12-reconciliation.md §6.1, §7): what the user asked
/// for (`spec`) and what the VM controller last saw (`status`). Stored as
/// the `{meta, spec, status}` envelope (`store::VmRecord`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(into = "crate::store::VmRecord", from = "crate::store::VmRecord")]
pub struct Vm {
    pub id: String,
    pub name: String,
    /// Owning project id (spec/11-security.md §6).
    pub project: String,
    pub created_at: u64,
    pub generation: u64,
    pub resource_version: u64,
    pub deletion_requested_at: Option<u64>,
    pub finalizers: Vec<String>,
    pub spec: VmSpec,
    pub status: VmStatus,
}

/// `spec`: the only thing the API writes (D3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VmSpec {
    pub config: VmConfig,
    /// A fork's lineage (spec/33-agent-sandboxes.md D23): set when it is
    /// made, never changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_of: Option<ForkOf>,
    #[serde(default)]
    pub power: PowerState,
    #[serde(default)]
    pub restart_policy: RestartPolicy,
    #[serde(default)]
    pub on_host_boot: HostBootPolicy,
    /// Power-button wait when glidex stops the VM; 0 = stop hard.
    #[serde(default)]
    pub stop_grace_secs: u32,
    /// Pin the VM to this node (id), spec/14-clustering.md §9.1. Immutable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The nodes where the project may use every one of its VFIO devices,
    /// worked out when they were last set (spec/22-host-topology.md §8.5);
    /// the scheduler places it on one of them. `None`: no constraint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_nodes: Option<Vec<String>>,
    /// The VM's folder, made with it on the datastore that was then the
    /// home of VM folders (spec/39-vm-folders.md §3). `None`: it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<VmFolder>,
}

/// A VM's folder: where it is, and which of the VM's files are in it. The
/// config's paths of those are the creating server's; each node finds them
/// by its own path to the datastore ([`crate::vm_folder`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmFolder {
    /// The datastore's id.
    pub datastore: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kernel: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub initrd: bool,
    /// The firmware's file name, kept as it was given: QEMU's driver knows
    /// by it a secure boot build, and the variables shipped beside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
}

/// Where a VM runs (spec/14-clustering.md §9.1): set once, by the scheduler,
/// and kept for the VM's life (D6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub node: String,
    pub at: u64,
    /// The page size in KiB the scheduler counted guest RAM in: 4 for
    /// ordinary memory, else a hugepage size (spec/22-host-topology.md §8a.3).
    /// Absent: placed before it was counted; the node decides at start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_kib: Option<u64>,
    /// The host NUMA node guest RAM is bound to (spec/22-host-topology.md
    /// §6), under a NUMA policy that fitted one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numa_node: Option<u32>,
    /// `aligned` over several NUMA nodes: each node's share, in guest NUMA
    /// node order (spec/27-gpu-vms.md §4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub numa: Vec<NumaShare>,
    /// Dedicated: the host CPUs the VM holds, vCPU `i` on `cpus[i]`; with
    /// whole cores, the idle siblings follow.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpus: Vec<u32>,
    /// The devices picked for the VM's pool requests (§9).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pool_devices: Vec<PoolDevice>,
    /// The NICs (by index) placed on the node's DPU (spec/31-dpu.md §8.4);
    /// the others are on the host's own chassis.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dpu_nics: Vec<u8>,
}

impl Placement {
    /// The backend placement chose for NIC `nic`.
    pub fn backend_of(&self, nic: u8) -> glidex_dpu::Backend {
        if self.dpu_nics.contains(&nic) {
            glidex_dpu::Backend::Dpu
        } else {
            glidex_dpu::Backend::Host
        }
    }
}

/// KiB of ordinary memory pages.
pub const SMALL_PAGE_KIB: u64 = 4;

/// KiB of a 1 GiB hugepage.
pub const GIB_PAGE_KIB: u64 = 1_048_576;

/// `count` devices of pool `pool` (spec/22-host-topology.md §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRequest {
    pub pool: String,
    #[serde(default = "one")]
    pub count: u32,
    /// All of them under one PCIe switch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub same_switch: bool,
    /// The tenant pool asked for, `pool` being its cluster pool
    /// (spec/22-host-topology.md §9.1a).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_pool: Option<String>,
}

fn one() -> u32 {
    1
}

/// A device the scheduler picked for a pool request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolDevice {
    pub pool: String,
    pub address: String,
}

/// N GPUs from a pool (spec/27-gpu-vms.md §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuRequest {
    pub count: u32,
    /// The pool it resolved to.
    pub pool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nvlink: Option<bool>,
}

/// One host NUMA node's share of an `aligned` VM: guest NUMA node `i` of
/// the VM is `numa[i]` (spec/27-gpu-vms.md §4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NumaShare {
    /// The host NUMA node.
    pub node: u32,
    pub vcpus: u32,
    pub memory_mib: u64,
    /// PCI addresses of the VM's devices on that node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
}

/// spec/22-host-topology.md H5: `preferred` keeps memory (and CPUs and
/// devices) on one host NUMA node when one fits, `strict` refuses a node
/// where they can't be.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NumaPolicy {
    #[default]
    None,
    Preferred,
    Strict,
    /// Exactly the NUMA nodes of the VM's devices, with its vCPUs and
    /// memory split between them by their device counts, and the same
    /// layout in the guest (spec/27-gpu-vms.md §4–§5).
    Aligned,
}

impl NumaPolicy {
    pub fn is_none(&self) -> bool {
        *self == NumaPolicy::None
    }
}

/// spec/22-host-topology.md H6.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CpuPolicy {
    #[default]
    Shared,
    Dedicated,
}

impl CpuPolicy {
    pub fn is_shared(&self) -> bool {
        *self == CpuPolicy::Shared
    }
}

/// A hugepage size (`64K`, `2M`, `32M`, `512M`, `1G`, `16G`) → KiB: a power
/// of two of 64 KiB or more. `None` for anything else. Which sizes a host
/// has depends on its architecture and base page: 2M and 1G on x86_64,
/// also 64K and 32M on 4K-page aarch64 kernels, 2M, 512M and 16G on
/// 64K-page ones (spec/22-host-topology.md H39).
pub fn hugepage_size_kib(size: &str) -> Option<u64> {
    let (n, unit) = size.split_at(size.len().checked_sub(1)?);
    let kib = n.parse::<u64>().ok()?.checked_mul(match unit {
        "K" => 1,
        "M" => 1024,
        "G" => 1_048_576,
        _ => return None,
    })?;
    (kib >= 64 && kib.is_power_of_two()).then_some(kib)
}

/// KiB → `2M`, `512M`, `1G`: the largest unit the size is whole in.
pub fn hugepage_size_name(kib: u64) -> String {
    match kib {
        k if k > 0 && k % 1_048_576 == 0 => format!("{}G", k / 1_048_576),
        k if k > 0 && k % 1024 == 0 => format!("{}M", k / 1024),
        k => format!("{k}K"),
    }
}

/// Where a fork comes from (spec/33-agent-sandboxes.md D23).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkOf {
    /// The checkpoint it was restored from.
    pub checkpoint: String,
    /// The VM that checkpoint is of.
    pub vm: String,
    /// The first VM of its lineage: its parent, or its parent's root.
    pub root: String,
    /// The longest its tokens from `glidex-metad` live, in seconds: its
    /// checkpoint's `token_ttl` or its parent's, the shorter
    /// (spec/33-agent-sandboxes.md D30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_ttl: Option<u64>,
}

/// Where a fork's post-fork hook is (spec/33-agent-sandboxes.md D27,
/// D28).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostFork {
    /// Its checkpoint's VM had no guest agent: its NICs stay held until
    /// `nic-up` (D28).
    #[serde(rename = "none")]
    NoAgent,
    /// Its guest runs, and its agent hasn't reported yet.
    Pending,
    /// Its agent reported the hook done, and its NICs were brought up.
    Done,
    /// No report within 60 s: its NICs stay held.
    TimedOut,
}

impl PostFork {
    pub fn as_str(self) -> &'static str {
        match self {
            PostFork::NoAgent => "none",
            PostFork::Pending => "pending",
            PostFork::Done => "done",
            PostFork::TimedOut => "timed_out",
        }
    }
}

/// `status`: written only by the VM controller.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VmStatus {
    /// The node this VM is placed on. A standalone host is one implicit
    /// node (`local`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<Placement>,
    /// Re-placed from a node forgotten as fenced: its next start takes its
    /// hyperstor disks' leases even from a holder that still renews
    /// (spec/24-storage.md S23); cleared once it has started.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takeover_disks: bool,
    /// A fork not yet restored: its next launch restores it from its
    /// checkpoint (spec/33-agent-sandboxes.md §5.4); cleared once its guest
    /// runs, after which it boots from its disks like any VM (D12).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restore_pending: bool,
    /// A fork's post-fork hook (spec/33-agent-sandboxes.md D27, D28): set
    /// once its guest runs, from whether its checkpoint's VM had the guest
    /// agent. Absent for a VM that isn't a fork, or a fork restored before
    /// SB2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_fork: Option<PostFork>,
    /// When `post_fork` became `pending` (unix s): it times out 60 s on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_fork_since: Option<u64>,
    /// Its hyperstor disks, attached on its node for it: detached once it
    /// has stopped (spec/24-storage.md §11.2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staged_disks: Vec<String>,
    #[serde(default)]
    pub observed_generation: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
    #[serde(default)]
    pub last_reconciled_at: u64,
    #[serde(default)]
    pub phase: VmPhase,
    /// When `phase` last changed (unix s), for metering transitions
    /// exactly (spec/13-metering.md §5.6). Absent in records from before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<InstanceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<ExitRecord>,
    #[serde(default)]
    pub restart_count: u32,
    /// Consecutive failed launches (provisioning errors, `LaunchFailed`):
    /// backs off like a crash loop but is not one (§7.5).
    #[serde(default)]
    pub launch_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_restart_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_deadline: Option<u64>,
    /// The ports this VM owns in netd: written before `attach_vm_port`,
    /// removed after `detach_vm_port` (§9.1, D16).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nics: Vec<NicStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_growpart_seq: Option<u64>,
    #[serde(default)]
    pub never_started: bool,
    /// The kernel extracted from the root disk that the VM boots, with
    /// `kernel_from_disk` (spec/23-kernel-boot.md §10.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_kernel: Option<DiskKernel>,
    /// The CPUID registers its node's KVM offered when it last booted
    /// (spec/32-live-migration.md §9): what the guest may use, so a
    /// migration target must offer them. A migration keeps it; a launch
    /// replaces it. `None` when the node had no record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_cpuid: Option<Vec<glidex_hv_client::cpuid::CpuidValue>>,
    /// On aarch64, in place of `boot_cpuid`: the ID registers its node's
    /// KVM gave its vCPU when it last booted (decisions 24, 25). Kept and
    /// replaced as `boot_cpuid` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_arm: Option<glidex_hv_client::arm_id::ArmCpu>,
    /// A Pylon VM's facts from its last boot (decision 30). Kept and
    /// replaced as `boot_cpuid` is; `None` for other hypervisors, and for
    /// a fork's restore, whose VMM keeps its parent's options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_pylon: Option<crate::hypervisor::pylon::BootPylon>,
    /// A live migration under way (spec/32-live-migration.md §4): until
    /// its commit the VM is the source's, and this says how far it got.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration: Option<Migration>,
    /// The long operation running on this VM, if any (spec/34-operations.md
    /// D7): a migration's, set with its record and cleared when the
    /// migration ends. Absent in records from before operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
}

/// `status.migration` (spec/32-live-migration.md §4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Migration {
    /// The node it moves to.
    pub target: String,
    pub phase: MigrationPhase,
    pub started_at: u64,
    pub updated_at: u64,
    /// Memory sent so far: what the source's relay has carried to the
    /// target (the guest's memory, with its configuration and device
    /// state), written by the source at most every 2 s
    /// (spec/32-live-migration.md §14). Never goes back.
    #[serde(default)]
    pub bytes: u64,
    /// The pass over the guest's memory being sent, from 1, from Cloud
    /// Hypervisor's events; 0 when it has none (a guest launched before
    /// glidex asked for them).
    #[serde(default)]
    pub iteration: u64,
    /// Pages dirtied per second. Cloud Hypervisor v55 doesn't report it
    /// (only in its debug log), so it stays 0.
    #[serde(default)]
    pub dirty_rate: u64,
    /// Why it failed or is being cancelled.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// The longest the guest may be paused at the switch.
    #[serde(default)]
    pub downtime_ms: u32,
    /// The target's placement, reserved by the leader at the start and
    /// the VM's at the commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<Placement>,
    /// Each hyperstor disk's delegate, by disk id, made by the source.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub delegates: BTreeMap<String, String>,
    /// The source's Cloud Hypervisor exited after the send: the guest has
    /// left it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sent: bool,
    /// When the source saw its hypervisor exit (unix ms): where metering
    /// divides the source's part from the target's (decision 19).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub sent_at: u64,
    /// The target's instance, running the guest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received: Option<InstanceRef>,
    /// The source has let go of the VM's disks, taps and instance.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_released: bool,
    /// The target has let go of what it prepared, after a cancel.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub target_released: bool,
    /// Someone asked for the cancel (`migrate/cancel`), rather than a
    /// failure or a time limit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancel_asked: bool,
    /// The `migrate` operation that follows it (spec/34-operations.md D19),
    /// written with the record by the leader's start; `None` for one
    /// started below the operations' feature level (D23). No node changes
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

impl Migration {
    /// Preparing, copying, switching or cancelling: the VM can't be
    /// stopped or moved otherwise, and the target's resources are held.
    pub fn in_progress(&self) -> bool {
        matches!(
            self.phase,
            MigrationPhase::Preparing
                | MigrationPhase::Copying
                | MigrationPhase::Switching
                | MigrationPhase::Cancelling
        )
    }

    /// The guest has left the source: the migration finishes forwards
    /// (decision 14).
    pub fn moved(&self) -> bool {
        self.sent || self.received.is_some()
    }
}

impl VmStatus {
    /// The migration in progress, if any.
    pub fn migrating(&self) -> Option<&Migration> {
        self.migration.as_ref().filter(|m| m.in_progress())
    }
}

/// `Checking` → `Preparing` → `Copying` → `Switching` → `Committed`, or
/// `Cancelling` → `Failed` (spec/32-live-migration.md §4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MigrationPhase {
    #[default]
    Checking,
    Preparing,
    Copying,
    Switching,
    Committed,
    Cancelling,
    Failed,
}

/// The kernel a `kernel_from_disk` VM boots, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskKernel {
    /// The kernel image (id) it boots.
    pub image: String,
    /// The one it booted before, kept for going back (K12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    /// The root disk file's `(size, mtime)` when it was extracted: an
    /// unchanged disk is not extracted again.
    pub disk_stamp: (u64, u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tristate {
    True,
    False,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    pub kind: String,
    pub status: Tristate,
    pub reason: String,
    #[serde(default)]
    pub message: String,
    pub last_transition_at: u64,
}

/// Where the instance runs (§8.8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Runner {
    Systemd { unit: String },
    Detached,
}

/// Everything needed to find and verify a running instance (D7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceRef {
    pub instance_id: String,
    pub runner: Runner,
    pub boot_id: String,
    pub launched_generation: u64,
    /// Disk ids the instance has open: they stay claimed until it is gone.
    #[serde(default)]
    pub disks: Vec<String>,
    /// Host PCI devices it holds.
    #[serde(default)]
    pub vfio_devices: Vec<String>,
    /// The vsock CID it holds on its host (QEMU's `vhost-vsock`;
    /// `crate::vsock`). `None` under Cloud Hypervisor, whose CID the host
    /// never sees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsock_cid: Option<u32>,
    /// The guest has a vsock device (spec/29-workload-identity.md §7.2),
    /// whose metadata a migration's target must relay (#928). False from a
    /// release before vsock, whose instances have none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vsock: bool,
    #[serde(default)]
    pub shim_pid: Option<u32>,
    #[serde(default)]
    pub shim_starttime: Option<u64>,
    #[serde(default)]
    pub hypervisor_pid: Option<u32>,
    #[serde(default)]
    pub hypervisor_starttime: Option<u64>,
    pub launched_at: u64,
    /// The root disk whose `pending_growpart` this launch's seed carries;
    /// cleared once the guest is seen running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub growpart_disk: Option<String>,
    /// That disk's `applied_extend_root_seq` when the seed was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub growpart_seq: Option<u64>,
    /// The host CPUs its threads are bound to; empty: unbound
    /// (spec/22-host-topology.md §7.1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu_affinity: Vec<u32>,
    /// Maximum active vCPUs configured at launch (ACPI slots or Pylon max cores).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_max_vcpus: Option<u8>,
    /// Currently applied elastic CPU policy (min/max vCPUs, weight) in pylond / hypervisor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_cpu_policy: Option<AppliedCpuPolicy>,
    /// Uncorrectable AER errors each of its VFIO devices had at launch
    /// (address → count, spec/22-host-topology.md §5.4).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub device_errors: std::collections::BTreeMap<String, u64>,
    /// A migration's target: what the receive used before the guest ran
    /// here (spec/32-live-migration.md decision 19), metered as
    /// `migration.*` and not as the guest's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_usage: Option<ReceivedUsage>,
}

/// The receiving instance's counters when the guest began running on a
/// migration's target, and when its receive began (unix ms).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceivedUsage {
    pub since: u64,
    pub at: u64,
    pub cpu_usec: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io: Option<ReceivedIo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceivedIo {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub read_ops: u64,
    pub write_ops: u64,
}

/// The running guest's applied CPU policy parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedCpuPolicy {
    pub min_vcpus: u8,
    pub max_vcpus: u8,
    pub weight: u32,
}

pub use glidex_vm_shim::state::ExitCause;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitRecord {
    pub at: u64,
    pub instance_id: String,
    pub cause: ExitCause,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The shim's final counters (spec/13-metering.md D12), consumed once by
    /// the meter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<glidex_vm_shim::state::ExitUsage>,
    /// The managed disk at each launched disk index, for `usage.disks`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disk_ids: Vec<Option<String>>,
    /// When the instance was launched (unix s); 0 in older records.
    #[serde(default)]
    pub launched_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NicStatus {
    pub network: String,
    pub nic_index: u8,
    pub mac: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv4: Option<Ipv4Addr>,
    #[serde(default)]
    pub port_ok: bool,
    /// The port's metadata index on a NAT network (spec/29-workload-identity.md
    /// §7.1): how glidex-metad knows this NIC's requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_index: Option<u16>,
    /// Where the node attached it (spec/31-dpu.md §8.4): a NIC placed on
    /// the DPU that fell back reports `host`, and its logical port follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<glidex_dpu::Backend>,
    /// The DPU VF the NIC is passed through as (`0000:61:02.3`), held by
    /// the VM like a VFIO device (spec/31-dpu.md §12.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vfio: Option<String>,
    /// Its port is held down as `NetworkAttachment::down` last asked
    /// (spec/33-agent-sandboxes.md D14): a change re-attaches it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub down: bool,
}

impl Vm {
    pub fn new(name: String, config: VmConfig) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name,
            project: String::new(),
            created_at: crate::tenancy::now(),
            generation: 1,
            resource_version: 1,
            deletion_requested_at: None,
            finalizers: Vec::new(),
            spec: VmSpec {
                config,
                fork_of: None,
                power: PowerState::Stopped,
                restart_policy: RestartPolicy::OnFailure,
                on_host_boot: HostBootPolicy::Resume,
                stop_grace_secs: 0,
                node: None,
                device_nodes: None,
                folder: None,
            },
            status: VmStatus {
                never_started: true,
                ..Default::default()
            },
        }
    }

    /// The kernel image the VM boots: the one extracted from its disk
    /// with `kernel_from_disk` (spec/23-kernel-boot.md §10.5), else `kernel`.
    pub fn boot_kernel(&self) -> Option<&str> {
        match &self.status.disk_kernel {
            Some(k) if self.spec.config.kernel_from_disk => Some(k.image.as_str()),
            _ => self.spec.config.kernel_image.as_deref(),
        }
    }

    /// Whether the VM boots, or keeps to go back to, image `id`
    /// (firmware or kernel): such an image is in use (K12).
    pub fn uses_boot_image(&self, id: &str) -> bool {
        let c = &self.spec.config;
        c.firmware_image.as_deref() == Some(id)
            || c.kernel_image.as_deref() == Some(id)
            || self
                .status
                .disk_kernel
                .as_ref()
                .is_some_and(|k| k.image == id || k.previous.as_deref() == Some(id))
    }

    pub fn config(&self) -> &VmConfig {
        &self.spec.config
    }

    /// The spec's NICs as `(index, network, MAC)`.
    pub fn spec_nics(&self) -> Vec<(u8, String, String)> {
        self.config()
            .networks
            .iter()
            .enumerate()
            .filter_map(|(i, a)| {
                let mac = a
                    .mac
                    .clone()
                    .or_else(|| glidex_ovs::names::mac_address(&self.id, i as u8).ok())?;
                Some((i as u8, a.network.clone(), mac))
            })
            .collect()
    }

    /// The NICs its ports carry now, as `(index, network, MAC)`: where the
    /// node has a port attached (`status.nics`), that port's; else the
    /// spec's. A NIC edited or removed on a running VM changes at its next
    /// start, and until then its port keeps what the guest runs with.
    pub fn port_nics(&self) -> Vec<(u8, String, String)> {
        let mut out: Vec<_> = self
            .status
            .nics
            .iter()
            .map(|n| (n.nic_index, n.network.clone(), n.mac.clone()))
            .collect();
        for s in self.spec_nics() {
            if !out.iter().any(|(i, _, _)| *i == s.0) {
                out.push(s);
            }
        }
        out.sort_by_key(|(i, _, _)| *i);
        out
    }

    pub fn hypervisor(&self) -> HypervisorType {
        self.spec.config.hypervisor
    }

    pub fn paths(&self) -> crate::paths::VmPaths {
        crate::paths::vm_paths(&self.id)
    }

    /// Where the auto-generated cloud-init seed for this VM lives.
    pub fn default_cloud_init_path(&self) -> String {
        self.paths().cloud_init
    }

    /// The state the API shows (§7.4).
    pub fn state(&self) -> VmState {
        match self.status.phase {
            VmPhase::Stopped if self.status.never_started => VmState::Created,
            VmPhase::Stopped => VmState::Stopped,
            VmPhase::Provisioning | VmPhase::Starting => VmState::Starting,
            VmPhase::Running => VmState::Running,
            VmPhase::Paused => VmState::Paused,
            VmPhase::Stopping => VmState::Stopping,
            VmPhase::Failed => VmState::Failed,
            VmPhase::Unknown => VmState::Unknown,
        }
    }

    pub fn condition(&self, kind: &str) -> Option<&Condition> {
        self.status.conditions.iter().find(|c| c.kind == kind)
    }

    /// Converged (D13): the reconcile of the current generation is done
    /// and nothing blocks the spec.
    pub fn is_converged(&self) -> bool {
        self.status.observed_generation >= self.generation
            && self
                .condition("Ready")
                .is_some_and(|c| c.status == Tristate::True)
    }
}

/// The managed disks a new VM asks for, resolved by `create_vm`.
#[derive(Debug, Clone, Default)]
pub struct DiskSelection {
    /// Firmware image id/name.
    pub firmware: Option<String>,
    /// Kernel image id/name (spec/23-kernel-boot.md §6).
    pub kernel: Option<String>,
    pub image: Option<String>,
    pub root_disk_size_gib: Option<u64>,
    pub root_disk: Option<String>,
    pub data_disks: Vec<String>,
}

#[cfg(test)]
mod hugepage_size_tests {
    use super::{hugepage_size_kib, hugepage_size_name};

    #[test]
    fn sizes_of_every_architecture() {
        for (name, kib) in [
            ("64K", 64),
            ("2M", 2048),
            ("32M", 32_768),
            ("512M", 524_288),
            ("1G", 1_048_576),
            ("16G", 16_777_216),
        ] {
            assert_eq!(hugepage_size_kib(name), Some(kib), "{name}");
            assert_eq!(hugepage_size_name(kib), name);
        }
        for bad in ["", "2", "4K", "3M", "2m", "M", "-2M", "2MB", "1T"] {
            assert_eq!(hugepage_size_kib(bad), None, "{bad}");
        }
        assert_eq!(hugepage_size_name(4), "4K");
    }
}
