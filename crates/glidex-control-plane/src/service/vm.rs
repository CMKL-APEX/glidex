//! `glidex.vm.v1` (spec/12-reconciliation.md §7, §12): VMs. Creating one is a
//! compound request (spec/11-security.md §7.4): every disk, credential,
//! network, PCI device and host path it names is checked on its own.
//! Writes change the desired state and return at once, or with `wait`,
//! once the VM controller acted (§12.3). The REST twins in `api/vms.rs`
//! and the RPC adapter in `api/rpc/vm.rs` call these.

use super::common::{condition_pb, event_pb, hypervisor_of, hypervisor_pb, ts, ts_opt};
use super::{Call, ServiceError, ServiceResult};
use crate::api::vms::{device_bdf, pci_entities, read_log_tail};
use crate::api::{credential_entities, disk_entities, project_entities, vm_entities};
use crate::authz::{Ent, EntitySet};
use crate::models::{self as m, PowerState, Vm, VmConfig};
use crate::state::{ConfigPatch, VmOptions, VmPatch, Waited};
use axum::http::StatusCode;
use glidex_api::proto::glidex::vm::v1 as pb;
use std::time::Duration;

/// Longest `wait` (and stop grace).
const MAX_WAIT_SECS: u64 = 300;

fn manager_err(e: crate::state::VmManagerError) -> ServiceError {
    crate::api::error_to_response(e).into()
}

// ---- conversions ----------------------------------------------------------

fn state_pb(s: m::VmState) -> pb::VmState {
    use m::VmState as S;
    match s {
        S::Created => pb::VmState::VM_STATE_CREATED,
        S::Starting => pb::VmState::VM_STATE_STARTING,
        S::Running => pb::VmState::VM_STATE_RUNNING,
        S::Paused => pb::VmState::VM_STATE_PAUSED,
        S::Stopping => pb::VmState::VM_STATE_STOPPING,
        S::Stopped => pb::VmState::VM_STATE_STOPPED,
        S::Failed => pb::VmState::VM_STATE_FAILED,
        S::Unknown => pb::VmState::VM_STATE_UNKNOWN,
    }
}

fn power_pb(p: PowerState) -> pb::PowerState {
    match p {
        PowerState::Running => pb::PowerState::POWER_STATE_RUNNING,
        PowerState::Paused => pb::PowerState::POWER_STATE_PAUSED,
        PowerState::Stopped => pb::PowerState::POWER_STATE_STOPPED,
    }
}

fn power_of(p: pb::PowerState) -> Option<PowerState> {
    match p {
        pb::PowerState::POWER_STATE_RUNNING => Some(PowerState::Running),
        pb::PowerState::POWER_STATE_PAUSED => Some(PowerState::Paused),
        pb::PowerState::POWER_STATE_STOPPED => Some(PowerState::Stopped),
        pb::PowerState::POWER_STATE_UNSPECIFIED => None,
    }
}

fn restart_pb(r: m::RestartPolicy) -> pb::RestartPolicy {
    match r {
        m::RestartPolicy::OnFailure => pb::RestartPolicy::RESTART_POLICY_ON_FAILURE,
        m::RestartPolicy::Never => pb::RestartPolicy::RESTART_POLICY_NEVER,
    }
}

fn restart_of(r: pb::RestartPolicy) -> Option<m::RestartPolicy> {
    match r {
        pb::RestartPolicy::RESTART_POLICY_ON_FAILURE => Some(m::RestartPolicy::OnFailure),
        pb::RestartPolicy::RESTART_POLICY_NEVER => Some(m::RestartPolicy::Never),
        pb::RestartPolicy::RESTART_POLICY_UNSPECIFIED => None,
    }
}

fn numa_pb(p: m::NumaPolicy) -> pb::NumaPolicy {
    match p {
        m::NumaPolicy::None => pb::NumaPolicy::NUMA_POLICY_NONE,
        m::NumaPolicy::Preferred => pb::NumaPolicy::NUMA_POLICY_PREFERRED,
        m::NumaPolicy::Strict => pb::NumaPolicy::NUMA_POLICY_STRICT,
        m::NumaPolicy::Aligned => pb::NumaPolicy::NUMA_POLICY_ALIGNED,
    }
}

fn numa_of(p: pb::NumaPolicy) -> Option<m::NumaPolicy> {
    match p {
        pb::NumaPolicy::NUMA_POLICY_NONE => Some(m::NumaPolicy::None),
        pb::NumaPolicy::NUMA_POLICY_PREFERRED => Some(m::NumaPolicy::Preferred),
        pb::NumaPolicy::NUMA_POLICY_STRICT => Some(m::NumaPolicy::Strict),
        pb::NumaPolicy::NUMA_POLICY_ALIGNED => Some(m::NumaPolicy::Aligned),
        pb::NumaPolicy::NUMA_POLICY_UNSPECIFIED => None,
    }
}

fn numa_share_pb(s: &m::NumaShare) -> pb::NumaShare {
    pb::NumaShare {
        node: s.node,
        vcpus: s.vcpus,
        memory_mib: s.memory_mib,
        devices: s.devices.clone(),
        ..Default::default()
    }
}

fn cpu_pb(p: m::CpuPolicy) -> pb::CpuPolicy {
    match p {
        m::CpuPolicy::Shared => pb::CpuPolicy::CPU_POLICY_SHARED,
        m::CpuPolicy::Dedicated => pb::CpuPolicy::CPU_POLICY_DEDICATED,
    }
}

fn cpu_of(p: pb::CpuPolicy) -> Option<m::CpuPolicy> {
    match p {
        pb::CpuPolicy::CPU_POLICY_SHARED => Some(m::CpuPolicy::Shared),
        pb::CpuPolicy::CPU_POLICY_DEDICATED => Some(m::CpuPolicy::Dedicated),
        pb::CpuPolicy::CPU_POLICY_UNSPECIFIED => None,
    }
}

fn boot_pb(h: m::HostBootPolicy) -> pb::HostBootPolicy {
    match h {
        m::HostBootPolicy::Resume => pb::HostBootPolicy::HOST_BOOT_POLICY_RESUME,
        m::HostBootPolicy::Stop => pb::HostBootPolicy::HOST_BOOT_POLICY_STOP,
    }
}

fn boot_of(h: pb::HostBootPolicy) -> Option<m::HostBootPolicy> {
    match h {
        pb::HostBootPolicy::HOST_BOOT_POLICY_RESUME => Some(m::HostBootPolicy::Resume),
        pb::HostBootPolicy::HOST_BOOT_POLICY_STOP => Some(m::HostBootPolicy::Stop),
        pb::HostBootPolicy::HOST_BOOT_POLICY_UNSPECIFIED => None,
    }
}

fn exit_pb(e: &m::ExitRecord) -> pb::ExitRecord {
    use m::ExitCause as C;
    pb::ExitRecord {
        at: ts(e.at).into(),
        instance_id: e.instance_id.clone(),
        cause: match e.cause {
            C::Requested => pb::ExitCause::EXIT_CAUSE_REQUESTED,
            C::Terminated => pb::ExitCause::EXIT_CAUSE_TERMINATED,
            C::CleanExit => pb::ExitCause::EXIT_CAUSE_CLEAN_EXIT,
            C::Crashed => pb::ExitCause::EXIT_CAUSE_CRASHED,
            C::LaunchFailed => pb::ExitCause::EXIT_CAUSE_LAUNCH_FAILED,
            C::HostReboot => pb::ExitCause::EXIT_CAUSE_HOST_REBOOT,
            C::Lost => pb::ExitCause::EXIT_CAUSE_LOST,
            C::MigrationFailed => pb::ExitCause::EXIT_CAUSE_MIGRATION_FAILED,
        }
        .into(),
        code: e.code,
        signal: e.signal,
        message: e.message.clone(),
        launched_at: ts_opt(e.launched_at).into(),
        ..Default::default()
    }
}

fn attachment_of(a: &pb::NetworkAttachment) -> m::NetworkAttachment {
    m::NetworkAttachment {
        network: a.network.clone(),
        mac: a.mac.clone(),
        queue_pairs: a.queue_pairs.map(|q| q.min(u32::from(u8::MAX)) as u8),
        port_security: a.port_security.unwrap_or(true),
        allowed_addresses: a.allowed_addresses.clone(),
        // Only a fork's NICs start down (spec/33 D14), never one asked for.
        down: false,
    }
}

/// A VM as the API shows it, without the caller's view (its node's name,
/// OVN addresses): for error details. The runtime paths stay private
/// (spec/11-security.md §9).
/// `status.migration` as the API shows it (spec/32-live-migration.md
/// §10): the node-to-node fields stay inside the cluster.
fn migration_pb(m: &m::Migration) -> pb::VmMigration {
    use m::MigrationPhase as P;
    use pb::MigrationPhase as Q;
    pb::VmMigration {
        target: m.target.clone(),
        phase: match m.phase {
            P::Checking => Q::MIGRATION_PHASE_CHECKING,
            P::Preparing => Q::MIGRATION_PHASE_PREPARING,
            P::Copying => Q::MIGRATION_PHASE_COPYING,
            P::Switching => Q::MIGRATION_PHASE_SWITCHING,
            P::Committed => Q::MIGRATION_PHASE_COMMITTED,
            P::Cancelling => Q::MIGRATION_PHASE_CANCELLING,
            P::Failed => Q::MIGRATION_PHASE_FAILED,
        }
        .into(),
        started_at: m.started_at,
        updated_at: m.updated_at,
        downtime_ms: m.downtime_ms,
        bytes: m.bytes,
        iteration: m.iteration,
        dirty_rate: m.dirty_rate,
        reason: m.reason.clone(),
        operation: m.operation.clone(),
        ..Default::default()
    }
}

