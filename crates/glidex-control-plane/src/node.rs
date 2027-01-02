//! Nodes (spec/14-clustering.md §7.1): the hosts a cluster schedules onto. A
//! standalone host is a cluster of one, with one implicit node `local`.

use crate::store::{Db, Meta, Origin, StoreError, TableId};
use redb::ReadableTable;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

/// The id of the implicit node of a standalone host.
pub const LOCAL_NODE: &str = "local";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NodeRole {
    /// Raft voter or learner, API, scheduler and cluster controllers, plus
    /// the node role.
    #[default]
    Server,
    /// The node role only.
    Agent,
}

/// Which halves of the control plane this process runs (D4). A standalone
/// host is both, with a local store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Roles {
    /// VM, disk and image-cache controllers, metering sampler, netd sync.
    pub node: bool,
    /// API, scheduler, cluster controllers, ledger.
    pub server: bool,
}

impl Roles {
    pub const STANDALONE: Roles = Roles {
        node: true,
        server: true,
    };

    pub fn of(role: NodeRole) -> Roles {
        match role {
            NodeRole::Server => Roles::STANDALONE,
            NodeRole::Agent => Roles {
                node: true,
                server: false,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSpec {
    /// Hostname by default; unique.
    pub name: String,
    pub role: NodeRole,
    /// Drain: no new placements.
    #[serde(default)]
    pub unschedulable: bool,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// The datapath of this node's `br-int` (spec/14-clustering.md §11.6):
    /// `auto` (the default) is `netdev` where DPDK runs, else `system`.
    #[serde(default, skip_serializing_if = "BrIntDatapath::is_auto")]
    pub br_int_datapath: BrIntDatapath,
    /// Physical networks this node reaches: physnet → glidex bridge with the
    /// uplink (§11.3). Set through the API; the host's file
    /// (`cluster.ovn.bridge_mappings`) still counts, and this wins per physnet.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bridge_mappings: BTreeMap<String, String>,
    /// Delete the unrecorded image files the node reported that are older
    /// than this (seconds; spec/14-clustering.md §9.2.3). The node applies
    /// each value once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_spare_files_before: Option<u64>,
    /// PCI devices (addresses) no new VM gets (spec/22-host-topology.md
    /// §5.4); the VM holding one keeps it.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub cordoned_devices: std::collections::BTreeSet<String>,
}

/// What an administrator chose for a node's `br-int` datapath.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrIntDatapath {
    #[default]
    Auto,
    /// The kernel datapath: what a gateway node needs (its SNAT is metered
    /// from kernel conntrack, §13.2). Tap VM ports only.
    System,
    /// The userspace (DPDK) datapath: vhost-user VM ports on cluster networks.
    Netdev,
}

impl BrIntDatapath {
    pub fn is_auto(&self) -> bool {
        *self == BrIntDatapath::Auto
    }
}

impl Node {
    /// The datapath this node's `br-int` should have: its setting, or for
    /// `auto`, `netdev` where DPDK runs.
    pub fn wanted_br_int(&self) -> &'static str {
        match self.spec.br_int_datapath {
            BrIntDatapath::System => "system",
            BrIntDatapath::Netdev => "netdev",
            BrIntDatapath::Auto if self.status.features.dpdk => "netdev",
            BrIntDatapath::Auto => "system",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum NodePhase {
    #[default]
    Active,
    Draining,
    Departing,
    Departed,
    Removed,
    Forgotten,
}

impl NodePhase {
    /// A tombstone: the node is gone and its id retired (§5.3).
    pub fn is_tombstone(self) -> bool {
        matches!(
            self,
            NodePhase::Departed | NodePhase::Removed | NodePhase::Forgotten
        )
    }

    pub fn schedulable(self) -> bool {
        self == NodePhase::Active
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resources {
    pub cpus: u32,
    /// In `allocatable`, without the hugepage pool: a hugepage is counted
    /// once, as a hugepage (spec/22-host-topology.md §8a.2).
    pub memory_mib: u64,
    /// Hugepages by page size in KiB: the pool in `capacity`; in
    /// `allocatable`, less what OVS-DPDK takes.
    #[serde(default)]
    pub hugepages: BTreeMap<String, u64>,
}

impl Resources {
    /// Pages of `page_kib` hugepages.
    pub fn pages(&self, page_kib: u64) -> u64 {
        self.hugepages
            .get(&page_kib.to_string())
            .copied()
            .unwrap_or(0)
    }
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// MiB held in hugepages of every size (`page KiB → pages`).
pub fn hugepage_pool_mib(hugepages: &BTreeMap<String, u64>) -> u64 {
    hugepages
        .iter()
        .filter_map(|(kib, n)| kib.parse::<u64>().ok().map(|k| k * n / 1024))
        .sum()
}

/// Pages of `page_kib` OVS-DPDK takes for `dpdk-socket-mem` (MiB per NUMA
/// node, `1024` or `1024,1024`), rounded up per node.
pub fn dpdk_pages(socket_mem: &str, page_kib: u64) -> u64 {
    let page_mib = (page_kib / 1024).max(1);
    socket_mem
        .split(',')
        .filter_map(|m| m.trim().parse::<u64>().ok())
        .map(|mib| mib.div_ceil(page_mib))
        .sum()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeFeatures {
    pub kvm: bool,
    pub hypervisors: Vec<String>,
    /// `system` or `netdev`: the datapath of `br-int` (§11.6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub br_int_datapath: Option<String>,
    #[serde(default)]
    pub dpdk: bool,
    #[serde(default)]
    pub iommu: bool,
    /// The host's default hugepage size in KiB (`Hugepagesize`), which
    /// OVS-DPDK and a VM asking for no size use; 0 from an older node.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub hugepage_kib: u64,
    /// Provider networks this node maps: physnet → bridge (§11.3).
    #[serde(default)]
    pub physnets: BTreeMap<String, String>,
    /// The highest write-set format and schema this build uses (§6.6).
    #[serde(default)]
    pub feature_level: u32,
    /// OVN's central part (`ovn-northd`) is installed: this server can hold
    /// OVN's databases (spec/16-clustering-ui.md §8a).
    #[serde(default)]
    pub ovn_central: bool,
    /// The host address an uplink moved onto each bridge, and the default
    /// gateway through it: what the shared edge's defaults are made from
    /// (spec/16-clustering-ui.md §8a).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bridge_addrs: BTreeMap<String, BridgeAddr>,
    /// `x86_64` or `aarch64` (spec/14-clustering.md §9.2.1); empty from a
    /// node of an older version, which counts as matching anything.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub arch: String,
    /// Files in the node's image directory that no image record names
    /// (spec/14-clustering.md §9.2.3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spare_image_files: Vec<crate::images::spare::SpareFile>,
    /// Whether glidex-pylond daemon is running on this node (spec/30-pylon.md §8.1).
    #[serde(default)]
    pub pylond: bool,
    /// Whether `scx_pylon` is attached, which a Pylon VM that parks in KVM
    /// needs (spec/32-live-migration.md decision 31). `None` from a node
    /// of an older version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scx_pylon: Option<bool>,
}

impl NodeFeatures {
    /// Whether a VM of `arch` may run here (an unknown arch matches).
    pub fn runs_arch(&self, arch: &str) -> bool {
        self.arch.is_empty() || arch.is_empty() || self.arch == arch
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeAddr {
    /// `addr/prefix` (IPv4).
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
}

/// What this build supports. A new write-set format, schema migration or
/// table raises it, and is used only once the cluster's level (the minimum
/// over its servers) has reached it. 2: datastores (spec/24-storage.md S2).
/// 3: long operations' table and write origin (spec/34-operations.md D15).
/// 4: a migration record's `operation`, and a VM's `status.operation`,
/// kept when a node writes them (D20; a node of level 3 drops them, and
/// the leader refuses its steps). 5: a disk move's `moving.operation` and a
/// disk's `operation`, kept when the mover writes the disk
/// (spec/34-operations.md D30). 6: OP4's operation kinds, `detach`,
/// `rotate-ca` and `evacuate`, whose rows a server of level 5 can't decode
/// (D32). 7: checkpoints (spec/33-agent-sandboxes.md SB1). 8: a disk's
/// `purge` (spec/24-storage.md S46), which a server of level 7 ignores.
/// 9: a disk's `left_behind` and a move's `records_source` (S54), which a
/// node of level 8 drops when it writes the disk. 10: a move onto hyperstor,
/// whose `volume_made` and `stopped` (and an old copy's `purge`) a node of
/// level 9 drops (§8.6). 11: a VM's folder (spec/39-vm-folders.md), which a
/// node of level 10 drops when it writes the VM, and doesn't look in when it
/// starts it.
pub const FEATURE_LEVEL: u32 = 11;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Versions {
    pub glidex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ovs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ovn: Option<String>,
    /// The VMM Cloud Hypervisor VMs run on, from the installer's record,
    /// while the binary still matches it (spec/32-live-migration.md
    /// decision 28).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vmm: Option<glidex_hv_client::vmm::Vmm>,
    /// Pylon's release, as `pylond --version` says it (`0.0.13`): the
    /// `pylon` binary names only Cloud Hypervisor's (decision 31).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pylon: Option<String>,
}

/// Where a node's DPU stands (spec/31-dpu.md §9, §12.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DpuState {
    /// Reachable, but `dpu_prepare` hasn't run (or the probe has gaps).
    Unprepared,
    /// Prepared: its chassis can be enrolled (§8.3).
    Prepared,
    /// A `dpu_reinit` job holds it (§9.4.3).
    Reinitializing,
    Unreachable,
}

/// One DPU of a node, as the node reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DpuStatus {
    /// Its id in the node's `dpu.json`.
    pub id: String,
    pub state: DpuState,
    #[serde(default)]
    pub vfs_total: u32,
    #[serde(default)]
    pub vfs_free: u32,
    /// The chassis it is (`node:<id>-dpu`), once enrolled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chassis: Option<String>,
    #[serde(default)]
    pub sb_connected: bool,
    /// Its `ovn-controller`'s version, for the version rule (§8.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ovn_version: Option<String>,
}

impl DpuStatus {
    /// §6's health, as the scheduler reads it: prepared, a chassis
    /// connected to the SB, and a free VF.
    pub fn healthy(&self) -> bool {
        self.state == DpuState::Prepared && self.sb_connected && self.vfs_free > 0
    }

    /// The node's view of a DPU from netd's `dpu_probe` answer. The chassis
    /// and its SB connection come from `dpu_ovn_status`, when known.
    pub fn from_probe(
        probe: &serde_json::Value,
        chassis: Option<String>,
        sb_connected: bool,
    ) -> Option<DpuStatus> {
        let id = probe.get("id")?.as_str()?.to_string();
        let reachable = probe["reachable"].as_bool().unwrap_or(false);
        let gaps = probe["missing"].as_array().map(|m| m.len()).unwrap_or(0);
        let state = if !reachable {
            DpuState::Unreachable
        } else if gaps > 0 {
            DpuState::Unprepared
        } else {
            DpuState::Prepared
        };
        let n = |k: &str| probe[k].as_u64().unwrap_or(0) as u32;
        Some(DpuStatus {
            id,
            state,
            vfs_total: n("vfs_total"),
            vfs_free: n("vfs_free"),
            chassis,
            sb_connected,
            ovn_version: probe
                .pointer("/capabilities/ovn_version")
                .and_then(|v| v.as_str())
                .map(String::from),
        })
    }
}

/// Why a DPU whose `ovn-controller` is `dpu_ovn` can't be a chassis of a
/// cluster whose ovn-northd is `northd`: the rule [`ovn_outdated`] applies
/// to every chassis (an older controller lacks northd's pipeline). The
/// answer is the `missing` item of `unsupported` (spec/31-dpu.md §8.3);
/// `None` when it can, or when either version is unknown.
pub fn dpu_ovn_outdated(dpu_ovn: Option<&str>, northd: Option<&str>) -> Option<String> {
    let (want, have) = (northd.and_then(ovn_series)?, dpu_ovn.and_then(ovn_series)?);
    (have < want).then(|| format!("ovn>={}.{}", want.0, want.1))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStatus {
    pub phase: NodePhase,
    /// `Departed` only: the VM, disk and image ids it took (§5.9 id check).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub departed_ids: Vec<String>,
    /// `Ready`, `Unknown` when the node stops heartbeating (§7.2).
    pub ready: crate::models::Tristate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_reason: Option<String>,
    #[serde(default)]
    pub observed_generation: u64,
    /// The member's Raft id (servers), see `cluster::raft::raft_id_of`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raft_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise: Option<SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_ip: Option<IpAddr>,
    /// The host's kernel host name, which a hyperstor `host` token must
    /// carry (spec/24-storage.md S37); the node's name may differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_name: Option<String>,
    /// A server's web UI address (spec/28-host-page.md W3); agents publish none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_url: Option<String>,
    /// The pin (SHA-256, 64 hex) of the API certificate it serves, and of a
    /// renewed one it holds until trusted directories know it
    /// (spec/19-tenancy.md D90).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_pin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_pin_pending: Option<String>,
    #[serde(default)]
    pub versions: Versions,
    #[serde(default)]
    pub capacity: Resources,
    #[serde(default)]
    pub allocatable: Resources,
    #[serde(default)]
    pub features: NodeFeatures,
    /// BDFs of the host's PCI devices (what `GET /pci-devices` reports): the
    /// scheduler places a VM with VFIO devices where they exist.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pci_devices: Vec<String>,
    /// The IOMMU group of each PCI function that is not a bridge: a VFIO
    /// device claims its group (spec/22-host-topology.md §8.4). Empty from a
    /// node of an older version, or a host without an IOMMU.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pci_groups: BTreeMap<String, String>,
    /// NUMA nodes, cores, memory and hugepages per node, reserved CPUs and
    /// devices' NUMA nodes (spec/22-host-topology.md §3.1); `None` from a node
    /// of an older version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<crate::topology::TopologySummary>,
    /// The node's DPUs (spec/31-dpu.md §12.3). Reported by the node from
    /// netd's DPU probe (D3); empty on a node without one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dpus: Vec<DpuStatus>,
    /// The host's CPU, kernel, and what its KVM offers guests
    /// (spec/32-live-migration.md §9); `None` until the boot step has
    /// written it, or from a node of an older version. A VM can't migrate
    /// to a node without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<NodeCpu>,
    /// Its uplinks' RoCE addresses, which the other nodes make their peers
    /// (spec/09-networking.md §8.7.3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roce: Vec<NodeRoce>,
    /// Last `Ready` transition write only (D7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat: Option<u64>,
    /// `Draining` only until the node confirms its import (§5.9 step 6):
    /// the leader makes it `Active` when it takes the node's first report.
    /// Every other phase change (drain, undrain, evacuation, detach and
    /// its abort, forget, rejoin) clears it, so a person's drain stands.
    /// A server of an older version drops it when it rewrites the record,
    /// which leaves the node `Draining` until an undrain.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaiting_confirmation: bool,
}

/// A node's RoCE address on one uplink (spec/09-networking.md §8.7.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRoce {
    pub bridge: String,
    pub uplink: String,
    pub address: IpAddr,
    pub subnet: glidex_ovs::srcroute::IpNet,
    /// The uplink's interface's; peers can't have an entry without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    /// Whether the address has a RoCE v2 GID.
    #[serde(default)]
    pub gid_v2: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u32>,
}

impl NodeRoce {
    /// What netd's uplinks say, given what was published `before`: a MAC
    /// or MTU that couldn't be read now stands, so the peers keep their
    /// entries. An uplink held off its bridge has no RoCE.
    pub fn of(uplinks: &[glidex_netd::proto::UplinkResult], before: &[NodeRoce]) -> Vec<NodeRoce> {
        let mut out: Vec<NodeRoce> = uplinks
            .iter()
            .filter(|u| u.record.boot_rollback.is_none())
            .filter_map(|u| {
                let spec = &u.record.spec;
                let roce = spec.roce.as_ref()?;
                let old = before.iter().find(|b| {
                    (&b.bridge, &b.uplink, b.address, b.subnet)
                        == (&spec.bridge, &spec.name, roce.address, roce.subnet)
                });
                let now = u.roce.as_ref();
                Some(NodeRoce {
                    bridge: spec.bridge.clone(),
                    uplink: spec.name.clone(),
                    address: roce.address,
                    subnet: roce.subnet,
                    mac: now
                        .and_then(|r| r.mac.clone())
                        .or_else(|| old.and_then(|o| o.mac.clone())),
                    gid_v2: match now {
                        Some(r) => r.gid_v2.is_some(),
                        None => old.is_some_and(|o| o.gid_v2),
                    },
                    mtu: now.and_then(|r| r.mtu).or_else(|| old.and_then(|o| o.mtu)),
                })
            })
            .collect();
        out.sort_by(|a, b| (&a.bridge, &a.uplink).cmp(&(&b.bridge, &b.uplink)));
        out
    }
}

/// Where the boot step's file is: `GLIDEX_KVM_CPUID_FILE` in tests.
pub fn kvm_cpuid_path() -> std::path::PathBuf {
    std::env::var("GLIDEX_KVM_CPUID_FILE")
        .unwrap_or_else(|_| glidex_hv_client::cpuid::KVM_CPUID_FILE.into())
        .into()
}

/// A node's CPU (spec/32-live-migration.md §9): the host's, for people,
/// and the CPUID registers Cloud Hypervisor compares, from KVM; on
/// aarch64, the ID registers a VM's vCPU gets instead (decision 24).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeCpu {
    #[serde(flatten)]
    pub host: glidex_hv_client::cpuid::HostCpu,
    pub kvm_cpuid: Vec<glidex_hv_client::cpuid::CpuidValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arm: Option<glidex_hv_client::arm_id::ArmCpu>,
    /// The TSC rate KVM gives a new vCPU, in kHz (x86_64, decision 31).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tsc_khz: Option<u32>,
}

impl NodeCpu {
    /// What the boot step wrote (decision 11); `None` when it hasn't.
    pub fn read() -> Option<NodeCpu> {
        NodeCpu::read_from(&kvm_cpuid_path())
    }

    pub fn read_from(path: &std::path::Path) -> Option<NodeCpu> {
        match glidex_hv_client::cpuid::KvmCpuidFile::read(path) {
            Ok(f) => Some(NodeCpu {
                kvm_cpuid: glidex_hv_client::cpuid::checked_values(&f.entries),
                host: f.cpu,
                arm: f.arm,
                tsc_khz: f.tsc_khz,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                tracing::warn!("{}: {}", path.display(), e);
                None
            }
        }
    }
}

/// Whether a VM that booted with `boot_cpuid`, or on aarch64 `boot_arm`,
/// can run on `node` (spec/32-live-migration.md §9, decision 25): the
/// reason when it can't. Without a record on either side the answer is
/// no: a guest may use any feature its KVM offered, and nothing says what
/// that was.
pub fn cpu_fits(
    boot_cpuid: Option<&[glidex_hv_client::cpuid::CpuidValue]>,
    boot_arm: Option<&glidex_hv_client::arm_id::ArmCpu>,
    node: &Node,
) -> Result<(), String> {
    // The caller names the node before each reason.
    let unreported =
        || "it hasn't reported what its KVM offers (glidex-kvm-cpuid.service)".to_string();
    if let Some(vm) = boot_arm {
        let Some(arm) = node.status.cpu.as_ref().and_then(|c| c.arm.as_ref()) else {
            return Err(unreported());
        };
        // Decision 27: the target's VMM decides whether MIDR, REVIDR and
        // AIDR come with the VM or from the cores it runs on.
        let skips = node
            .status
            .versions
            .vmm
            .as_ref()
            .is_some_and(|v| v.skips_implementation_regs());
        return glidex_hv_client::arm_id::fits_with(vm, arm, skips).map_err(|m| m.to_string());
    }
    let Some(vm) = boot_cpuid else {
        return Err("the VM has no CPUID record from its boot; restart it once".into());
    };
    let Some(cpu) = &node.status.cpu else {
        return Err(unreported());
    };
    glidex_hv_client::cpuid::fits(vm, &cpu.kvm_cpuid).map_err(|m| m.to_string())
}

/// A node as stored: `{meta, spec, status}` like every resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub meta: Meta,
    pub spec: NodeSpec,
    pub status: NodeStatus,
}

impl Node {
    pub fn new(id: &str, spec: NodeSpec) -> Node {
        Node {
            meta: Meta {
                id: id.to_string(),
                name: spec.name.clone(),
                project: String::new(),
                created_at: crate::tenancy::now(),
                generation: 1,
                resource_version: 1,
                deletion_requested_at: None,
                finalizers: Vec::new(),
            },
            spec,
            status: NodeStatus {
                phase: NodePhase::Active,
                departed_ids: Vec::new(),
                ready: crate::models::Tristate::True,
                ready_reason: None,
                observed_generation: 1,
                raft_id: None,
                advertise: None,
                tunnel_ip: None,
                host_name: None,
                ui_url: None,
                api_pin: None,
                api_pin_pending: None,
                versions: Versions {
                    glidex: env!("CARGO_PKG_VERSION").into(),
                    ..Default::default()
                },
                capacity: Resources::default(),
                allocatable: Resources::default(),
                features: NodeFeatures::default(),
                pci_devices: Vec::new(),
                pci_groups: BTreeMap::new(),
                topology: None,
                dpus: Vec::new(),
                cpu: None,
                roce: Vec::new(),
                heartbeat: None,
                awaiting_confirmation: false,
            },
        }
    }

    pub fn id(&self) -> &str {
        &self.meta.id
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("node {0} not found")]
    NotFound(String),
    #[error("node name {0} is already taken")]
    NameTaken(String),
}

macro_rules! storage_from {
    ($($t:ty),*) => {$(
        impl From<$t> for NodeError {
            fn from(e: $t) -> Self { NodeError::Storage(e.to_string()) }
        }
    )*};
}
storage_from!(
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError,
    serde_json::Error
);

/// An OVN release series, `(major, minor)` of "26.03.0" or "24.03.8".
pub fn ovn_series(v: &str) -> Option<(u32, u32)> {
    let mut parts = v.trim().split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The OVN of the cluster's ovn-northd: the newest that the servers running
/// OVN's central part report (one of them runs northd; a newer one may take
/// over). `None` without such a server.
pub fn cluster_northd_ovn(nodes: &[Node]) -> Option<String> {
    nodes
        .iter()
        .filter(|n| {
            n.spec.role == NodeRole::Server
                && n.status.phase == NodePhase::Active
                && n.status.features.ovn_central
        })
        .filter_map(|n| n.status.versions.ovn.clone())
        .filter(|v| ovn_series(v).is_some())
        .max_by_key(|v| ovn_series(v))
}

/// Why `n` can't run the logical flows of an ovn-northd of version `northd`:
/// its ovn-controller is an older release, whose tables stop short of
/// northd's pipeline (spec/05-installer.md, OVN). `None` when it can.
pub fn ovn_outdated(n: &Node, northd: Option<&str>) -> Option<String> {
    let (want, have) = (
        northd.and_then(ovn_series)?,
        n.status.versions.ovn.as_deref()?,
    );
    (ovn_series(have)? < want).then(|| {
        format!("its ovn-controller {have} is older than the cluster's ovn-northd {}: re-run glidex-install on {} to upgrade OVN", northd.unwrap_or_default(), n.spec.name)
    })
}

/// The `nodes` table.
pub struct NodeStore {
    db: Arc<Db>,
}

impl NodeStore {
    pub fn new(db: Arc<Db>) -> Self {
        NodeStore { db }
    }

    pub fn get(&self, id: &str) -> Result<Option<Node>, NodeError> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(TableId::Nodes.definition())?;
        Ok(match t.get(id)? {
            Some(v) => Some(serde_json::from_slice(v.value())?),
            None => None,
        })
    }

    pub fn list(&self) -> Result<Vec<Node>, NodeError> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(TableId::Nodes.definition())?;
        let mut out = Vec::new();
        for r in t.iter()? {
            let (_, v) = r?;
            match serde_json::from_slice::<Node>(v.value()) {
                Ok(n) => out.push(n),
                Err(e) => tracing::warn!("skipping unreadable node record: {}", e),
            }
        }
        out.sort_by(|a, b| {
            a.spec
                .name
                .cmp(&b.spec.name)
                .then(a.meta.id.cmp(&b.meta.id))
        });
        Ok(out)
    }

    /// Insert or replace. Names are unique among live nodes.
    pub fn put(&self, n: &Node) -> Result<(), NodeError> {
        if !n.status.phase.is_tombstone()
            && self.list()?.iter().any(|o| {
                o.meta.id != n.meta.id
                    && !o.status.phase.is_tombstone()
                    && o.spec.name == n.spec.name
            })
        {
            return Err(NodeError::NameTaken(n.spec.name.clone()));
        }
        let bytes = serde_json::to_vec(n)?;
        // Not a node-status origin (`Origin::is_node_status`): on a follower
        // server this must fail with `NotLeader` and go the raw way below,
        // which lets a server write all of its own record.
        let r = self
            .db
            .write(Origin::System, |tx| -> Result<(), NodeError> {
                let mut t = tx.open_table(TableId::Nodes.definition())?;
                t.insert(n.meta.id.as_str(), bytes.as_slice())?;
                Ok(())
            });
        match r {
            // A follower server reporting on itself: the leader writes it.
            Err(NodeError::Store(StoreError::NotLeader { .. })) => {
                Ok(self.db.forward_raw(vec![crate::store::Op::Put {
                    table: TableId::Nodes,
                    key: n.meta.id.as_bytes().to_vec(),
                    value: bytes,
                }])?)
            }
            other => other,
        }
    }

    /// Make sure the implicit node of this host exists, and refresh what a
    /// node reports about itself (capacity, features, versions). Writes
    /// nothing when nothing changed (§4.1).
    pub fn ensure_self(&self, id: &str, probe: SelfProbe) -> Result<Node, NodeError> {
        self.report_self(id, probe, true)
            .map(|n| n.expect("created"))
    }

    /// Update this node's own record with what the host has now. `create`:
    /// make the record when there is none (a standalone host). A cluster
    /// member never does: its record is the cluster's (join wrote it), and a
    /// cache that hasn't received it yet must not replace it with a guess.
    pub fn report_self(
        &self,
        id: &str,
        probe: SelfProbe,
        create: bool,
    ) -> Result<Option<Node>, NodeError> {
        let mut node = match self.get(id)? {
            Some(n) => n,
            None if create => Node::new(
                id,
                NodeSpec {
                    name: probe.name.clone(),
                    role: NodeRole::Server,
                    unschedulable: false,
                    labels: BTreeMap::new(),
                    br_int_datapath: Default::default(),
                    bridge_mappings: Default::default(),
                    drop_spare_files_before: None,
                    cordoned_devices: Default::default(),
                },
            ),
            None => return Ok(None),
        };
        let before = node.clone();
        node.status.capacity = probe.capacity;
        node.status.allocatable = probe.allocatable;
        // The OVN loop records br-int's datapath; the probe can't see it.
        let br_int = node.status.features.br_int_datapath.take();
        node.status.features = probe.features;
        node.status.features.br_int_datapath = br_int;
        // The file's mappings, and the node's own setting over them.
        for (p, b) in &node.spec.bridge_mappings {
            node.status.features.physnets.insert(p.clone(), b.clone());
        }
        node.status.pci_devices = probe.pci_devices;
        node.status.pci_groups = probe.pci_groups;
        node.status.topology = probe.topology;
        node.status.cpu = probe.cpu;
        node.status.versions.glidex = env!("CARGO_PKG_VERSION").into();
        node.status.versions.ovn = probe.ovn_version;
        node.status.versions.vmm = probe.vmm;
        node.status.versions.pylon = probe.pylon;
        // "localhost" is the probe's stand-in when the name can't be read.
        node.status.host_name = (probe.name != "localhost").then(|| probe.name.clone());
        node.status.ui_url = probe.ui_url;
        node.status.api_pin = probe.api_pin;
        node.status.api_pin_pending = probe.api_pin_pending;
        if let Some(dpus) = probe.dpus {
            node.status.dpus = dpus;
        }
        if let Some(uplinks) = &probe.uplinks {
            node.status.roce = NodeRoce::of(uplinks, &before.status.roce);
        }
        if node != before || self.get(id)?.is_none() {
            node.meta.resource_version += 1;
            self.put(&node)?;
        }
        Ok(Some(node))
    }
}

/// What a host reports about itself.
#[derive(Debug, Clone, Default)]
pub struct SelfProbe {
    pub name: String,
    pub capacity: Resources,
    pub allocatable: Resources,
    pub features: NodeFeatures,
    pub pci_devices: Vec<String>,
    pub pci_groups: BTreeMap<String, String>,
    pub topology: Option<crate::topology::TopologySummary>,
    /// `ovn-controller`'s version, when OVN is installed.
    pub ovn_version: Option<String>,
    /// This server's web UI address (spec/28-host-page.md W3).
    pub ui_url: Option<String>,
    /// Its API certificate's pin, and a renewed one's it holds (D90).
    pub api_pin: Option<String>,
    pub api_pin_pending: Option<String>,
    /// The node's DPUs from netd's `dpu_probe` (spec/31-dpu.md §12.3);
    /// `None` when netd didn't say (unreachable, or older than DPUs), which
    /// keeps what was reported before.
    pub dpus: Option<Vec<DpuStatus>>,
    /// netd's uplinks, for `status.roce`; `None` when netd didn't say, which
    /// keeps what was reported before.
    pub uplinks: Option<Vec<glidex_netd::proto::UplinkResult>>,
    /// From the boot step's file (spec/32-live-migration.md decision 11).
    pub cpu: Option<NodeCpu>,
    /// From the installer's record (decision 28).
    pub vmm: Option<glidex_hv_client::vmm::Vmm>,
    /// `pylond`'s version, when it is installed (decision 31).
    pub pylon: Option<String>,
}

/// The VMM the record at `record` names, when the binary it names still
/// has the sha256 it gives; `None` otherwise (no record, or a binary
/// replaced since). The hash is taken again only when the binary's size
/// or time changes.
pub fn installed_vmm(record: &std::path::Path) -> Option<glidex_hv_client::vmm::Vmm> {
    use sha2::Digest;
    use std::sync::Mutex;
    type Seen = (std::path::PathBuf, u64, std::time::SystemTime, String);
    static HASHED: Mutex<Option<Seen>> = Mutex::new(None);

    let r = match glidex_hv_client::vmm::VmmRecord::read(record) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!("{}: {}", record.display(), e);
            return None;
        }
    };
    let bin = std::path::PathBuf::from(&r.path);
    let meta = std::fs::metadata(&bin).ok()?;
    let (len, mtime) = (meta.len(), meta.modified().ok()?);
    let mut seen = HASHED.lock().unwrap_or_else(|p| p.into_inner());
    let sha = match seen.as_ref() {
        Some((p, l, t, h)) if *p == bin && *l == len && *t == mtime => h.clone(),
        _ => {
            let h = crate::cluster::pki::hex(&sha2::Sha256::digest(std::fs::read(&bin).ok()?));
            *seen = Some((bin.clone(), len, mtime, h.clone()));
            h
        }
    };
    if sha != r.sha256 {
        tracing::warn!(
            "{} isn't the {} {} that {} names: treated as a VMM that restores MIDR",
            bin.display(),
            r.vmm.source,
            r.vmm.release,
            record.display()
        );
        return None;
    }
    Some(r.vmm)
}

/// The first line of `<program> --version` (`ovn-controller 24.03.2`), its
/// second word; `None` when the program isn't installed.
pub(crate) fn program_version(program: &str) -> Option<String> {
    let out = std::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)
        .map(String::from)
}

impl SelfProbe {
    /// Read the host: hostname, CPUs, memory, hugepages, KVM and the
    /// installed hypervisors. `reserved` is kept back for the host itself
    /// (`cluster.node_reserved`).
    pub fn detect(reserved: &Resources) -> SelfProbe {
        let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_string())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "localhost".into());
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1);
        let memory_mib = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|m| {
                m.lines()
                    .find_map(|l| l.strip_prefix("MemTotal:"))
                    .and_then(|r| {
                        r.split_whitespace()
                            .next()
                            .and_then(|n| n.parse::<u64>().ok())
                    })
            })
            .map(|kib| kib / 1024)
            .unwrap_or(0);
        let mut hugepages = BTreeMap::new();
        if let Ok(rd) = std::fs::read_dir("/sys/kernel/mm/hugepages") {
            for e in rd.flatten() {
                let dir = e.file_name().to_string_lossy().into_owned();
                if let Some(kb) = dir
                    .strip_prefix("hugepages-")
                    .and_then(|s| s.strip_suffix("kB"))
                {
                    let n = std::fs::read_to_string(e.path().join("nr_hugepages"))
                        .ok()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .unwrap_or(0);
                    if n > 0 {
                        hugepages.insert(kb.to_string(), n);
                    }
                }
            }
        }
        let pool_mib = hugepage_pool_mib(&hugepages);
        let capacity = Resources {
            cpus,
            memory_mib,
            hugepages: hugepages.clone(),
        };
        let allocatable = Resources {
            cpus: cpus.saturating_sub(reserved.cpus).max(1),
            memory_mib: memory_mib
                .saturating_sub(pool_mib)
                .saturating_sub(reserved.memory_mib),
            hugepages,
        };
        let hugepage_kib = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|m| {
                m.lines()
                    .find_map(|l| l.strip_prefix("Hugepagesize:"))
                    .and_then(|r| r.split_whitespace().next()?.parse::<u64>().ok())
            })
            .unwrap_or(0);
        let hypervisors = [
            crate::hypervisor::HypervisorType::CloudHypervisor,
            crate::hypervisor::HypervisorType::Qemu,
            crate::hypervisor::HypervisorType::Pylon,
        ]
        .into_iter()
        .filter(|t| crate::hypervisor::driver(*t).is_available())
        .map(|t| t.to_string())
        .collect();
        let pylond = std::path::Path::new(crate::hypervisor::pylon::DEFAULT_PYLOND_SOCKET).exists();
        let features = NodeFeatures {
            kvm: std::path::Path::new("/dev/kvm").exists(),
            hypervisors,
            pylond,
            scx_pylon: Some(
                crate::hypervisor::pylon::park_mode_here() == crate::hypervisor::pylon::Park::Kvm,
            ),
            iommu: std::fs::read_dir("/sys/kernel/iommu_groups")
                .map(|mut d| d.next().is_some())
                .unwrap_or(false),
            hugepage_kib,
            ovn_central: program_version("ovn-northd").is_some(),
            arch: crate::images::catalog::Arch::host()
                .map(|a| a.as_str().to_string())
                .unwrap_or_default(),
            ..Default::default()
        };
        let pci = crate::pci::scan_pci_devices();
        let pci_groups = crate::pci::iommu_groups(&pci);
        let pci_devices = pci.into_iter().map(|d| d.address).collect();
        SelfProbe {
            name,
            capacity,
            allocatable,
            features,
            pci_devices,
            pci_groups,
            topology: crate::topology::read(),
            ovn_version: program_version("ovn-controller"),
            ui_url: None,
            api_pin: None,
            api_pin_pending: None,
            dpus: None,
            uplinks: None,
            cpu: NodeCpu::read(),
            vmm: installed_vmm(std::path::Path::new(glidex_hv_client::vmm::VMM_RECORD_FILE)),
            pylon: program_version("pylond"),
        }
    }
}

