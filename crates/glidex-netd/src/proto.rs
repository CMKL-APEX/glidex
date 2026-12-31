//! Wire protocol between the control plane and glidex-netd (spec §7.3).
//!
//! Newline-delimited JSON over a Unix socket: one request per line, one
//! response per line, one request in flight per connection. The first
//! request on a connection must be `hello`.

use glidex_dpu::{Backend, VfId};
use glidex_ovs::OvsError;
use glidex_ovs::bridge::{BridgeInfo, BridgeSpec};
use glidex_ovs::install::InstallRequest;
use glidex_ovs::ipmigrate::Snapshot;
use glidex_ovs::nat::{NatSpec, NatState};
use glidex_ovs::nic::Classification;
use glidex_ovs::roce::{RocePeer, RoceReport};
use glidex_ovs::uplink::{UplinkSpec, UplinkState};
use glidex_ovs::vm_port::{VmPortBinding, VmPortSpec};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::net::Ipv4Addr;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_LINE: usize = 1 << 20;
pub const DEFAULT_RUN_DIR: &str = "/run/glidex";
pub const FULL_SOCKET_NAME: &str = "netd.sock";
pub const STATUS_SOCKET_NAME: &str = "netd-ro.sock";
/// Second full-access socket, `root:glidex-admin 0660`, bound only when
/// the admin group exists (security spec §4).
pub const ADMIN_SOCKET_NAME: &str = "netd-admin.sock";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub op: Op,
    /// Who the caller acts for. Logged, never used for authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<OnBehalfOf>,
}