pub fn vm_pb_plain(vm: &Vm) -> pb::Vm {
    let config = vm.config();
    pb::Vm {
        id: vm.id.clone(),
        name: vm.name.clone(),
        project: vm.project.clone(),
        state: state_pb(vm.state()).into(),
        desired_state: power_pb(vm.spec.power).into(),
        generation: vm.generation,
        observed_generation: vm.status.observed_generation,
        resource_version: vm.resource_version,
        restart_required: Some(
            vm.condition("RestartRequired")
                .is_some_and(|c| c.status == m::Tristate::True),
        ),
        conditions: vm.status.conditions.iter().map(condition_pb).collect(),
        last_exit: vm.status.last_exit.as_ref().map(exit_pb).into(),
        restart_policy: restart_pb(vm.spec.restart_policy).into(),
        on_host_boot: boot_pb(vm.spec.on_host_boot).into(),
        stop_grace_secs: vm.spec.stop_grace_secs,
        deleting: vm.deletion_requested_at.is_some().then_some(true),
        node: vm.status.placement.as_ref().map(|p| p.node.clone()),
        vcpu_count: u32::from(config.vcpu_count),
        min_vcpus: config.min_vcpus.map(u32::from),
        max_vcpus: config.max_vcpus.map(u32::from),
        cpu_weight: config.cpu_weight,
        mem_size_mib: config.mem_size_mib,
        hypervisor: hypervisor_pb(config.hypervisor).into(),
        vfio_devices: config.vfio_devices.clone(),
        credential: config.credential.clone(),
        service_account: config.service_account.clone(),
        metadata_helper: config.metadata_helper,
        guest_agent: config.guest_agent,
        nics: config
            .networks
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let live = vm.status.nics.iter().find(|n| n.nic_index as usize == i);
                pb::Nic {
                    network: a.network.clone(),
                    mac: a.mac.clone().unwrap_or_default(),
                    port: live.and_then(|n| n.port.clone()),
                    ipv4: live.and_then(|n| n.ipv4).map(|ip| ip.to_string()),
                    port_security: Some(a.port_security),
                    allowed_addresses: a.allowed_addresses.clone(),
                    down: a.down,
                    ..Default::default()
                }
            })
            .collect(),
        firmware: config.firmware_image.clone(),
        kernel: config.kernel_image.clone(),
        kernel_from_disk: config.kernel_from_disk.then_some(true),
        booted_kernel: vm.status.disk_kernel.as_ref().map(|k| k.image.clone()),
        migration: vm.status.migration.as_ref().map(migration_pb).into(),
        operation: vm.status.operation.clone(),
        fork_of: vm
            .spec
            .fork_of
            .as_ref()
            .map(|f| pb::ForkOf {
                checkpoint: f.checkpoint.clone(),
                vm: f.vm.clone(),
                root: f.root.clone(),
                token_ttl: f.token_ttl.unwrap_or_default(),
                ..Default::default()
            })
            .into(),
        restore_pending: vm.status.restore_pending,
        own_seed: config.cloud_init_path.is_some(),
        post_fork: vm.status.post_fork.map(|p| p.as_str().to_string()),
        previous_kernel: vm
            .status
            .disk_kernel
            .as_ref()
            .and_then(|k| k.previous.clone()),
        boot: if config.firmware_path.is_some() {
            pb::BootMode::BOOT_MODE_FIRMWARE
        } else {
            pb::BootMode::BOOT_MODE_KERNEL
        }
        .into(),
        root_disk: config.root_disk.clone(),
        data_disks: config.data_disks.clone(),
        hugepages: config.hugepages,
        hugepage_size: config.hugepage_size.clone(),
        page_kib: vm.status.placement.as_ref().and_then(|p| p.page_kib),
        numa_policy: numa_pb(config.numa_policy).into(),
        cpu_policy: cpu_pb(config.cpu_policy).into(),
        numa_node: vm.status.placement.as_ref().and_then(|p| p.numa_node),
        numa: vm
            .status
            .placement
            .iter()
            .flat_map(|p| p.numa.iter())
            .map(numa_share_pb)
            .collect(),
        cpus: vm
            .status
            .placement
            .as_ref()
            .map(|p| p.cpus.clone())
            .unwrap_or_default(),
        devices: config.devices.iter().map(device_request_pb).collect(),
        gpus: config.gpus.as_ref().map(gpu_request_pb).into(),
        pool_devices: vm
            .status
            .placement
            .iter()
            .flat_map(|p| p.pool_devices.iter())
            .map(pool_device_pb)
            .collect(),
        ..Default::default()
    }
}

fn device_request_pb(r: &m::DeviceRequest) -> pb::DeviceRequest {
    pb::DeviceRequest {
        pool: r.pool.clone(),
        count: r.count,
        same_switch: r.same_switch,
        tenant_pool: r.tenant_pool.clone(),
        ..Default::default()
    }
}

fn pool_device_pb(d: &m::PoolDevice) -> pb::PoolDevice {
    pb::PoolDevice {
        pool: d.pool.clone(),
        address: d.address.clone(),
        ..Default::default()
    }
}

/// Pool requests as the model has them: a count of 0 means 1.
fn device_requests_of(rs: &[pb::DeviceRequest]) -> Vec<m::DeviceRequest> {
    rs.iter()
        .map(|r| m::DeviceRequest {
            pool: r.pool.clone(),
            count: r.count.max(1),
            same_switch: r.same_switch,
            tenant_pool: r.tenant_pool.clone().filter(|t| !t.is_empty()),
        })
        .collect()
}

/// Requests naming a tenant pool of the project's tenant become requests
/// of its cluster pool, remembering the tenant pool (spec/22-host-topology.md
/// §9.1a). The project must be one of the tenant pool's, and the tenant
/// still granted the cluster pool; its `max` is checked with the quotas.
fn resolve_tenant_pools(
    call: &Call,
    project: &str,
    rs: &mut [m::DeviceRequest],
) -> ServiceResult<()> {
    let cluster = call.manager().pci_pools();
    let tenant = || -> ServiceResult<String> {
        let p = call
            .manager()
            .projects()
            .get(project)
            .map_err(|e| {
                ServiceError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
            })?
            .ok_or_else(|| {
                ServiceError::new(StatusCode::NOT_FOUND, "not_found", "project not found")
            })?;
        Ok(p.tenant_id)
    };
    for r in rs.iter_mut() {
        let name = match &r.tenant_pool {
            Some(t) => t.clone(),
            None if cluster.iter().any(|p| p.name == r.pool) => continue,
            None => r.pool.clone(),
        };
        let tid = tenant()?;
        let tp = call
            .auth()
            .tenants
            .device_pool(&tid, &name)
            .map_err(|e| {
                ServiceError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
            })?
            .ok_or_else(|| {
                ServiceError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_config",
                    format!("no device pool {name}"),
                )
            })?;
        if !tp.projects.iter().any(|p| p == project) {
            return Err(ServiceError::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!("this project is not one of tenant pool {name}'s"),
            ));
        }
        if !crate::api::vms::pool_tenant_grants(call, &tp.from).contains(&tid) {
            return Err(ServiceError::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!(
                    "tenant pool {name}: the tenant is no longer granted pool {}",
                    tp.from
                ),
            ));
        }
        r.pool = tp.from;
        r.tenant_pool = Some(name);
    }
    Ok(())
}

/// What a `gpus` request comes to (spec/27-gpu-vms.md §3): its pool resolved,
/// and the sizing the pool gives per device, for fields the VM leaves out.
struct GpuExpansion {
    request: m::GpuRequest,
    vcpus: Option<u32>,
    memory_mib: Option<u32>,
    hugepages: Option<bool>,
    cpu_policy: Option<m::CpuPolicy>,
}

/// Resolve `gpus` for `project`: the named pool (a cluster pool, or a
/// tenant pool the project is one of), else the project's only GPU pool;
/// sizing from the cluster pool's `per_device`.
fn expand_gpus(call: &Call, project: &str, g: &pb::GpuRequest) -> ServiceResult<GpuExpansion> {
    let bad = |msg: String| ServiceError::new(StatusCode::BAD_REQUEST, "invalid_config", msg);
    if g.count == 0 {
        return Err(bad("gpus: count must be at least 1".into()));
    }
    let cluster = call.manager().pci_pools();
    let tenant = call
        .manager()
        .projects()
        .get(project)
        .ok()
        .flatten()
        .map(|p| p.tenant_id)
        .unwrap_or_default();
    let tenant_pools = call
        .auth()
        .tenants
        .device_pools(&tenant)
        .unwrap_or_default();
    // A cluster pool `project` may use directly (not one its tenant
    // reaches only through tenant pools, H25).
    let usable =
        |p: &crate::config::PciPool| crate::api::vms::may_use_pool_directly(call, &p.name, project);
    // (name asked for, the cluster pool behind it)
    let (name, base) = match &g.pool {
        Some(n) => {
            let base = cluster
                .iter()
                .find(|p| p.name == *n)
                .or_else(|| {
                    tenant_pools
                        .iter()
                        .find(|t| t.name == *n)
                        .and_then(|t| cluster.iter().find(|p| p.name == t.from))
                })
                .ok_or_else(|| bad(format!("gpus: no device pool {n}")))?;
            (n.clone(), base)
        }
        None => {
            let is_gpu = |p: &crate::config::PciPool| p.class.as_deref() == Some("gpu");
            let mut found: Vec<(String, &crate::config::PciPool)> = cluster
                .iter()
                .filter(|p| is_gpu(p) && usable(p))
                .map(|p| (p.name.clone(), p))
                .collect();
            for t in &tenant_pools {
                if t.projects.iter().any(|p| p == project)
                    && let Some(p) = cluster.iter().find(|p| p.name == t.from && is_gpu(p))
                {
                    found.push((t.name.clone(), p));
                }
            }
            match found.len() {
                1 => found.remove(0),
                0 => return Err(bad("gpus: this project may use no GPU pool".into())),
                _ => {
                    let names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
                    return Err(bad(format!(
                        "gpus: name the pool, one of {}",
                        names.join(", ")
                    )));
                }
            }
        }
    };
    // No pool has a fabric until GV5: an absent `nvlink` is `false`
    // (spec/27-gpu-vms.md G11), and `true` can't be met.
    if g.nvlink == Some(true) {
        return Err(bad(format!(
            "gpus: NVLink needs a fabric (Fabric Manager, spec/27-gpu-vms.md §7), and pool {name} has none"
        )));
    }
    let per = base.per_device.as_ref();
    Ok(GpuExpansion {
        request: m::GpuRequest {
            count: g.count,
            pool: name,
            nvlink: Some(false),
        },
        vcpus: per.map(|d| d.vcpus * g.count),
        memory_mib: per.map(|d| d.memory_mib * g.count),
        hugepages: per.and_then(|d| d.hugepages),
        cpu_policy: per.and_then(|d| d.cpu_policy),
    })
}

fn gpu_request_pb(g: &m::GpuRequest) -> pb::GpuRequest {
    pb::GpuRequest {
        count: g.count,
        pool: Some(g.pool.clone()),
        nvlink: g.nvlink,
        ..Default::default()
    }
}