#[cfg(test)]
mod dpu_tests {
    use super::*;

    #[test]
    fn a_dpu_older_than_northd_is_not_enrolled() {
        assert_eq!(dpu_ovn_outdated(Some("24.03.8"), Some("24.03.8")), None);
        assert_eq!(dpu_ovn_outdated(Some("24.09.1"), Some("24.03.8")), None);
        assert_eq!(
            dpu_ovn_outdated(Some("23.09.4"), Some("24.03.8")).as_deref(),
            Some("ovn>=24.3")
        );
        // Unknown on either side: nothing to refuse on.
        assert_eq!(dpu_ovn_outdated(None, Some("24.03.8")), None);
        assert_eq!(dpu_ovn_outdated(Some("23.09.4"), None), None);
    }

    #[test]
    fn node_status_without_dpus_is_unchanged() {
        let n = Node::new(
            "n1",
            NodeSpec {
                name: "node-a".into(),
                role: NodeRole::Agent,
                unschedulable: false,
                labels: Default::default(),
                br_int_datapath: Default::default(),
                bridge_mappings: Default::default(),
                drop_spare_files_before: None,
                cordoned_devices: Default::default(),
            },
        );
        let v = serde_json::to_value(&n.status).unwrap();
        assert!(v.get("dpus").is_none());
        let back: NodeStatus = serde_json::from_value(v).unwrap();
        assert!(back.dpus.is_empty());
    }