/// Audit context the control plane attaches to a request: the user it
/// acts for (security spec §8.3). netd can't verify it, so it only goes
/// to the log next to the peer uid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnBehalfOf {
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", content = "args", rename_all = "snake_case")]
pub enum Op {
    Hello {
        protocol: u32,
    },
    Probe,
    ListBridges,
    ListNat,
    ListVmPorts,
    ListUplinks,
    /// Traffic counters of every port on glidex bridges (metering,
    /// spec/13-metering.md §5.4). Read-only, but not a status op: traffic
    /// volumes are tenant data.
    PortStats,
    /// External-traffic counters of NAT networks, per network and per
    /// reserved MAC (spec/13-metering.md §5.5). Read-only; full socket only.
    NatCounters,
    /// Cumulative external-traffic counters of router SNAT zones, from
    /// conntrack accounting (spec/14-clustering.md §13.3). Read-only; full socket only.
    CtExternalCounters,
    /// Subnets two or more ports share, with their source routes and ARP
    /// settings (spec §8.6.5). Read-only; full socket only.
    ListSourceRoutes,
    InstallOvs(InstallRequest),
    InitDpdk(glidex_ovs::install::DpdkSettings),
    EnsureUplink(EnsureUplinkArgs),
    CommitUplink {
        bridge: String,
        name: String,
        token: String,
    },
    /// Set up again an uplink rolled back at start, with the first setup's
    /// safety: gateway check, then a commit window.
    ReapplyUplink {
        bridge: String,
        name: String,
    },
    /// The whole set of an uplink's RoCE peers (spec §8.7.3): what isn't
    /// listed goes.
    EnsureRocePeers(EnsureRocePeersArgs),
    DeleteUplink {
        bridge: String,
        name: String,
    },
    EnsureBridge(BridgeSpec),
    DeleteBridge {
        name: String,
    },
    EnsureNat(NatSpec),
    DeleteNat {
        bridge: String,
    },
    AttachVmPort(VmPortSpec),
    DetachVmPort {
        vm_id: String,
        nic_index: u8,
    },
    /// Move a VM port to another bridge (`br-int` and a glidex bridge, either
    /// way) without recreating its tap or socket (spec/14-clustering.md §11.3).
    /// The spec names the new bridge (and `ovn_lport` for `br-int`).
    MoveVmPort(VmPortSpec),
    /// The VM is being deleted: free its NAT reservations too.
    ReleaseVm {
        vm_id: String,
    },
    SyncVms {
        running: Vec<String>,
    },
    /// Make this host an OVN chassis (spec/14-clustering.md §11.3).
    EnsureOvnChassis(EnsureOvnChassisArgs),
    /// Read-only: the chassis, `ovn-controller` and which ports have flows.
    OvnStatus,
    /// Stop being a chassis. Refused while a glidex VM port is on `br-int`.
    LeaveOvn {
        confirm: bool,
    },
    /// Make the host's DPU a chassis of the cluster's OVN, next to the
    /// host's own (spec/31-dpu.md §8.3). Ops of their own rather than a
    /// target on the host's: an older netd refuses an op it doesn't know,
    /// where it would ignore an unknown field and act on the host.
    EnsureDpuChassis(EnsureDpuChassisArgs),
    /// Read-only: the DPU chassis's state, as `ovn_status` for the host.
    DpuOvnStatus {
        id: String,
    },
    /// The DPU stops being a chassis.
    LeaveDpuOvn {
        id: String,
        confirm: bool,
    },
    /// A CSR for the DPU's chassis certificate, from the key the DPU holds
    /// (made there on first use; it never leaves the DPU).
    DpuChassisCsr {
        id: String,
        chassis: String,
    },
    /// Run this server's part of OVN's databases (`ovn-central`).
    EnsureOvnCentral(EnsureOvnCentralArgs),
    /// Take a departed member out of OVN (kick it from the NB/SB clusters,
    /// delete its chassis). Run on a remaining server.
    ForgetOvnMember(ForgetOvnMemberArgs),
    /// Bind a PCI device's IOMMU group to vfio-pci for VMs
    /// (spec/22-host-topology.md §5.3).
    PrepareDevice {
        address: String,
        /// A pool's ceiling for GPU windows (spec/27-gpu-vms.md G18).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bar_mib: Option<u64>,
        /// Remove the device and rescan the bridge above it first, so the
        /// IOMMU sees a capability turned on since boot (ATS; H35).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        rescan: bool,
    },
    /// Put a prepared device's group back on its drivers.
    ReleaseDevice {
        address: String,
    },
    ListPreparedDevices,
    /// Read-only: the processes holding each of `groups` (`/dev/vfio/<g>`
    /// open), whoever runs them (spec/22-host-topology.md §5.1).
    DeviceHolders {
        groups: Vec<String>,
    },
    /// Keep exactly these devices at D0: runtime power management off and
    /// D3cold disallowed, on them and the bridges above them; anything kept
    /// before and not listed gets its values back
    /// (spec/22-host-topology.md §5.3a).
    KeepDevicesOn {
        addresses: Vec<String>,
    },
    /// Read-only: the root ports and switch downstream ports above these
    /// devices whose ACS is off (spec/22-host-topology.md H30), what each
    /// does with translated requests, and the devices' ATS (H31).
    AcsAbove {
        addresses: Vec<String>,
    },
    /// Direct Translated P2P on exactly these switch downstream ports, and
    /// nothing else of their ACS; any port set before and not listed gets
    /// its earlier value back (spec/22-host-topology.md H33, §5.3b).
    SwitchP2p {
        ports: Vec<String>,
    },
    /// Give a physical function `vfs` SR-IOV virtual functions
    /// (spec/22-host-topology.md §10.1); 0 removes them.
    SetSriovVfs {
        address: String,
        vfs: u32,
    },
    /// The node's DPU, its gaps and the management link's (spec/31-dpu.md
    /// §9.2, §10.1). Read-only, but full socket only: it shows
    /// tenant-adjacent state.
    DpuProbe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// The glidex ports on the DPU, with netd's records (§13).
    DpuListPorts,
}

/// Fields whose values never go to the log: private keys and PEM
/// material (`ensure_ovn_chassis`, `ensure_ovn_central`), and tokens.
fn is_secret_field(name: &str) -> bool {
    name.ends_with("_pem") || ["token", "password", "secret", "private_key"].contains(&name)
}