/// Fill in what `gpus` gives, for the fields a create or preview left out.
#[allow(clippy::too_many_arguments)]
fn apply_gpus(
    x: &GpuExpansion,
    devices: &mut Vec<pb::DeviceRequest>,
    numa: &mut buffa::EnumValue<pb::NumaPolicy>,
    cpu: &mut buffa::EnumValue<pb::CpuPolicy>,
    hugepages: &mut Option<bool>,
    vcpu_count: &mut u32,
    mem_size_mib: &mut u32,
) -> ServiceResult<()> {
    if devices.iter().any(|d| d.pool == x.request.pool) {
        return Err(ServiceError::new(
            StatusCode::BAD_REQUEST,
            "invalid_config",
            format!("gpus and devices both ask pool {}", x.request.pool),
        ));
    }
    devices.push(pb::DeviceRequest {
        pool: x.request.pool.clone(),
        count: x.request.count,
        ..Default::default()
    });
    if numa
        .as_known()
        .is_none_or(|p| p == pb::NumaPolicy::NUMA_POLICY_UNSPECIFIED)
    {
        *numa = pb::NumaPolicy::NUMA_POLICY_ALIGNED.into();
    }
    if let Some(c) = x.cpu_policy
        && cpu
            .as_known()
            .is_none_or(|p| p == pb::CpuPolicy::CPU_POLICY_UNSPECIFIED)
    {
        *cpu = cpu_pb(c).into();
    }
    if hugepages.is_none() {
        *hugepages = x.hugepages;
    }
    if *vcpu_count == 0 {
        *vcpu_count = x.vcpus.unwrap_or(0);
    }
    if *mem_size_mib == 0 {
        *mem_size_mib = x.memory_mib.unwrap_or(0);
    }
    if *vcpu_count == 0 || *mem_size_mib == 0 {
        return Err(ServiceError::new(
            StatusCode::BAD_REQUEST,
            "invalid_config",
            format!(
                "gpus: give vcpu_count and mem_size_mib, or set per_device on pool {}",
                x.request.pool
            ),
        ));
    }
    Ok(())
}

/// Each requested pool exists, and the caller may use it for `project`
/// (`usePciPool`, spec/22-host-topology.md §9). A request naming the
/// cluster pool itself, once the project's tenant has tenant pools on
/// it, needs more than the tenant's grant (H25).
fn check_pools(call: &Call, project: &str, rs: &[m::DeviceRequest]) -> ServiceResult<()> {
    let pools = call.manager().pci_pools();
    let with_project: &[(&'static str, Ent)] = &[("project", Ent::Project(project.to_string()))];
    for r in rs {
        if !pools.iter().any(|p| p.name == r.pool) {
            return Err(ServiceError::new(
                StatusCode::BAD_REQUEST,
                "invalid_config",
                format!("no device pool {}", r.pool),
            ));
        }
        if r.tenant_pool.is_none() {
            let (e, es, split) = crate::api::vms::direct_pool_entities(call, &r.pool, project);
            if split.is_empty() {
                call.require_action("usePciPool", e, es, with_project)?;
            } else if !call.allowed_action("usePciPool", e, es, with_project) {
                return Err(ServiceError::new(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    format!(
                        "this project's tenant uses pool {} through its tenant pools: ask for one of {}",
                        r.pool,
                        split.join(", ")
                    ),
                ));
            }
            continue;
        }
        let (e, mut es) = crate::api::vms::pci_pool_entities(call, &r.pool);
        es.project(project);
        call.require_action("usePciPool", e, es, with_project)?;
    }
    Ok(())
}

/// A VM as the caller sees it: with its node's name, its networks' names
/// and, on OVN networks, the address the control plane reserved (OVN's
/// DHCP hands it out, so the controller on the VM's node never learns it;
/// the reservations are in the cluster store, which an agent doesn't hold).
pub fn vm_pb(call: &Call, vm: &Vm) -> pb::Vm {
    let mut v = vm_pb_plain(vm);
    v.node_name = v
        .node
        .as_deref()
        .and_then(|n| call.manager().nodes().get(n).ok().flatten())
        .map(|n| n.spec.name);
    if v.nics.iter().any(|n| n.ipv4.is_none()) {
        let res =
            crate::ipam::list_reservations(&call.manager().store.database()).unwrap_or_default();
        for (i, nic) in v
            .nics
            .iter_mut()
            .enumerate()
            .filter(|(_, n)| n.ipv4.is_none())
        {
            nic.ipv4 = res
                .iter()
                .find(|x| x.vm_id == vm.id && x.nic as usize == i && x.network == nic.network)
                .map(|x| x.ip.to_string());
        }
    }
    for n in &mut v.nics {
        n.network_name = call.manager().get_network(&n.network).ok().map(|n| n.name);
    }
    v
}

// ---- answers to writes ----------------------------------------------------

/// Where a VM write left the VM (spec/12-reconciliation.md §12.3).
pub enum VmReply {
    /// Not waited for: the VM as written.
    Now(pb::Vm),
    /// Waited for, and the controller converged.
    Settled(pb::Vm),
    /// Waited for, and the time ran out.
    Pending(pb::Vm),
    Gone,
}

impl VmReply {
    /// The VM and whether it settled, for an RPC answer.
    pub fn parts(self) -> (Option<pb::Vm>, Option<bool>) {
        match self {
            VmReply::Now(v) => (Some(v), None),
            VmReply::Settled(v) => (Some(v), Some(true)),
            VmReply::Pending(v) => (Some(v), Some(false)),
            VmReply::Gone => (None, Some(true)),
        }
    }
}

/// The error a failed reconcile reports when the caller waited for it
/// (D20): what the call would have returned synchronously.
fn failed_reconcile(call: &Call, vm: &Vm) -> ServiceError {
    let (status, axum::Json(e)) = crate::api::errors::failed_reconcile_response(vm);
    let mut s = ServiceError::new(status, e.error, e.message);
    s.details = e.details;
    // A disk that moves: the operation that follows its move
    // (spec/34-operations.md D25), as the refusals of the API name it.
    if s.details["reason"] == "DiskMoving" {
        let c = vm.config();
        let op = c
            .root_disk
            .iter()
            .chain(c.data_disks.iter())
            .filter_map(|id| call.manager().images.get_disk(id).ok())
            .find_map(|d| d.move_operation().map(str::to_string));
        if let (Some(op), Some(o)) = (op, s.details.as_object_mut()) {
            o.insert("operation".into(), serde_json::json!(op));
        }
    }
    s
}

async fn respond(
    call: &Call,
    vm: Vm,
    wait: Option<u32>,
    warnings: Vec<String>,
) -> ServiceResult<VmReply> {
    let with = |vm: &Vm| {
        let mut v = vm_pb(call, vm);
        v.warnings = warnings.clone();
        v
    };
    let Some(secs) = wait else {
        return Ok(VmReply::Now(with(&vm)));
    };
    let secs = u64::from(secs).min(MAX_WAIT_SECS);
    Ok(
        match call
            .manager()
            .wait_converged(&vm.id, vm.generation, Duration::from_secs(secs))
            .await
        {
            Waited::Decided(v) if v.is_converged() => VmReply::Settled(with(&v)),
            Waited::Decided(v) => return Err(failed_reconcile(call, &v)),
            Waited::Gone | Waited::TimedOut(None) => VmReply::Gone,
            Waited::TimedOut(Some(v)) => VmReply::Pending(with(&v)),
        },
    )
}

/// The VM `id`, if the caller may see it (else not found), and its
/// entities.
async fn visible_vm(call: &Call, id: &str) -> ServiceResult<(Vm, Ent, EntitySet)> {
    let vm = call.manager().get_vm(id).await.map_err(manager_err)?;
    call.set_project(&vm.project);
    call.set_target(format!("vm:{}", vm.id));
    let (e, es) = vm_entities(&vm);
    call.require_visible("readVm", e.clone(), es.clone(), "VM")?;
    Ok((vm, e, es))
}

// ---- reads ----------------------------------------------------------------

pub async fn list_vms(call: &Call, req: pb::ListVmsRequest) -> ServiceResult<pb::ListVmsResponse> {
    let only = match &req.project {
        Some(p) => Some(call.target_project(Some(p))?),
        None => None,
    };
    let visible = call.visible_projects()?;
    let mut vms: Vec<pb::Vm> = Vec::new();
    for vm in call.manager().list_vms().await {
        if only.as_ref().is_some_and(|p| *p != vm.project) || !visible.contains(&vm.project) {
            continue;
        }
        let (e, es) = vm_entities(&vm);
        if call.allowed("readVm", e, es) {
            vms.push(vm_pb(call, &vm));
        }
    }
    vms.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(pb::ListVmsResponse {
        vms,
        ..Default::default()
    })
}

pub async fn get_vm(call: &Call, req: pb::GetVmRequest) -> ServiceResult<pb::GetVmResponse> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    Ok(pb::GetVmResponse {
        vm: vm_pb(call, &vm).into(),
        ..Default::default()
    })
}

pub async fn vm_events(
    call: &Call,
    req: pb::ListVmEventsRequest,
) -> ServiceResult<pb::ListVmEventsResponse> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    let events = call.manager().vm_events(&vm.id).map_err(manager_err)?;
    Ok(pb::ListVmEventsResponse {
        events: events.iter().map(event_pb).collect(),
        ..Default::default()
    })
}