    #[test]
    fn a_dpu_is_reported_from_netds_probe() {
        // netd's `dpu_probe` answer (glidex-netd `DpuProbe`), trimmed.
        let probe = serde_json::json!({
            "id": "dpu0", "reachable": true, "vfs_total": 16, "vfs_free": 15,
            "missing": [], "capabilities": { "ovn_version": "24.03.8" },
        });
        let d = DpuStatus::from_probe(&probe, Some("node:n1-dpu".into()), true).unwrap();
        assert_eq!(d.state, DpuState::Prepared);
        assert_eq!((d.vfs_total, d.vfs_free), (16, 15));
        assert_eq!(d.ovn_version.as_deref(), Some("24.03.8"));
        assert!(d.healthy());

        let gaps =
            serde_json::json!({ "id": "dpu0", "reachable": true, "missing": ["link_address"] });
        let d = DpuStatus::from_probe(&gaps, None, false).unwrap();
        assert_eq!(d.state, DpuState::Unprepared);
        assert!(!d.healthy());
        let down = serde_json::json!({ "id": "dpu0", "reachable": false, "missing": [] });
        assert_eq!(
            DpuStatus::from_probe(&down, None, false).unwrap().state,
            DpuState::Unreachable
        );
        // Prepared, but its chassis isn't connected, or no VF is free.
        let d = DpuStatus::from_probe(&probe, Some("node:n1-dpu".into()), false).unwrap();
        assert!(!d.healthy());
        let full = serde_json::json!({ "id": "dpu0", "reachable": true, "vfs_total": 2, "vfs_free": 0, "missing": [] });
        assert!(!DpuStatus::from_probe(&full, None, true).unwrap().healthy());
        assert!(DpuStatus::from_probe(&serde_json::json!({}), None, false).is_none());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dpdk_takes_whole_pages_per_numa_node_and_the_pool_is_counted_once() {
        assert_eq!(super::dpdk_pages("1024", 2048), 512);
        assert_eq!(super::dpdk_pages("1024,1024", 2048), 1024);
        assert_eq!(super::dpdk_pages("1025", 2048), 513);
        assert_eq!(super::dpdk_pages("1024", 1_048_576), 1);
        assert_eq!(super::dpdk_pages("", 2048), 0);
        let pool: std::collections::BTreeMap<String, u64> =
            [("2048".to_string(), 1024), ("1048576".to_string(), 2)].into();
        assert_eq!(super::hugepage_pool_mib(&pool), 2048 + 2048);
    }
}

#[cfg(test)]
mod cpu_tests {
    use super::*;
    use glidex_hv_client::cpuid::{CpuidEntry, HostCpu, KvmCpuidFile};