fn redact(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if is_secret_field(k) {
                    *x = Value::String("[REDACTED]".into());
                } else {
                    redact(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(redact),
        _ => {}
    }
}

impl Op {
    /// The operation as JSON for the request log, with secrets left out.
    pub fn log_args(&self) -> String {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        redact(&mut v);
        v.to_string()
    }

    /// Allowed on the world-accessible status socket (spec decision 7).
    pub fn is_status(&self) -> bool {
        matches!(self, Op::Hello { .. } | Op::Probe)
    }

    pub fn is_mutating(&self) -> bool {
        !matches!(
            self,
            Op::Hello { .. }
                | Op::Probe
                | Op::ListBridges
                | Op::ListNat
                | Op::ListVmPorts
                | Op::ListUplinks
                | Op::PortStats
                | Op::NatCounters
                | Op::CtExternalCounters
                | Op::ListSourceRoutes
                | Op::OvnStatus
                | Op::DpuOvnStatus { .. }
                | Op::ListPreparedDevices
                | Op::DeviceHolders { .. }
                | Op::AcsAbove { .. }
                | Op::DpuProbe { .. }
                | Op::DpuListPorts
        )
    }

    pub fn name(&self) -> &'static str {
        match self {
            Op::Hello { .. } => "hello",
            Op::Probe => "probe",
            Op::ListBridges => "list_bridges",
            Op::ListNat => "list_nat",
            Op::ListVmPorts => "list_vm_ports",
            Op::ListUplinks => "list_uplinks",
            Op::PortStats => "port_stats",
            Op::NatCounters => "nat_counters",
            Op::CtExternalCounters => "ct_external_counters",
            Op::ListSourceRoutes => "list_source_routes",
            Op::EnsureUplink(_) => "ensure_uplink",
            Op::CommitUplink { .. } => "commit_uplink",
            Op::ReapplyUplink { .. } => "ensure_uplink_reapply",
            Op::EnsureRocePeers(_) => "ensure_roce_peers",
            Op::DeleteUplink { .. } => "delete_uplink",
            Op::InstallOvs(_) => "install_ovs",
            Op::InitDpdk(_) => "init_dpdk",
            Op::EnsureBridge(_) => "ensure_bridge",
            Op::DeleteBridge { .. } => "delete_bridge",
            Op::EnsureNat(_) => "ensure_nat",
            Op::DeleteNat { .. } => "delete_nat",
            Op::AttachVmPort(_) => "attach_vm_port",
            Op::DetachVmPort { .. } => "detach_vm_port",
            Op::MoveVmPort(_) => "move_vm_port",
            Op::ReleaseVm { .. } => "release_vm",
            Op::SyncVms { .. } => "sync_vms",
            Op::EnsureOvnChassis(_) => "ensure_ovn_chassis",
            Op::OvnStatus => "ovn_status",
            Op::LeaveOvn { .. } => "leave_ovn",
            Op::EnsureDpuChassis(_) => "ensure_dpu_chassis",
            Op::DpuOvnStatus { .. } => "dpu_ovn_status",
            Op::LeaveDpuOvn { .. } => "leave_dpu_ovn",
            Op::DpuChassisCsr { .. } => "dpu_chassis_csr",
            Op::EnsureOvnCentral(_) => "ensure_ovn_central",
            Op::ForgetOvnMember(_) => "forget_ovn_member",
            Op::PrepareDevice { .. } => "prepare_device",
            Op::ReleaseDevice { .. } => "release_device",
            Op::ListPreparedDevices => "list_prepared_devices",
            Op::DeviceHolders { .. } => "device_holders",
            Op::DpuProbe { .. } => "dpu_probe",
            Op::DpuListPorts => "dpu_list_ports",
            Op::SetSriovVfs { .. } => "set_sriov_vfs",
            Op::KeepDevicesOn { .. } => "keep_devices_on",
            Op::AcsAbove { .. } => "acs_above",
            Op::SwitchP2p { .. } => "switch_p2p",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
}

impl ErrorBody {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            details: Value::Null,
        }
    }
}