/// Where a VM would go (spec/16-clustering-ui.md §5.1). Whoever may create a
/// VM in the project may see where it would fit.
pub async fn preview_placement(
    call: &Call,
    mut req: pb::PreviewPlacementRequest,
) -> ServiceResult<pb::PreviewPlacementResponse> {
    let project = call.target_project(req.project.as_deref())?;
    call.require_action(
        "createVm",
        Ent::Project(project.clone()),
        project_entities(&project),
        &[],
    )?;
    if let Some(g) = req.gpus.as_option() {
        let x = expand_gpus(call, &project, g)?;
        apply_gpus(
            &x,
            &mut req.devices,
            &mut req.numa_policy,
            &mut req.cpu_policy,
            &mut req.hugepages,
            &mut req.vcpu_count,
            &mut req.mem_size_mib,
        )?;
    }
    let hypervisor = hypervisor_of(req.hypervisor.as_known().unwrap_or_default());
    let mut pool_requests = device_requests_of(&req.devices);
    resolve_tenant_pools(call, &project, &mut pool_requests)?;
    let mut cfg = serde_json::json!({
        "vcpu_count": req.vcpu_count.min(u32::from(u8::MAX)), "mem_size_mib": req.mem_size_mib,
        "rootfs_path": "", "kernel_args": "", "hugepages": req.hugepages,
        "networks": req.networks.iter().map(attachment_of).collect::<Vec<_>>(),
        "vfio_devices": req.vfio_devices,
        "hugepage_size": req.hugepage_size,
        "numa_policy": numa_of(req.numa_policy.as_known().unwrap_or_default()).unwrap_or_default(),
        "cpu_policy": cpu_of(req.cpu_policy.as_known().unwrap_or_default()).unwrap_or_default(),
        "devices": pool_requests,
    });
    if let Some(h) = hypervisor {
        cfg["hypervisor"] = serde_json::json!(h);
    }
    let config: VmConfig = serde_json::from_value(cfg)
        .map_err(|e| ServiceError::new(StatusCode::BAD_REQUEST, "invalid", e.to_string()))?;
    let fits = call
        .manager()
        .preview_placement(
            &project,
            &config,
            req.node.clone(),
            &req.data_disks,
            req.image.as_deref(),
        )
        .await
        .map_err(manager_err)?;
    let pick = fits
        .first()
        .filter(|f| f.refused.is_none())
        .map(|f| f.id.clone());
    Ok(pb::PreviewPlacementResponse {
        pick,
        nodes: fits
            .into_iter()
            .map(|f| pb::NodeFit {
                id: f.id,
                name: f.name,
                refused: f.refused,
                vcpus_taken: f.vcpus_taken,
                vcpus_capacity: f.vcpus_capacity,
                mem_mib_taken: f.mem_mib_taken,
                mem_mib_capacity: f.mem_mib_capacity,
                vms: f.vms,
                page_kib: f.page_kib,
                hugepages_mib_taken: f.hugepages_mib_taken,
                hugepages_mib_capacity: f.hugepages_mib_capacity,
                numa_aligned: (f.numa_node.is_some() || !f.cpus.is_empty() || !f.numa_aligned)
                    .then_some(f.numa_aligned),
                numa_node: f.numa_node,
                cpus: f.cpus,
                pool_devices: f.pool_devices.iter().map(pool_device_pb).collect(),
                numa: f.numa.iter().map(numa_share_pb).collect(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    })
}

// ---- create ---------------------------------------------------------------

/// Whether a create request names a host path (spec/11-security.md §7.4).
/// Firmware is a managed image (`firmware`) like the disks; a
/// `firmware_path` is a host path like any other.
fn names_host_path(req: &pb::CreateVmRequest) -> bool {
    !req.kernel_image_path.is_empty()
        || !req.rootfs_path.is_empty()
        || req.cloud_init_path.is_some()
        || req.firmware_path.is_some()
        || req.initrd_path.is_some()
}

pub async fn create_vm(call: &Call, mut req: pb::CreateVmRequest) -> ServiceResult<VmReply> {
    let project = call.target_project(req.project.as_deref())?;
    call.set_project(&project);
    let pent = Ent::Project(project.clone());
    let pes = project_entities(&project);
    call.require(pent.clone(), pes.clone())?;
    call.require_admitted(&project)?;
    // Only after the project's own check: what pools it may use is the
    // project's business.
    let gpus = match req.gpus.as_option() {
        Some(g) => {
            let x = expand_gpus(call, &project, g)?;
            apply_gpus(
                &x,
                &mut req.devices,
                &mut req.numa_policy,
                &mut req.cpu_policy,
                &mut req.hugepages,
                &mut req.vcpu_count,
                &mut req.mem_size_mib,
            )?;
            Some(x.request)
        }
        None => None,
    };
    let with_project: &[(&'static str, Ent)] = &[("project", pent.clone())];

    for key in req.data_disks.iter().chain(req.root_disk.iter()) {
        if let Ok(d) = call.manager().get_disk_for(&project, key).await {
            let (e, es) = disk_entities(&d.id, &d.project);
            call.require_action("useDisk", e, es, with_project)?;
        }
    }
    if let Some(username) = &req.credential {
        let (e, mut es) = credential_entities(&project, username);
        es.project(&project);
        call.require_action("useCredential", e, es, with_project)?;
    }
    if let Some(sa) = &req.service_account {
        check_service_account(call, &project, sa, with_project)?;
    }
    if !req.networks.is_empty() {
        call.require_action("attachNetwork", pent.clone(), pes.clone(), &[])?;
        for att in &req.networks {
            if let Ok(n) = call.manager().find_network(&project, &att.network) {
                call.require_use_network(&n, &project, pes.clone())?;
                if att.port_security == Some(false) {
                    require_port_security(call, pent.clone(), pes.clone(), &n)?;
                }
            }
        }
    }
    let pin = req.node.as_deref().map(|n| {
        call.manager()
            .nodes()
            .list()
            .unwrap_or_default()
            .into_iter()
            .find(|x| !x.status.phase.is_tombstone() && (x.meta.id == n || x.spec.name == n))
            .map_or_else(|| n.to_string(), |x| x.meta.id)
    });
    let device_nodes = device_nodes(call, &project, &req.vfio_devices, pin)?;
    let mut pool_requests = device_requests_of(&req.devices);
    resolve_tenant_pools(call, &project, &mut pool_requests)?;
    check_pools(call, &project, &pool_requests)?;
    if names_host_path(&req) {
        call.require_action("useHostPath", Ent::Host, EntitySet::new(), &[])?;
    }
    // Each image as this project names it, checked for it; the create
    // then uses what they resolved to (spec/36-image-service.md I2).
    for key in [&mut req.image, &mut req.firmware, &mut req.kernel]
        .into_iter()
        .flatten()
    {
        *key = crate::service::storage::image_for(call, key, &project)?.id;
    }
    if let Some(k) = &req.kernel {
        crate::service::storage::require_kernel_for(call, k, &project).await?;
    }
    // An image means a new root disk, on the default datastore.
    if req.image.is_some() {
        crate::service::storage::disk_datastore(call, None)?;
    }

    let seed = match req.cloud_init_seed.take() {
        Some(_) if req.cloud_init_path.is_some() => {
            return Err(ServiceError::new(
                StatusCode::BAD_REQUEST,
                "invalid_config",
                "give cloud_init_seed or cloud_init_path, not both",
            ));
        }
        Some(b) => Some(std::sync::Arc::new(
            crate::vm_folder::unpack_seed(b.to_vec())
                .map_err(|e| ServiceError::new(StatusCode::BAD_REQUEST, "invalid_config", e))?,
        )),
        None => None,
    };
    let wait = req.wait_secs;
    let hypervisor =
        hypervisor_of(req.hypervisor.as_known().unwrap_or_default()).unwrap_or_default();
    let sel = m::DiskSelection {
        firmware: req.firmware.clone(),
        kernel: req.kernel.clone(),
        image: req.image.clone(),
        root_disk_size_gib: req.root_disk_size_gib.map(u64::from),
        root_disk: req.root_disk.clone(),
        data_disks: req.data_disks.clone(),
    };
    let name = req.name.clone();
    let opts = VmOptions {
        power: power_of(req.power.as_known().unwrap_or_default()),
        restart_policy: restart_of(req.restart_policy.as_known().unwrap_or_default()),
        on_host_boot: boot_of(req.on_host_boot.as_known().unwrap_or_default()),
        stop_grace_secs: req.stop_grace_secs,
        node: req.node.clone(),
        device_nodes,
        fork: None,
        seed,
    };
    let config = VmConfig {
        gpus,
        vcpu_count: req.vcpu_count.min(u32::from(u8::MAX)) as u8,
        min_vcpus: req.min_vcpus.map(|v| v.min(u32::from(u8::MAX)) as u8),
        max_vcpus: req.max_vcpus.map(|v| v.min(u32::from(u8::MAX)) as u8),
        cpu_weight: req.cpu_weight,
        mem_size_mib: req.mem_size_mib,
        kernel_image_path: m::expand_tilde(req.kernel_image_path),
        initrd_path: req.initrd_path.map(m::expand_tilde),
        firmware_path: req.firmware_path.map(m::expand_tilde),
        cloud_init_path: req.cloud_init_path.map(m::expand_tilde),
        credential: req.credential,
        service_account: req.service_account,
        rootfs_path: m::expand_tilde(req.rootfs_path),
        // The manager fills in the default (spec/23-kernel-boot.md K7): a
        // kernel image's command line, else the default for the
        // architecture the VM runs on.
        kernel_args: req.kernel_args.unwrap_or_default(),
        hypervisor,
        vfio_devices: req.vfio_devices,
        networks: req.networks.iter().map(attachment_of).collect(),
        hugepages: req.hugepages,
        hugepage_size: req.hugepage_size,
        numa_policy: numa_of(req.numa_policy.as_known().unwrap_or_default()).unwrap_or_default(),
        cpu_policy: cpu_of(req.cpu_policy.as_known().unwrap_or_default()).unwrap_or_default(),
        devices: pool_requests,
        host_numa_node: None,
        host_numa: Vec::new(),
        vcpu_pins: Vec::new(),
        vfio_switch_groups: Vec::new(),
        firmware_image: None,
        kernel_image: None,
        generate_seed: req.generate_seed,
        metadata_helper: req.metadata_helper,
        guest_agent: req.guest_agent,
        kernel_from_disk: req.kernel_from_disk.unwrap_or(false),
        nic_bindings: Vec::new(),
        root_disk: None,
        data_disks: Vec::new(),
        owns_root_disk: false,
        root_disk_binding: None,
        firmware_vars_path: None,
        firmware_vars_template: None,
        vsock: None,
        data_disk_bindings: Vec::new(),
    };
    let quota = call.quota_mode(&project);
    let (vm, warnings, over) = call
        .manager()
        .create_vm_with(&project, name, config, sel, opts, quota, &call.actor())
        .await
        .map_err(manager_err)?;
    call.note_overruns(&over);
    call.set_target(format!("vm:{}", vm.id));
    respond(call, vm, wait, warnings).await
}

// ---- power ----------------------------------------------------------------

async fn set_power(
    call: &Call,
    id: &str,
    power: PowerState,
    grace: Option<u32>,
    wait: Option<u32>,
    if_match: Option<u64>,
) -> ServiceResult<VmReply> {
    let (vm, _, _) = visible_vm(call, id).await?;
    if power == PowerState::Running {
        call.require_admitted(&vm.project)?;
    }
    let quota = call.quota_mode(&vm.project);
    let (vm, over) = call
        .manager()
        .set_power(id, power, grace, quota, &call.actor(), if_match)
        .await
        .map_err(manager_err)?;
    call.note_overruns(&over);
    respond(call, vm, wait, Vec::new()).await
}

pub async fn start_vm(call: &Call, req: pb::StartVmRequest) -> ServiceResult<VmReply> {
    if let Some(node) = req.node.as_deref().filter(|n| !n.is_empty()) {
        return start_on(call, &req, node).await;
    }
    set_power(
        call,
        &req.id,
        PowerState::Running,
        None,
        req.wait_secs,
        req.expected_resource_version,
    )
    .await
}

/// `POST /vms/{id}/start?node=N` (spec/32-live-migration.md LM0): a VM
/// placed elsewhere is placed again on `node` first. Naming a node at all
/// is `placeVm`'s to allow, as `POST /vms/{id}/place` is, so a caller
/// without it learns nothing about the nodes.
async fn start_on(call: &Call, req: &pb::StartVmRequest, node: &str) -> ServiceResult<VmReply> {
    let (vm, e, es) = visible_vm(call, &req.id).await?;
    call.require_action("placeVm", e, es, &[])?;
    call.require_admitted(&vm.project)?;
    let quota = call.quota_mode(&vm.project);
    let (vm, over) = call
        .manager()
        .start_on(
            &vm.id,
            node,
            quota,
            &call.actor(),
            req.expected_resource_version,
        )
        .await
        .map_err(manager_err)?;
    call.note_overruns(&over);
    respond(call, vm, req.wait_secs, Vec::new()).await
}

/// `POST /vms/{id}/place` (spec/24-storage.md S10).
pub async fn place_vm(call: &Call, req: pb::PlaceVmRequest) -> ServiceResult<pb::PlaceVmResponse> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    let vm = call
        .manager()
        .place_vm(&vm.id, req.node.as_deref(), &call.actor())
        .await
        .map_err(manager_err)?;
    Ok(pb::PlaceVmResponse {
        vm: vm_pb(call, &vm).into(),
        ..Default::default()
    })
}

/// `POST /vms/{id}/migrate` (spec/32-live-migration.md §10): with `check`,
/// what may move where (§5), moving nothing; without, the migration's
/// start (§4), answered with the VM and its record, and with operations on,
/// the `migrate` operation that follows it (spec/34-operations.md D20). A
/// start for the migration running (the same node, or none) answers its
/// operation (D6); one to another node is `409 migrating`, with the
/// operation in `details.operation`.
pub async fn migrate_vm(
    call: &Call,
    req: pb::MigrateVmRequest,
) -> ServiceResult<pb::MigrateVmResponse> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    if !req.check {
        let started = call
            .manager()
            .start_migration(&vm.id, req.node.as_deref(), req.downtime_ms, &call.actor())
            .await
            .map_err(manager_err)?;
        let operation = started.operation.map(|(op, new)| {
            super::operation::started(call, &op, new);
            super::operation::op_pb(&op)
        });
        return Ok(pb::MigrateVmResponse {
            vm: vm_pb(call, &started.vm).into(),
            operation: operation.into(),
            ..Default::default()
        });
    }
    let check = call
        .manager()
        .migration_check(&vm.id, req.node.as_deref())
        .await
        .map_err(manager_err)?;
    Ok(pb::MigrateVmResponse {
        vm: vm_pb(call, &vm).into(),
        check: pb::MigrationCheck {
            reasons: check.vm,
            targets: check
                .targets
                .into_iter()
                .map(|t| pb::MigrationTarget {
                    node: t.node,
                    name: t.name,
                    reasons: t.reasons,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    })
}

/// `POST /vms/{id}/migrate/cancel` (spec/32-live-migration.md §4): the
/// cancel of a migration whose guest hasn't moved; after that, the VM as it
/// is, with the migration finishing. A migration followed by a running
/// operation is cancelled through it (spec/34-operations.md D21;
/// [`VmManager::cancel_migration`](crate::state::VmManager)), audited
/// under `migrateVm` as the caller, with `details.operation`, and answered
/// with the operation.
pub async fn cancel_migration(
    call: &Call,
    req: pb::CancelMigrationRequest,
) -> ServiceResult<pb::CancelMigrationResponse> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    let (vm, op) = call
        .manager()
        .cancel_migration(&vm.id, &call.actor())
        .await
        .map_err(manager_err)?;
    if let Some(op) = &op {
        call.detail("operation", serde_json::json!(op.meta.id));
        call.detail("operation_kind", serde_json::json!(op.spec.work.kind()));
    }
    Ok(pb::CancelMigrationResponse {
        vm: vm_pb(call, &vm).into(),
        operation: op.as_ref().map(super::operation::op_pb).into(),
        ..Default::default()
    })
}

pub async fn stop_vm(call: &Call, req: pb::StopVmRequest) -> ServiceResult<VmReply> {
    let grace = req
        .graceful_timeout_secs
        .map(|s| u64::from(s).min(MAX_WAIT_SECS) as u32);
    set_power(
        call,
        &req.id,
        PowerState::Stopped,
        grace,
        req.wait_secs,
        req.expected_resource_version,
    )
    .await
}

pub async fn pause_vm(call: &Call, req: pb::PauseVmRequest) -> ServiceResult<VmReply> {
    set_power(
        call,
        &req.id,
        PowerState::Paused,
        None,
        req.wait_secs,
        req.expected_resource_version,
    )
    .await
}

// ---- update ---------------------------------------------------------------

/// The fields `UpdateVm` changes, by their mask path.
pub const UPDATABLE: &[&str] = &[
    "name",
    "power",
    "restart_policy",
    "on_host_boot",
    "stop_grace_secs",
    "vcpu_count",
    "min_vcpus",
    "max_vcpus",
    "cpu_weight",
    "mem_size_mib",
    "kernel_args",
    "credential",
    "service_account",
    "hugepages",
    "hugepage_size",
    "numa_policy",
    "cpu_policy",
    "devices",
    "vfio_devices",
    "data_disks",
    "networks",
    "kernel",
    "kernel_from_disk",
];

/// `change` and `mask` as the manager's merge patch.
fn patch_of(change: &pb::VmChange, mask: &[String]) -> ServiceResult<VmPatch> {
    let mut p = VmPatch::default();
    let mut c = ConfigPatch::default();
    let mut config = false;
    for path in mask {
        match path.as_str() {
            "name" => p.name = Some(change.name.clone().unwrap_or_default()),
            "power" => p.power = power_of(change.power.as_known().unwrap_or_default()),
            "restart_policy" => {
                p.restart_policy = restart_of(change.restart_policy.as_known().unwrap_or_default())
            }
            "on_host_boot" => {
                p.on_host_boot = boot_of(change.on_host_boot.as_known().unwrap_or_default())
            }
            "stop_grace_secs" => p.stop_grace_secs = Some(change.stop_grace_secs),
            other => {
                config = true;
                match other {
                    "vcpu_count" => {
                        c.vcpu_count = Some(change.vcpu_count.min(u32::from(u8::MAX)) as u8)
                    }
                    "min_vcpus" => {
                        c.min_vcpus =
                            Some(change.min_vcpus.map(|v| v.min(u32::from(u8::MAX)) as u8))
                    }
                    "max_vcpus" => {
                        c.max_vcpus =
                            Some(change.max_vcpus.map(|v| v.min(u32::from(u8::MAX)) as u8))
                    }
                    "cpu_weight" => c.cpu_weight = Some(change.cpu_weight),
                    "mem_size_mib" => c.mem_size_mib = Some(change.mem_size_mib),
                    "kernel_args" => c.kernel_args = Some(change.kernel_args.clone()),
                    // Absent: the VM loses its credential.
                    "credential" => {
                        c.credential = Some(match &change.credential {
                            Some(u) => serde_json::Value::String(u.clone()),
                            None => serde_json::Value::Null,
                        })
                    }
                    // Absent: the VM loses its service account.
                    "service_account" => {
                        c.service_account = Some(match &change.service_account {
                            Some(t) => serde_json::Value::String(t.clone()),
                            None => serde_json::Value::Null,
                        })
                    }
                    "hugepages" => c.hugepages = Some(change.hugepages),
                    "numa_policy" => {
                        c.numa_policy = Some(
                            numa_of(change.numa_policy.as_known().unwrap_or_default())
                                .unwrap_or_default(),
                        )
                    }
                    "cpu_policy" => {
                        c.cpu_policy = Some(
                            cpu_of(change.cpu_policy.as_known().unwrap_or_default())
                                .unwrap_or_default(),
                        )
                    }
                    "devices" => c.devices = Some(device_requests_of(&change.devices)),
                    "hugepage_size" => {
                        c.hugepage_size = Some(match change.hugepage_size.as_str() {
                            "" => serde_json::Value::Null,
                            s => serde_json::Value::String(s.into()),
                        })
                    }
                    "vfio_devices" => c.vfio_devices = Some(change.vfio_devices.clone()),
                    "data_disks" => c.data_disks = Some(change.data_disks.clone()),
                    "networks" => {
                        c.networks = Some(change.networks.iter().map(attachment_of).collect())
                    }
                    "kernel_from_disk" => {
                        c.kernel_from_disk = Some(change.kernel_from_disk.unwrap_or(false))
                    }
                    "kernel" => {
                        c.kernel = Some(change.kernel.clone().ok_or_else(|| {
                            ServiceError::new(
                                StatusCode::BAD_REQUEST,
                                "invalid_config",
                                "kernel: give a kernel image".to_string(),
                            )
                        })?)
                    }
                    other => {
                        return Err(ServiceError::new(
                            StatusCode::BAD_REQUEST,
                            "invalid_config",
                            format!("can't change {other} (immutable, or no such field)"),
                        ));
                    }
                }
            }
        }
    }
    if config {
        p.config = Some(c);
    }
    Ok(p)
}

/// Giving a VM of `project` service account `sa` (29-workload-identity.md
/// W5): a live service account, and `useServiceAccount` on its project,
/// which base policy keeps in the VM's tenant.
fn check_service_account(
    call: &Call,
    project: &str,
    sa: &str,
    with_project: &[(&'static str, Ent)],
) -> ServiceResult<()> {
    let bad = |m: &str| ServiceError::new(StatusCode::BAD_REQUEST, "invalid_config", m.to_string());
    let now = crate::auth::store::now();
    let token = call
        .auth()
        .store
        .token_by_id(sa)
        .map_err(|e| {
            ServiceError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
        })?
        .map(|(_, t)| t)
        .filter(|t| t.expires_at > now)
        .ok_or_else(|| bad("no such service account"))?;
    let crate::auth::store::TokenKind::ServiceAccount {
        project: sa_project,
    } = &token.kind
    else {
        return Err(bad("that token isn't a service account"));
    };
    let mut es = project_entities(sa_project);
    es.project(project);
    call.require_action(
        "useServiceAccount",
        Ent::Project(sa_project.clone()),
        es,
        with_project,
    )?;
    Ok(())
}

/// A NIC's port security lifted or put back (spec/09-networking.md
/// decision 19, §9.1): `setPortSecurity` on the VM (`vm`: the project, at
/// create), and again on the network: on its project for a project
/// network, `setHostPortSecurity` for a host network. A project can't
/// lift the checks on a network another project owns.
fn require_port_security(
    call: &Call,
    vm: Ent,
    vm_es: EntitySet,
    n: &crate::network::Network,
) -> ServiceResult<()> {
    call.require_action("setPortSecurity", vm, vm_es, &[])?;
    let mut es = EntitySet::new();
    let e = crate::api::add_network(&mut es, n);
    match &n.project {
        Some(_) => call.require_action("setPortSecurity", e, es, &[])?,
        None => call.require_action("setHostPortSecurity", e, es, &[])?,
    }
    Ok(())
}

/// Authorized per changed field (§12.1): power → start/stop/pauseVm,
/// devices → attach/detachDevice + usePciDevice, data disks →
/// attach/detachDisk + useDisk, networks → attach/detachNetwork +
/// useNetwork, credential → updateVm + useCredential, anything else →
/// updateVm.
pub async fn update_vm(call: &Call, req: pb::UpdateVmRequest) -> ServiceResult<VmReply> {
    let mask: Vec<String> = req
        .update_mask
        .as_option()
        .map(|m| m.paths.clone())
        .unwrap_or_default();
    let change = req.change.as_option().cloned().unwrap_or_default();
    let mut patch = patch_of(&change, &mask)?;
    let vm = call.manager().get_vm(&req.id).await.map_err(manager_err)?;
    let mut new_device_nodes = None;
    call.set_project(&vm.project);
    call.set_target(format!("vm:{}", vm.id));
    let (e, es) = vm_entities(&vm);
    call.require_readable("readVm", e.clone(), es.clone(), "VM")?;
    let project = vm.project.clone();
    let with_project: &[(&'static str, Ent)] = &[("project", Ent::Project(project.clone()))];
    let mut update = false;
    if let Some(rs) = patch.config.as_mut().and_then(|c| c.devices.as_mut()) {
        resolve_tenant_pools(call, &project, rs)?;
    }
    if let Some(k) = patch.config.as_mut().and_then(|c| c.kernel.as_mut()) {
        *k = crate::service::storage::image_for(call, k, &project)?.id;
    }
    if let Some(p) = patch.power
        && p != vm.spec.power
    {
        let action = match p {
            PowerState::Running => "startVm",
            PowerState::Paused => "pauseVm",
            PowerState::Stopped => "stopVm",
        };
        call.require_action(action, e.clone(), es.clone(), &[])?;
        if p == PowerState::Running {
            call.require_admitted(&project)?;
        }
    }
    let renamed = patch.name.as_ref().filter(|n| **n != vm.name).cloned();
    update |= renamed.is_some();
    update |= patch
        .restart_policy
        .is_some_and(|r| r != vm.spec.restart_policy)
        || patch
            .on_host_boot
            .is_some_and(|h| h != vm.spec.on_host_boot)
        || patch
            .stop_grace_secs
            .is_some_and(|g| g != vm.spec.stop_grace_secs);
    if let Some(cp) = &patch.config {
        let cur = vm.config();
        update |= cp.vcpu_count.is_some_and(|v| v != cur.vcpu_count)
            || cp.min_vcpus.is_some_and(|v| v != cur.min_vcpus)
            || cp.max_vcpus.is_some_and(|v| v != cur.max_vcpus)
            || cp.cpu_weight.is_some_and(|v| v != cur.cpu_weight)
            || cp.mem_size_mib.is_some_and(|v| v != cur.mem_size_mib)
            || cp
                .kernel_args
                .as_ref()
                .is_some_and(|v| *v != cur.kernel_args)
            || cp.hugepages.is_some_and(|v| Some(v) != cur.hugepages)
            || cp
                .hugepage_size
                .as_ref()
                .is_some_and(|v| v.as_str() != cur.hugepage_size.as_deref())
            || cp.numa_policy.is_some_and(|v| v != cur.numa_policy)
            || cp.cpu_policy.is_some_and(|v| v != cur.cpu_policy);
        // A new kernel image (K6): the VM's own change, and the image's read.
        update |= cp
            .kernel_from_disk
            .is_some_and(|v| v != cur.kernel_from_disk);
        if let Some(k) = &cp.kernel {
            update = true;
            crate::service::storage::require_kernel_for(call, k, &project).await?;
        }
        if let Some(cred) = &cp.credential {
            update = true;
            if let Some(username) = cred.as_str() {
                let (ce, mut ces) = credential_entities(&project, username);
                ces.project(&project);
                call.require_action("useCredential", ce, ces, with_project)?;
            }
        }
        if let Some(sa) = &cp.service_account {
            update = true;
            if let Some(sa) = sa.as_str() {
                check_service_account(call, &project, sa, with_project)?;
            }
        }
        if let Some(rs) = &cp.devices
            && rs != &cur.devices
        {
            call.require_action("attachDevice", e.clone(), es.clone(), &[])?;
            check_pools(call, &project, rs)?;
        }
        if let Some(devs) = &cp.vfio_devices {
            if devs.iter().any(|d| !cur.vfio_devices.contains(d)) {
                call.require_action("attachDevice", e.clone(), es.clone(), &[])?;
            }
            new_device_nodes = Some(device_nodes(call, &project, devs, vm_node(&vm))?);
            if cur.vfio_devices.iter().any(|d| !devs.contains(d)) {
                call.require_action("detachDevice", e.clone(), es.clone(), &[])?;
            }
        }
        if let Some(keys) = &cp.data_disks {
            let mut ids = Vec::new();
            for key in keys {
                if let Ok(d) = call.manager().get_disk_for(&project, key).await {
                    if !cur.data_disks.contains(&d.id) {
                        call.require_action("attachDisk", e.clone(), es.clone(), &[])?;
                        let (de, des) = disk_entities(&d.id, &d.project);
                        call.require_action("useDisk", de, des, with_project)?;
                    }
                    ids.push(d.id);
                }
            }
            if cur.data_disks.iter().any(|d| !ids.contains(d)) {
                call.require_action("detachDisk", e.clone(), es.clone(), &[])?;
            }
        }
        if let Some(nets) = &cp.networks {
            // NICs name their network by id; a request may give a name.
            let new: Vec<(String, Option<crate::network::Network>)> = nets
                .iter()
                .map(
                    |a| match call.manager().find_network(&project, &a.network) {
                        Ok(n) => (n.id.clone(), Some(n)),
                        Err(_) => (a.network.clone(), None),
                    },
                )
                .collect();
            let added: Vec<_> = new
                .iter()
                .filter(|(id, _)| !cur.networks.iter().any(|b| &b.network == id))
                .collect();
            if !added.is_empty() {
                call.require_action("attachNetwork", e.clone(), es.clone(), &[])?;
                for n in added.into_iter().filter_map(|(_, n)| n.as_ref()) {
                    call.require_use_network(n, &project, project_entities(&project))?;
                }
            }
            if cur
                .networks
                .iter()
                .any(|b| !new.iter().any(|(id, _)| id == &b.network))
            {
                call.require_action("detachNetwork", e.clone(), es.clone(), &[])?;
            }
            // A NIC whose port security differs from what the VM has (a
            // new NIC: from the default, on): `setPortSecurity`. A NIC is
            // the same one by network and MAC.
            for (a, (id, n)) in nets.iter().zip(&new) {
                let had = cur
                    .networks
                    .iter()
                    .find(|b| {
                        &b.network == id
                            && a.mac.is_some()
                            && b.mac.as_deref().map(str::to_ascii_lowercase)
                                == a.mac.as_deref().map(str::to_ascii_lowercase)
                    })
                    .is_none_or(|b| b.port_security);
                if a.port_security != had
                    && let Some(n) = n
                {
                    require_port_security(call, e.clone(), es.clone(), n)?;
                }
            }
        }
    }
    if update {
        call.require_action("updateVm", e.clone(), es.clone(), &[])?;
    }
    patch.device_nodes = new_device_nodes;
    let root_disk = |vm: &Vm| {
        let c = vm.config();
        c.root_disk
            .as_ref()
            .filter(|_| c.owns_root_disk)
            .and_then(|id| call.manager().images.get_disk(id).ok())
            .map(|d| d.name)
    };
    let old_root_disk = renamed.as_ref().and_then(|_| root_disk(&vm));
    let old_name = vm.name.clone();
    let quota = call.quota_mode(&project);
    let (vm, over) = call
        .manager()
        .patch_vm(
            &req.id,
            patch,
            quota,
            &call.actor(),
            req.expected_resource_version,
        )
        .await
        .map_err(manager_err)?;
    call.note_overruns(&over);
    if renamed.is_some() {
        call.detail(
            "name",
            serde_json::json!({ "from": old_name, "to": vm.name }),
        );
        if let (Some(from), Some(to)) = (old_root_disk, root_disk(&vm))
            && from != to
        {
            call.detail("root_disk", serde_json::json!({ "from": from, "to": to }));
        }
    }
    respond(call, vm, req.wait_secs, Vec::new()).await
}

// ---- delete ---------------------------------------------------------------

/// `None` once the VM is gone: at once (nothing ran), or with `wait` when
/// the controller finished in time.
pub async fn delete_vm(call: &Call, req: pb::DeleteVmRequest) -> ServiceResult<Option<pb::Vm>> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    let m = call.manager();
    // Its checkpoints' snapshots are of its volumes (spec/33 D21).
    let held = crate::sandbox::checkpoint::of_vm(&m.database(), &vm.id).map_err(|e| {
        ServiceError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
    })?;
    if !held.is_empty() {
        return Err(ServiceError::new(
            StatusCode::CONFLICT,
            "conflict",
            format!(
                "VM {} has checkpoints: {}; delete them first",
                vm.name,
                held.iter()
                    .map(|c| c.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    let keep_disk = req.keep_disk.unwrap_or(false);
    let purge_disks = req.purge_disks.unwrap_or(false);
    if purge_disks {
        // Asked of each disk it would purge, before anything is recorded.
        let c = vm.config();
        for id in c.root_disk.iter().chain(c.data_disks.iter()) {
            let Ok(d) = m.images().get_disk(id) else {
                continue;
            };
            let fork_clone = vm.spec.fork_of.is_some()
                && d.owner.as_deref() == Some(vm.id.as_str())
                && matches!(d.origin, crate::images::DiskOrigin::Fork { .. });
            let root = !keep_disk && c.owns_root_disk && c.root_disk.as_ref() == Some(id);
            if fork_clone || root {
                super::storage::require_purge(call, &d.id, &d.project)?;
            }
        }
    }
    if m.delete_vm_purging(&req.id, keep_disk, purge_disks, &call.actor())
        .await
        .map_err(manager_err)?
    {
        return Ok(None);
    }
    let Some(secs) = req.wait_secs else {
        return Ok(m.get_vm(&req.id).await.ok().map(|vm| vm_pb(call, &vm)));
    };
    let generation = m.get_vm(&req.id).await.map(|v| v.generation).unwrap_or(0);
    let secs = u64::from(secs).min(MAX_WAIT_SECS);
    Ok(
        match m
            .wait_converged(&req.id, generation, Duration::from_secs(secs))
            .await
        {
            Waited::Gone | Waited::TimedOut(None) => None,
            Waited::Decided(vm) | Waited::TimedOut(Some(vm)) => Some(vm_pb(call, &vm)),
        },
    )
}

/// `POST /vms/{id}/nics/{index}/up` (spec/33-agent-sandboxes.md D14): a
/// NIC held down, brought up.
pub async fn bring_nic_up(
    call: &Call,
    req: pb::BringNicUpRequest,
) -> ServiceResult<pb::BringNicUpResponse> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    let vm = call
        .manager()
        .bring_nic_up(&vm.id, req.index as usize)
        .await
        .map_err(manager_err)?;
    Ok(pb::BringNicUpResponse {
        vm: vm_pb(call, &vm).into(),
        ..Default::default()
    })
}

// ---- checkpoints (spec/33-agent-sandboxes.md SB1) -------------------------

fn checkpoint_pb(
    call: &Call,
    c: &crate::sandbox::checkpoint::Checkpoint,
    vm_name: &str,
) -> pb::Checkpoint {
    use crate::sandbox::checkpoint::CheckpointPhase as P;
    let phase = match c.phase {
        P::Pending => pb::CheckpointPhase::CHECKPOINT_PHASE_PENDING,
        P::Taking => pb::CheckpointPhase::CHECKPOINT_PHASE_TAKING,
        P::Ready => pb::CheckpointPhase::CHECKPOINT_PHASE_READY,
        P::Failed => pb::CheckpointPhase::CHECKPOINT_PHASE_FAILED,
    };
    pb::Checkpoint {
        id: c.id.clone(),
        vm: c.vm.clone(),
        vm_name: vm_name.to_string(),
        node: c.node.clone(),
        node_name: call
            .manager()
            .nodes()
            .get(&c.node)
            .ok()
            .flatten()
            .map(|n| n.spec.name)
            .unwrap_or_default(),
        phase: phase.into(),
        message: c.message.clone().unwrap_or_default(),
        stall_ms: c.stall_ms.unwrap_or_default(),
        disks: c
            .disks
            .iter()
            .map(|d| pb::CheckpointDisk {
                disk: d.disk.clone(),
                volume: d.volume.clone(),
                epoch: d.epoch,
                ..Default::default()
            })
            .collect(),
        created_at: ts_opt(c.created_at).into(),
        taken_at: c.taken_at.and_then(ts_opt).into(),
        deleting: c.deletion_requested_at.is_some(),
        consistency: c
            .consistency
            .map(|k| k.as_str().to_string())
            .unwrap_or_default(),
        token_ttl: c.token_ttl.unwrap_or_default(),
        ..Default::default()
    }
}

fn store_err(e: impl std::fmt::Display) -> ServiceError {
    ServiceError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
}

/// A checkpoint the caller may see, with its VM: authorized on the VM
/// (D20), the call's own action included.
async fn visible_checkpoint(
    call: &Call,
    id: &str,
) -> ServiceResult<(crate::sandbox::checkpoint::Checkpoint, Vm)> {
    let not_found =
        || ServiceError::new(StatusCode::NOT_FOUND, "not_found", "checkpoint not found");
    let c = crate::sandbox::checkpoint::find(&call.manager().database(), id)
        .map_err(store_err)?
        .ok_or_else(not_found)?;
    // Not to see its VM is not to see it; may see but not act stays a 403.
    let (vm, _, _) = visible_vm(call, &c.vm).await.map_err(|e| {
        if e.status == StatusCode::NOT_FOUND {
            not_found()
        } else {
            e
        }
    })?;
    call.set_target(format!("checkpoint:{}", c.id));
    Ok((c, vm))
}

/// `POST /vms/{id}/checkpoints`: the checkpoint, pending; the VM's node
/// takes it (§5.1).
pub async fn create_checkpoint(
    call: &Call,
    req: pb::CreateCheckpointRequest,
) -> ServiceResult<pb::CreateCheckpointResponse> {
    use crate::directory::workload::{FORK_MIN_TTL_SECS, MAX_TTL_SECS};
    use crate::sandbox::checkpoint;
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    let m = call.manager();
    let conflict = |why: String| ServiceError::new(StatusCode::CONFLICT, "conflict", why);
    if !m.checkpoints_supported() {
        return Err(conflict(format!(
            "not every server of the cluster supports checkpoints yet (feature level {})",
            checkpoint::CHECKPOINT_FEATURE_LEVEL
        )));
    }
    let token_ttl = match req.token_ttl {
        0 => None,
        t if (FORK_MIN_TTL_SECS..=MAX_TTL_SECS).contains(&t) => Some(t),
        t => {
            return Err(ServiceError::new(
                StatusCode::BAD_REQUEST,
                "invalid",
                format!("token_ttl {t} s is outside {FORK_MIN_TTL_SECS}..={MAX_TTL_SECS}"),
            ));
        }
    };
    m.checkpoint_refusal(&vm).map_err(conflict)?;
    let node = vm
        .status
        .placement
        .as_ref()
        .map(|p| p.node.clone())
        .unwrap_or_else(|| m.local_node_id());
    let mut c = checkpoint::Checkpoint::new(
        uuid::Uuid::new_v4().to_string(),
        vm.id.clone(),
        vm.project.clone(),
        node,
        crate::tenancy::now(),
    );
    c.token_ttl = token_ttl;
    checkpoint::create(&m.database(), &c).map_err(store_err)?;
    call.set_target(format!("checkpoint:{}", c.id));
    call.audit_always();
    Ok(pb::CreateCheckpointResponse {
        checkpoint: checkpoint_pb(call, &c, &vm.name).into(),
        ..Default::default()
    })
}

pub async fn list_checkpoints(
    call: &Call,
    req: pb::ListCheckpointsRequest,
) -> ServiceResult<pb::ListCheckpointsResponse> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    let all =
        crate::sandbox::checkpoint::of_vm(&call.manager().database(), &vm.id).map_err(store_err)?;
    Ok(pb::ListCheckpointsResponse {
        checkpoints: all
            .iter()
            .map(|c| checkpoint_pb(call, c, &vm.name))
            .collect(),
        ..Default::default()
    })
}

pub async fn get_checkpoint(
    call: &Call,
    req: pb::GetCheckpointRequest,
) -> ServiceResult<pb::GetCheckpointResponse> {
    let (c, vm) = visible_checkpoint(call, &req.id).await?;
    Ok(pb::GetCheckpointResponse {
        checkpoint: checkpoint_pb(call, &c, &vm.name).into(),
        ..Default::default()
    })
}

/// `DELETE /checkpoints/{id}`: asks its node to remove it (its files, its
/// hyperstor snapshots, then the record).
pub async fn delete_checkpoint(
    call: &Call,
    req: pb::DeleteCheckpointRequest,
) -> ServiceResult<pb::DeleteCheckpointResponse> {
    let (c, vm) = visible_checkpoint(call, &req.id).await?;
    // Its forks' disks are clones of its snapshots (D21).
    let forks = call.manager().forks_of(&c.id).await;
    if !forks.is_empty() {
        return Err(ServiceError::new(
            StatusCode::CONFLICT,
            "conflict",
            format!(
                "checkpoint {} has forks; delete them first: {}",
                c.id,
                forks.join(", ")
            ),
        ));
    }
    let asked = crate::sandbox::checkpoint::request_delete(
        &call.manager().database(),
        &c.id,
        crate::tenancy::now(),
    )
    .map_err(store_err)?
    .unwrap_or(c);
    call.audit_always();
    Ok(pb::DeleteCheckpointResponse {
        checkpoint: checkpoint_pb(call, &asked, &vm.name).into(),
        ..Default::default()
    })
}

/// `POST /checkpoints/{id}/forks` (spec/33-agent-sandboxes.md §5.4):
/// the new VMs, each restored from the checkpoint on its first launch.
pub async fn create_forks(
    call: &Call,
    req: pb::CreateForksRequest,
) -> ServiceResult<pb::CreateForksResponse> {
    use crate::controller::checkpoint::{FORKS_PER_FAMILY, ForkError};
    let (c, vm) = visible_checkpoint(call, &req.id).await?;
    let count = req.count as usize;
    if !(1..=FORKS_PER_FAMILY).contains(&count) {
        return Err(ServiceError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid",
            format!("count must be 1 to {FORKS_PER_FAMILY}"),
        ));
    }
    call.require_admitted(&vm.project)?;
    let quota = call.quota_mode(&vm.project);
    let (vms, over) = call
        .manager()
        .create_forks(&c, count, quota, &call.actor())
        .await
        .map_err(|e| match e {
            ForkError::Refused(why) => ServiceError::new(StatusCode::CONFLICT, "conflict", why),
            ForkError::Manager(e) => manager_err(e),
        })?;
    call.note_overruns(&over);
    call.audit_always();
    Ok(pb::CreateForksResponse {
        vms: vms.iter().map(|v| vm_pb(call, v)).collect(),
        ..Default::default()
    })
}

// ---- console --------------------------------------------------------------

pub async fn console_info(
    call: &Call,
    req: pb::GetConsoleInfoRequest,
) -> ServiceResult<pb::GetConsoleInfoResponse> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    Ok(pb::GetConsoleInfoResponse {
        // While an instance exists, including after the guest exited and
        // before the shim is released.
        available: Some(vm.status.instance.is_some()),
        websocket: format!("/vms/{}/console/ws", vm.id),
        vm_id: vm.id,
        ..Default::default()
    })
}

pub async fn console_ticket(
    call: &Call,
    req: pb::CreateConsoleTicketRequest,
) -> ServiceResult<pb::CreateConsoleTicketResponse> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    Ok(pb::CreateConsoleTicketResponse {
        ticket: call.auth().issue_ticket(&call.p, &vm.id),
        expires_in: crate::auth::TICKET_SECS as u32,
        ..Default::default()
    })
}

/// The VM's captured console output (it can hold anything the guest
/// printed, so it needs `vm.console` like the live console): the last
/// `tail_bytes` (at most 1 MiB), from the node the VM runs on.
pub async fn console_log(
    call: &Call,
    req: pb::GetConsoleLogRequest,
) -> ServiceResult<pb::GetConsoleLogResponse> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    const CAP: u64 = 1 << 20;
    let tail = req.tail_bytes.unwrap_or(CAP).min(CAP);
    let previous = req.previous.unwrap_or(false);
    if let Some(addr) = call.manager().remote_node_addr(&vm) {
        let Some(cluster) = call.manager().cluster() else {
            return Err(ServiceError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "no cluster",
            ));
        };
        let path = format!(
            "/cluster/v1/vms/{}/console-log?tail_bytes={}&previous={}",
            vm.id, tail, previous
        );
        let r = cluster
            .client
            .request(
                &addr,
                axum::http::Method::GET,
                &path,
                &[],
                bytes::Bytes::new(),
            )
            .await
            .map_err(|e| {
                ServiceError::new(StatusCode::BAD_GATEWAY, "node_unreachable", e.to_string())
            })?;
        return if r.status.is_success() {
            Ok(pb::GetConsoleLogResponse {
                data: r.body.to_vec(),
                ..Default::default()
            })
        } else {
            Err(ServiceError::new(r.status, "not_found", "no console log"))
        };
    }
    let paths = vm.paths();
    let path = if previous {
        paths.previous_log()
    } else {
        paths.log
    };
    let bytes = read_log_tail(path, tail, previous).await.map_err(|e| {
        ServiceError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("console log: {}", e),
        )
    })?;
    match bytes {
        Some(data) => Ok(pb::GetConsoleLogResponse {
            data,
            ..Default::default()
        }),
        None => Err(ServiceError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "no rotated console log",
        )),
    }
}

// ---- devices and disks ----------------------------------------------------

/// The node a VM is on, else the one it is pinned to.
fn vm_node(vm: &Vm) -> Option<String> {
    vm.status
        .placement
        .as_ref()
        .map(|p| p.node.clone())
        .or_else(|| vm.spec.node.clone())
}

/// Where the project may use every one of `devices` (spec/22-host-topology.md
/// §8.5): of the nodes that report them all (`fixed`: the node the VM is
/// on or pinned to; a standalone host: itself), those where `usePciDevice`
/// allows each. `None` when that is all of them, so the scheduler needs no
/// constraint; refused when none. A device no node reports is checked on
/// this node, as before: the scheduler then finds no node for it.
fn device_nodes(
    call: &Call,
    project: &str,
    devices: &[String],
    fixed: Option<String>,
) -> ServiceResult<Option<Vec<String>>> {
    if devices.is_empty() {
        return Ok(None);
    }
    let bdfs = devices
        .iter()
        .map(|d| device_bdf(d))
        .collect::<Result<Vec<_>, _>>()?;
    let m = call.manager();
    let local = m.local_node_id();
    let candidates = match fixed {
        Some(n) => vec![n],
        None if m.cluster().is_none() => vec![local.clone()],
        None => {
            let found: Vec<String> = m
                .nodes()
                .list()
                .unwrap_or_default()
                .into_iter()
                .filter(|n| !n.status.phase.is_tombstone())
                .filter(|n| {
                    bdfs.iter().all(|b| {
                        n.status
                            .pci_devices
                            .iter()
                            .any(|p| p.eq_ignore_ascii_case(b))
                    })
                })
                .map(|n| n.meta.id)
                .collect();
            if found.is_empty() { vec![local] } else { found }
        }
    };
    let with_project: &[(&'static str, Ent)] = &[("project", Ent::Project(project.to_string()))];
    let allows = |node: &str, bdf: &str| {
        let (e, mut es) = pci_entities(call, node, bdf);
        es.project(project);
        call.allowed_action("usePciDevice", e, es, with_project)
    };
    match granted_nodes(&candidates, &bdfs, allows) {
        Ok(nodes) => Ok(nodes),
        Err(first) => {
            // The first node's refusal, for its message.
            for b in &bdfs {
                let (e, mut es) = pci_entities(call, &first, b);
                es.project(project);
                call.require_action("usePciDevice", e, es, with_project)?;
            }
            Ok(None)
        }
    }
}

/// Of `candidates`, the nodes where `allows` every device: `None` when
/// that is all of them; `Err` with the first candidate when it is none.
fn granted_nodes(
    candidates: &[String],
    bdfs: &[String],
    allows: impl Fn(&str, &str) -> bool,
) -> Result<Option<Vec<String>>, String> {
    let allowed: Vec<String> = candidates
        .iter()
        .filter(|n| bdfs.iter().all(|b| allows(n, b)))
        .cloned()
        .collect();
    if allowed.is_empty() {
        return Err(candidates.first().cloned().unwrap_or_default());
    }
    Ok((allowed.len() < candidates.len()).then_some(allowed))
}

pub async fn attach_device(call: &Call, req: pb::AttachDeviceRequest) -> ServiceResult<VmReply> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    let mut devs = vm.config().vfio_devices.clone();
    devs.push(req.device_path.clone());
    let nodes = device_nodes(call, &vm.project, &devs, vm_node(&vm))?;
    let vm = call
        .manager()
        .attach_device(&req.id, req.device_path, nodes)
        .await
        .map_err(manager_err)?;
    respond(call, vm, req.wait_secs, Vec::new()).await
}

pub async fn detach_device(call: &Call, req: pb::DetachDeviceRequest) -> ServiceResult<VmReply> {
    visible_vm(call, &req.id).await?;
    let vm = call
        .manager()
        .detach_device(&req.id, &req.device_path)
        .await
        .map_err(manager_err)?;
    respond(call, vm, req.wait_secs, Vec::new()).await
}

pub async fn attach_disk(call: &Call, req: pb::AttachDiskRequest) -> ServiceResult<VmReply> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    let d = call
        .manager()
        .get_disk_for(&vm.project, &req.disk)
        .await
        .map_err(manager_err)?;
    let (e, es) = disk_entities(&d.id, &d.project);
    call.require_action(
        "useDisk",
        e,
        es,
        &[("project", Ent::Project(vm.project.clone()))],
    )?;
    let vm = call
        .manager()
        .attach_disk(&req.id, &req.disk)
        .await
        .map_err(manager_err)?;
    respond(call, vm, req.wait_secs, Vec::new()).await
}

pub async fn detach_disk(call: &Call, req: pb::DetachDiskRequest) -> ServiceResult<VmReply> {
    visible_vm(call, &req.id).await?;
    let vm = call
        .manager()
        .detach_disk(&req.id, &req.disk)
        .await
        .map_err(manager_err)?;
    respond(call, vm, req.wait_secs, Vec::new()).await
}

pub async fn attach_network(call: &Call, req: pb::AttachNetworkRequest) -> ServiceResult<VmReply> {
    let (vm, _, _) = visible_vm(call, &req.id).await?;
    let n = call
        .manager()
        .find_network(&vm.project, &req.network)
        .map_err(manager_err)?;
    call.require_use_network(&n, &vm.project, project_entities(&vm.project))?;
    if req.port_security == Some(false) {
        let (ve, ves) = vm_entities(&vm);
        require_port_security(call, ve, ves, &n)?;
    }
    let att = m::NetworkAttachment {
        network: n.id,
        mac: req.mac,
        queue_pairs: req.queue_pairs.map(|q| q.min(u32::from(u8::MAX)) as u8),
        port_security: req.port_security.unwrap_or(true),
        allowed_addresses: req.allowed_addresses,
        down: false,
    };
    let vm = call
        .manager()
        .attach_network(&req.id, att)
        .await
        .map_err(manager_err)?;
    respond(call, vm, req.wait_secs, Vec::new()).await
}

pub async fn detach_network(call: &Call, req: pb::DetachNetworkRequest) -> ServiceResult<VmReply> {
    visible_vm(call, &req.id).await?;
    let vm = call
        .manager()
        .detach_network(&req.id, &req.network, req.mac.as_deref())
        .await
        .map_err(manager_err)?;
    respond(call, vm, req.wait_secs, Vec::new()).await
}

// ---- the live console (the WebSocket and `Console`) ---------------------------

/// Where a VM's console is: its shim's socket here, or its node.
pub enum ConsoleTarget {
    Local(String),
    /// On another node: relayed over `/cluster/v1/vms/{id}/console` (§8.4).
    Remote {
        addr: crate::cluster::net::Target,
        vm: String,
    },
}

/// The console's byte stream, whichever way it is reached.
pub trait ConsoleIo: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> ConsoleIo for T {}

/// The console of VM `id` if the caller may open it: they may read the VM
/// (else not found), and a browser session (PAM, OIDC) needs a fresh
/// single-use `ticket` (spec/11-security.md §5.6). Tokens and the API socket
/// don't.
pub async fn console_target(
    call: &Call,
    id: &str,
    ticket: Option<&str>,
) -> ServiceResult<ConsoleTarget> {
    let vm = call.manager().get_vm(id).await.map_err(manager_err)?;
    call.set_project(&vm.project);
    call.set_target(format!("vm:{}", vm.id));
    let (e, es) = vm_entities(&vm);
    call.require_visible("readVm", e, es, "VM")?;
    use crate::auth::Method;
    let browser = matches!(call.p.method, Method::Pam | Method::Oidc | Method::Passkey);
    let redeemed = match ticket {
        Some(t) if browser => redeem_ticket(call, &vm.id, t).await?,
        _ => false,
    };
    if browser && !redeemed {
        return Err(ServiceError::new(
            StatusCode::FORBIDDEN,
            "ticket_required",
            "open the console with a fresh ticket",
        ));
    }
    Ok(match call.manager().remote_node_addr(&vm) {
        Some(addr) => ConsoleTarget::Remote { addr, vm: vm.id },
        None => ConsoleTarget::Local(vm.paths().console_socket),
    })
}

/// Use up a console ticket. A cluster's tickets are the leader's, which
/// issued it wherever the browser asked (spec/11-security.md decision 21);
/// on any other server the leader redeems it.
async fn redeem_ticket(call: &Call, vm: &str, ticket: &str) -> ServiceResult<bool> {
    match call.manager().cluster() {
        Some(c) if c.node.is_some() && !c.is_leader() => c
            .redeem_console_ticket(&call.p.cedar(), vm, ticket)
            .await
            .map_err(|e| {
                ServiceError::new(StatusCode::SERVICE_UNAVAILABLE, "cluster_unavailable", e)
            }),
        _ => Ok(call.auth().redeem_ticket(&call.p, vm, ticket)),
    }
}

/// Connect to the console a target names.
pub async fn console_connect(
    m: &crate::state::VmManager,
    target: ConsoleTarget,
) -> Result<Box<dyn ConsoleIo>, String> {
    match target {
        ConsoleTarget::Local(path) => tokio::net::UnixStream::connect(&path)
            .await
            .map(|s| Box::new(s) as Box<dyn ConsoleIo>)
            .map_err(|e| format!("Failed to connect to the VM console: {e}")),
        ConsoleTarget::Remote { addr, vm } => {
            let cluster = m.cluster().ok_or("no cluster")?;
            cluster
                .client
                .upgrade(&addr, &format!("/cluster/v1/vms/{vm}/console"))
                .await
                .map(|s| Box::new(s) as Box<dyn ConsoleIo>)
                .map_err(|e| format!("the VM's node can't be reached: {e}"))
        }
    }
}

/// `POST /vms/{id}/extract-kernel` (spec/23-kernel-boot.md §10.5): the VM's
/// own change (`updateVm`), extracting the kernel on its root disk as a
/// kernel image it owns.
pub async fn extract_vm_kernel(
    call: &Call,
    req: glidex_api::proto::glidex::storage::v1::ExtractVmKernelRequest,
) -> ServiceResult<glidex_api::proto::glidex::storage::v1::ExtractVmKernelResponse> {
    let (vm, e, es) = visible_vm(call, &req.id).await?;
    call.require_action("updateVm", e, es, &[])?;
    let m = call.manager();
    let img = m.extract_vm_kernel(&vm.id).await.map_err(manager_err)?;
    let r = m.images.image_response(&img, false);
    Ok(
        glidex_api::proto::glidex::storage::v1::ExtractVmKernelResponse {
            image: crate::service::storage::image_pb(&r).into(),
            ..Default::default()
        },
    )
}

#[cfg(test)]
mod device_node_tests {
    use super::granted_nodes;

    #[test]
    fn a_grant_on_some_nodes_constrains_the_vm_to_them() {
        let nodes: Vec<String> = ["n1", "n2", "n3"].map(String::from).to_vec();
        let gpus: Vec<String> = ["0000:41:00.0", "0000:42:00.0"].map(String::from).to_vec();
        // Granted everywhere: no constraint.
        assert_eq!(granted_nodes(&nodes, &gpus, |_, _| true), Ok(None));
        // Both devices on n2, one of them on n3: n2 only.
        let on = |n: &str, b: &str| n == "n2" || (n == "n3" && b == "0000:41:00.0");
        assert_eq!(
            granted_nodes(&nodes, &gpus, on),
            Ok(Some(vec!["n2".into()]))
        );
        // Nowhere: refused, with the first node's reason.
        assert_eq!(granted_nodes(&nodes, &gpus, |_, _| false), Err("n1".into()));
    }
}