    fn file(edx7: u32) -> KvmCpuidFile {
        KvmCpuidFile {
            cpu: HostCpu {
                vendor: "AuthenticAMD".into(),
                family: 0x17,
                model: 0x31,
                kernel: "6.17.0".into(),
                ..Default::default()
            },
            entries: vec![CpuidEntry {
                function: 7,
                index: 0,
                eax: 1,
                ebx: 0x219c07a9,
                ecx: 0x40069c,
                edx: edx7,
            }],
            arm_el2: None,
            arm: None,
            tsc_khz: None,
        }
    }

    fn node_with(cpu: Option<NodeCpu>) -> Node {
        let mut n = Node::new(
            "n1",
            NodeSpec {
                name: "node-b".into(),
                role: NodeRole::Agent,
                unschedulable: false,
                labels: BTreeMap::new(),
                br_int_datapath: Default::default(),
                bridge_mappings: Default::default(),
                drop_spare_files_before: None,
                cordoned_devices: Default::default(),
            },
        );
        n.status.cpu = cpu;
        n
    }

    #[test]
    fn the_boot_steps_file_becomes_the_nodes_cpu() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kvm-cpuid.json");
        assert_eq!(NodeCpu::read_from(&path), None);
        file(0xa800_0000).write(&path).unwrap();
        let cpu = NodeCpu::read_from(&path).unwrap();
        assert_eq!(cpu.host.vendor, "AuthenticAMD");
        assert!(
            cpu.kvm_cpuid
                .iter()
                .any(|v| v.leaf == 7 && v.value == 0xa800_0000)
        );
        // In the record, the host's fields sit beside the registers.
        let j = serde_json::to_value(&cpu).unwrap();
        assert_eq!(j["kernel"], "6.17.0");
        assert!(j["kvm_cpuid"].is_array());
        std::fs::write(&path, b"{").unwrap();
        assert_eq!(NodeCpu::read_from(&path), None);
    }