impl From<&OvsError> for ErrorBody {
    fn from(e: &OvsError) -> Self {
        // The error serializes as {"code": ..., <fields>}; the fields are the details.
        let mut details = serde_json::to_value(e).unwrap_or(Value::Null);
        if let Value::Object(map) = &mut details {
            map.remove("code");
            if map.is_empty() {
                details = Value::Null;
            }
        } else {
            details = Value::Null;
        }
        Self {
            code: e.code().to_string(),
            message: e.to_string(),
            details,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

impl Response {
    pub fn ok(id: u64, value: Value) -> Self {
        Self {
            id,
            ok: Some(value),
            error: None,
        }
    }

    pub fn err(id: u64, error: ErrorBody) -> Self {
        Self {
            id,
            ok: None,
            error: Some(error),
        }
    }
}

// ---- Result payloads -------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    pub protocol: u32,
    pub netd_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachResult {
    pub port: String,
    pub binding: VmPortBinding,
    /// Reserved address when the bridge is a NAT network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv4: Option<Ipv4Addr>,
    /// The port's index for the metadata endpoint on a NAT network
    /// (spec/29-workload-identity.md §7.1): metad sees its requests come from
    /// `glidex_ovs::metadata::peer_address(index)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_index: Option<u16>,
    /// The backend the port is on (spec/31-dpu.md §5.1).
    #[serde(default, skip_serializing_if = "is_host")]
    pub backend: Backend,
}

fn is_host(b: &Backend) -> bool {
    *b == Backend::Host
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmPortRecord {
    pub spec: VmPortSpec,
    pub port: String,
    pub binding: VmPortBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv4: Option<Ipv4Addr>,
    pub owner_uid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_index: Option<u16>,
    /// The backend chosen at the first attach; a re-attach keeps it
    /// (spec/31-dpu.md §6 invariant).
    #[serde(default, skip_serializing_if = "is_host")]
    pub backend: Backend,
    /// The DPU VF the port holds (§5.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpu_vf: Option<VfId>,
}

/// One port of `dpu_list_ports`: what the DPU has, and netd's record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DpuPortInfo {
    pub port: glidex_dpu::ovs::DpuPortRow,
    pub recorded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NatInfo {
    #[serde(flatten)]
    pub state: NatState,
    pub dnsmasq_running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeRecord {
    pub spec: BridgeSpec,
    /// Live OVS state; `None` if the bridge is missing on the host.
    pub live: Option<BridgeInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureUplinkArgs {
    pub spec: UplinkSpec,
    /// Required to take over a NIC the host is using (CLI `--force`).
    #[serde(default)]
    pub confirm: bool,
    /// Migrate a DHCP-managed NIC's address anyway: it may only last until
    /// the lease expires (the DHCP client stays on the NIC).
    #[serde(default)]
    pub accept_dhcp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureRocePeersArgs {
    pub bridge: String,
    pub uplink: String,
    pub peers: Vec<RocePeer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureOvnChassisArgs {
    pub spec: glidex_ovs::ovn::ChassisSpec,
    pub certs: glidex_ovs::ovn::ChassisCerts,
}

/// `ensure_dpu_chassis`: the DPU `id` of `dpu.json` becomes `chassis`
/// (`node:<node id>-dpu`). The encapsulation address is the DPU's own,
/// from `dpu.json`; the certificate is the leader's signature of the
/// DPU's CSR. No private key: it stays on the DPU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureDpuChassisArgs {
    pub id: String,
    pub chassis: String,
    pub sb_remotes: Vec<String>,
    pub certs: crate::dpu_chassis::DpuChassisCerts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureOvnCentralArgs {
    pub spec: glidex_ovs::ovn::CentralSpec,
    pub certs: glidex_ovs::ovn::ChassisCerts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetOvnMemberArgs {
    /// The member's address in OVN's cluster (its advertise IP).
    pub address: String,
    /// Its chassis name (the node id).
    pub chassis: String,
    /// Whether it ran NB/SB databases.
    pub server: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub token: String,
    /// Unix seconds; rolled back if not committed by then.
    pub deadline: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UplinkRecord {
    pub spec: UplinkSpec,
    /// Driver the NIC had before a DPDK uplink rebound it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orig_driver: Option<String>,
    /// The NIC's IP configuration before migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
    /// Re-applying it at start failed and was rolled back: the NIC has its
    /// own address again and the uplink stays off the bridge until it is
    /// re-applied (`ensure_uplink_reapply`) or deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_rollback: Option<BootRollback>,
    /// It was set up accepting a DHCP-managed address (re-applied the same way).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accept_dhcp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootRollback {
    pub at: u64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UplinkPhase {
    Active,
    /// IP migrated; call `commit_uplink` with `token` before `deadline`.
    PendingCommit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UplinkResult {
    pub record: UplinkRecord,
    pub phase: UplinkPhase,
    pub live: UplinkState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classification: Option<Classification>,
    /// Its RoCE side as it is (spec §8.7.6), when it has `roce`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roce: Option<RoceReport>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub repaired: Vec<String>,
    pub detached: Vec<String>,
    /// glidex-tagged objects without a record: reported, never deleted.
    pub orphans: Vec<String>,
    pub errors: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_log_leaves_out_keys_and_pem() {
        let r: Request = serde_json::from_value(serde_json::json!({
            "id": 1, "op": "ensure_ovn_chassis", "args": {
                "spec": { "chassis": "node:n1", "sb_remotes": ["ssl:192.0.2.1:6642"],
                          "encap_ip": "192.0.2.2", "bridge_mappings": {}, "datapath": "system" },
                "certs": { "key_pem": "-----BEGIN PRIVATE KEY-----\nDUMMY\n-----END PRIVATE KEY-----\n",
                           "cert_pem": "CERT", "ca_pem": "CA" },
            }
        }))
        .unwrap();
        let log = r.op.log_args();
        assert!(
            !log.contains("PRIVATE KEY") && !log.contains("DUMMY"),
            "{log}"
        );
        assert!(!log.contains("CERT") && !log.contains("\"CA\""), "{log}");
        assert!(
            log.contains("node:n1") && log.contains("[REDACTED]"),
            "{log}"
        );
        // Ops without secrets are logged whole.
        let r: Request = serde_json::from_str(
            r#"{"id":2,"op":"detach_vm_port","args":{"vm_id":"abc","nic_index":0}}"#,
        )
        .unwrap();
        let logged: Value = serde_json::from_str(&r.op.log_args()).unwrap();
        assert_eq!(logged, serde_json::to_value(&r.op).unwrap());
    }

    #[test]
    fn wire_format() {
        let r: Request =
            serde_json::from_str(r#"{"id":1,"op":"hello","args":{"protocol":1}}"#).unwrap();
        assert_eq!(r.op, Op::Hello { protocol: 1 });
        let r: Request = serde_json::from_str(r#"{"id":2,"op":"probe"}"#).unwrap();
        assert_eq!(r.op, Op::Probe);
        let r: Request = serde_json::from_str(
            r#"{"id":3,"op":"detach_vm_port","args":{"vm_id":"abc","nic_index":0}}"#,
        )
        .unwrap();
        assert_eq!(r.op.name(), "detach_vm_port");
        assert!(serde_json::from_str::<Request>(r#"{"id":4,"op":"rm_rf"}"#).is_err());
        assert_eq!(
            serde_json::to_string(&Request {
                id: 5,
                op: Op::ListNat,
                on_behalf_of: None
            })
            .unwrap(),
            r#"{"id":5,"op":"list_nat"}"#
        );
    }

    #[test]
    fn on_behalf_of_is_optional() {
        let r: Request = serde_json::from_str(
            r#"{"id":1,"op":"release_vm","args":{"vm_id":"abc"},"on_behalf_of":{"user":"alice","project":"p1","request_id":"r-9"}}"#,
        )
        .unwrap();
        assert_eq!(
            r.op,
            Op::ReleaseVm {
                vm_id: "abc".into()
            }
        );
        let obo = r.on_behalf_of.clone().unwrap();
        assert_eq!(
            (
                obo.user.as_str(),
                obo.project.as_deref(),
                obo.request_id.as_deref()
            ),
            ("alice", Some("p1"), Some("r-9"))
        );
        assert_eq!(
            serde_json::from_str::<Request>(&serde_json::to_string(&r).unwrap()).unwrap(),
            r
        );

        // Only `user` is required; absent fields aren't serialized.
        let r: Request =
            serde_json::from_str(r#"{"id":2,"op":"list_nat","on_behalf_of":{"user":"bob"}}"#)
                .unwrap();
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"id":2,"op":"list_nat","on_behalf_of":{"user":"bob"}}"#
        );
        assert!(
            serde_json::from_str::<Request>(r#"{"id":3,"op":"list_nat","on_behalf_of":{}}"#)
                .is_err()
        );
    }

    #[test]
    fn classification() {
        assert!(Op::Probe.is_status() && !Op::Probe.is_mutating());
        assert!(!Op::ListBridges.is_status() && !Op::ListBridges.is_mutating());
        assert!(!Op::PortStats.is_status() && !Op::PortStats.is_mutating());
        assert!(!Op::NatCounters.is_status() && !Op::NatCounters.is_mutating());
        assert!(Op::SyncVms { running: vec![] }.is_mutating());
    }

    #[test]
    fn error_body_carries_details() {
        let body = ErrorBody::from(&OvsError::ConfirmationRequired {
            impact: "restart".into(),
        });
        assert_eq!(body.code, "confirmation_required");
        assert_eq!(body.details["impact"], "restart");
        let body = ErrorBody::from(&OvsError::Io("x".into()));
        assert_eq!(body.code, "internal");
    }
}