    #[test]
    fn an_aarch64_nodes_id_registers_reach_its_status_and_the_api() {
        use glidex_hv_client::arm_id::{ArmCpu, ArmIdReg};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kvm-cpuid.json");
        let regs: Vec<ArmIdReg> = serde_json::from_value(serde_json::json!([
            {"id": "S3_0_C0_C0_0", "name": "MIDR_EL1", "value": "0x00000000410fd871", "writable": "0x00000000ffffffff"},
            {"id": "S3_0_C0_C4_0", "name": "ID_AA64PFR0_EL1", "value": "0x1101001121111111", "writable": "0xffff00f0ff00ffff"},
        ]))
        .unwrap();
        KvmCpuidFile {
            arm_el2: Some(false),
            arm: Some(ArmCpu {
                pmu: true,
                sve: true,
                sve_vqs: vec![1],
                regs,
                cores: vec![glidex_hv_client::arm_id::ArmCore {
                    midr: 0x410f_d871,
                    revidr: 1,
                }],
                ..Default::default()
            }),
            ..file(0)
        }
        .write(&path)
        .unwrap();
        let cpu = NodeCpu::read_from(&path).unwrap();
        let arm = cpu.arm.clone().unwrap();
        assert_eq!(arm.midr(), Some(0x410f_d871));
        assert_eq!(arm.sve_vqs, [1]);
        // As the API answers it: values stay hex strings, whole.
        let mut node = node_with(Some(cpu));
        node.status.versions.vmm = Some(pylon("v0.0.13"));
        let n = crate::service::node::node_pb(&node).unwrap();
        let v = n.status.versions.vmm.as_option().unwrap();
        assert_eq!(
            (v.source.as_str(), v.release.as_str()),
            ("pylon", "v0.0.13")
        );
        let a = n.status.cpu.arm.as_option().unwrap();
        assert_eq!(a.cores[0].midr, "0x00000000410fd871");
        assert_eq!(a.cores[0].revidr, "0x0000000000000001");
        assert!(a.pmu && a.sve && !a.el2);
        assert_eq!(a.regs[1].name.as_deref(), Some("ID_AA64PFR0_EL1"));
        assert_eq!(a.regs[1].value, "0x1101001121111111");
        assert_eq!(a.regs[1].writable, "0xffff00f0ff00ffff");
    }

    #[test]
    fn a_vm_fits_a_node_that_offers_what_it_booted_with() {
        let dir = tempfile::tempdir().unwrap();
        let cpu = |edx7| {
            let p = dir.path().join(format!("{edx7:x}.json"));
            file(edx7).write(&p).unwrap();
            NodeCpu::read_from(&p).unwrap()
        };
        let (older, newer) = (cpu(0xac00_0000), cpu(0xa800_0000));
        let on_newer = node_with(Some(newer.clone()));
        let on_older = node_with(Some(older.clone()));
        // Booted where the older kernel's KVM offers bit 26: not here.
        let e = cpu_fits(Some(&older.kvm_cpuid), None, &on_newer).unwrap_err();
        assert!(e.starts_with("CPUID leaf 0x7 subleaf 0 edx"), "{e}");
        assert_eq!(cpu_fits(Some(&newer.kvm_cpuid), None, &on_older), Ok(()));
        assert!(
            cpu_fits(None, None, &on_older)
                .unwrap_err()
                .contains("no CPUID record")
        );
        assert!(
            cpu_fits(Some(&newer.kvm_cpuid), None, &node_with(None))
                .unwrap_err()
                .contains("glidex-kvm-cpuid.service")
        );
    }

    fn pylon(release: &str) -> glidex_hv_client::vmm::Vmm {
        glidex_hv_client::vmm::Vmm {
            source: "pylon".into(),
            release: release.into(),
        }
    }

    /// Decision 28: the record counts only while the binary is the one it
    /// names.
    #[test]
    fn the_installed_vmm_is_the_record_while_the_binary_matches() {
        use sha2::Digest;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("cloud-hypervisor");
        let record = dir.path().join("vmm.json");
        assert_eq!(installed_vmm(&record), None);
        std::fs::write(&bin, b"pylon's vmm").unwrap();
        let rec = glidex_hv_client::vmm::VmmRecord {
            path: bin.to_string_lossy().into(),
            vmm: pylon("v0.0.13"),
            sha256: crate::cluster::pki::hex(&sha2::Sha256::digest(b"pylon's vmm")),
        };
        rec.write(&record).unwrap();
        assert_eq!(installed_vmm(&record), Some(pylon("v0.0.13")));
        // Replaced by hand (another size, so the hash is taken again).
        std::fs::write(&bin, b"another build of it").unwrap();
        assert_eq!(installed_vmm(&record), None);
        std::fs::remove_file(&bin).unwrap();
        assert_eq!(installed_vmm(&record), None);
        std::fs::write(&record, b"{").unwrap();
        assert_eq!(installed_vmm(&record), None);
    }

    /// LM9 task 1 (decision 31): what a Pylon VM needs of a node, as the API
    /// answers it, and nothing from a node that doesn't say.
    #[test]
    fn a_node_reports_what_a_pylon_vm_needs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kvm-cpuid.json");
        KvmCpuidFile {
            tsc_khz: Some(2_245_781),
            ..file(0)
        }
        .write(&path)
        .unwrap();
        let mut node = node_with(NodeCpu::read_from(&path));
        node.status.versions.pylon = Some("0.0.13".into());
        node.status.features.scx_pylon = Some(false);
        let n = crate::service::node::node_pb(&node).unwrap();
        assert_eq!(n.status.cpu.tsc_khz, Some(2_245_781));
        assert_eq!(n.status.versions.pylon.as_deref(), Some("0.0.13"));
        assert_eq!(n.status.features.scx_pylon, Some(false));

        file(0).write(&path).unwrap();
        let n = crate::service::node::node_pb(&node_with(NodeCpu::read_from(&path))).unwrap();
        assert_eq!(n.status.cpu.tsc_khz, None);
        assert_eq!(n.status.versions.pylon, None);
        assert_eq!(n.status.features.scx_pylon, None);
    }

    /// Decision 27: on a node whose VMM leaves MIDR to the host, a VM
    /// booted where KVM took MIDR from another kind of core fits when the
    /// node has every kind it booted on.
    #[test]
    fn an_aarch64_vm_fits_by_kinds_of_core_where_the_vmm_skips_midr() {
        use glidex_hv_client::arm_id::{ArmCore, ArmCpu};
        let (x925, a725) = (
            ArmCore {
                midr: 0x410f_d851,
                revidr: 0,
            },
            ArmCore {
                midr: 0x410f_d871,
                revidr: 1,
            },
        );
        let arm = |midr: &str, cores: Vec<ArmCore>| -> ArmCpu {
            ArmCpu {
                regs: serde_json::from_value(serde_json::json!([
                    {"id": "S3_0_C0_C0_0", "value": midr, "writable": "0x0"},
                ]))
                .unwrap(),
                cores,
                ..Default::default()
            }
        };
        let vm = arm("0x00000000410fd871", vec![x925, a725]);
        let mut target = node_with(Some(NodeCpu {
            host: Default::default(),
            kvm_cpuid: Vec::new(),
            arm: Some(arm("0x00000000410fd851", vec![x925, a725])),
            tsc_khz: None,
        }));
        // Upstream Cloud Hypervisor, or no record: MIDR must be equal.
        let e = cpu_fits(None, Some(&vm), &target).unwrap_err();
        assert!(e.starts_with("MIDR_EL1:"), "{e}");
        target.status.versions.vmm = Some(pylon("v0.0.12"));
        assert!(cpu_fits(None, Some(&vm), &target).is_err());
        target.status.versions.vmm = Some(pylon("v0.0.13"));
        assert_eq!(cpu_fits(None, Some(&vm), &target), Ok(()));
        // A VM launched before kinds of core were recorded.
        let old = arm("0x00000000410fd871", Vec::new());
        let e = cpu_fits(None, Some(&old), &target).unwrap_err();
        assert!(e.contains("restart it once"), "{e}");
        // A node with only one of the kinds.
        target
            .status
            .cpu
            .as_mut()
            .unwrap()
            .arm
            .as_mut()
            .unwrap()
            .cores = vec![x925];
        let e = cpu_fits(None, Some(&vm), &target).unwrap_err();
        assert!(e.contains("MIDR 0x410fd871 and REVIDR 0x1"), "{e}");
    }

    #[test]
    fn an_aarch64_vm_fits_by_its_id_registers() {
        use glidex_hv_client::arm_id::ArmCpu;
        let arm = |midr: &str| -> ArmCpu {
            ArmCpu {
                pmu: true,
                regs: serde_json::from_value(serde_json::json!([
                    {"id": "S3_0_C0_C0_0", "value": midr, "writable": "0x00000000ffffffff"},
                ]))
                .unwrap(),
                ..Default::default()
            }
        };
        let on = |a: ArmCpu| {
            node_with(Some(NodeCpu {
                host: Default::default(),
                kvm_cpuid: Vec::new(),
                arm: Some(a),
                tsc_khz: None,
            }))
        };
        let vm = arm("0x00000000410fd871");
        assert_eq!(cpu_fits(None, Some(&vm), &on(vm.clone())), Ok(()));
        let e = cpu_fits(None, Some(&vm), &on(arm("0x00000000410fd850"))).unwrap_err();
        assert!(e.starts_with("MIDR_EL1: the VM has 0x410fd871"), "{e}");
        // A node that recorded no ID registers can't take it.
        let x86 = node_with(Some(NodeCpu {
            host: Default::default(),
            kvm_cpuid: Vec::new(),
            arm: None,
            tsc_khz: None,
        }));
        assert!(
            cpu_fits(None, Some(&vm), &x86)
                .unwrap_err()
                .contains("glidex-kvm-cpuid.service")
        );
    }
}
