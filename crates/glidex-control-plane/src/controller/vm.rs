//! The VM controller (spec/12-reconciliation.md §9.1).
//!
//! Each round observes the VM's instance (liveness §8.7, `instance.json`,
//! the hypervisor), records what it saw, and takes the next step toward
//! the spec: finish an exit, finish a deletion, stop, launch, or correct
//! drift. Every step is idempotent and safe to repeat after a crash.

use crate::cloud_init;
use crate::controller::queue::{Key, backoff};
use crate::hypervisor::{HypervisorError, HypervisorType, driver, vfio_device_id};
use crate::images::ImageError;
use crate::instance::{Liveness, Seen, liveness};
use crate::models::{
    Condition, ExitCause, ExitRecord, InstanceRef, MigrationPhase, NicBinding, NicStatus,
    PowerState, RestartPolicy, Tristate, Vm, VmConfig, VmPhase, VmSpec, VmStatus,
};
use crate::network::NetError;
use crate::state::{VmManager, VmManagerError, power_name};
use crate::store::{Commit, Event, EventKind, event_key};
use glidex_hv_client::GuestState;
use glidex_netd::proto::{AttachResult, Op};
use glidex_ovs::vm_port::VmPortSpec;
use glidex_vm_shim::LaunchFile;
use glidex_vm_shim::client::ShimClient;
use glidex_vm_shim::state::{InstanceFile, Phase};
use std::time::Duration;

/// What a launch binds on this node: the root disk (with its record), the
/// data disks, the firmware image's file, and the kernel image's files
/// (kernel, initramfs).
type LaunchBindings = (
    Option<(crate::models::VolumeBinding, crate::images::Disk)>,
    Vec<crate::models::VolumeBinding>,
    Option<String>,
    Option<(String, Option<String>)>,
);

/// Finalizers of a VM (§6.3), in the order they are worked off.
pub const FINALIZER_INSTANCE: &str = "vm.instance";
pub const FINALIZER_PORTS: &str = "vm.ports";
pub const FINALIZER_DISKS: &str = "vm.disks";
pub const FINALIZER_OWNED_DISK: &str = "vm.owned-disk";
pub const FINALIZER_RUNTIME: &str = "vm.runtime";
/// Not in [`FINALIZERS`]: added when the deletion asks for the VM's own
/// disks to be purged from their driver's trash (spec/24-storage.md S46).
pub const FINALIZER_PURGE_OWNED_DISKS: &str = "vm.purge-owned-disks";
pub const FINALIZERS: &[&str] = &[
    FINALIZER_INSTANCE,
    FINALIZER_PORTS,
    FINALIZER_DISKS,
    FINALIZER_OWNED_DISK,
    FINALIZER_RUNTIME,
];

/// After this long running, a crash restart counts as the first again.
const STABLE_SECS: u64 = 600;
/// Crash restarts: 10 s × 2ⁿ, capped at 300 s (§7.5).
const CRASH_BACKOFF_BASE: u64 = 10;
const CRASH_BACKOFF_MAX: u64 = 300;
/// Slack after a stop's grace before the controller escalates (§9.1).
const STOP_SLACK_SECS: u64 = 15;
/// How long after a launch a Pylon VM missing from pylond counts as
/// unmanaged (spec/30-pylon.md P16).
const PYLON_REGISTER_SECS: u64 = 10;

/// Set (or update) a condition; `last_transition_at` moves only when its
/// status changes.
pub(crate) fn set_cond(
    conds: &mut Vec<Condition>,
    kind: &str,
    status: Tristate,
    reason: &str,
    message: impl Into<String>,
) {
    let message = message.into();
    let now = crate::tenancy::now();
    match conds.iter_mut().find(|c| c.kind == kind) {
        Some(c) => {
            if c.status != status {
                c.last_transition_at = now;
            }
            c.status = status;
            c.reason = reason.to_string();
            c.message = message;
        }
        None => conds.push(Condition {
            kind: kind.to_string(),
            status,
            reason: reason.to_string(),
            message,
            last_transition_at: now,
        }),
    }
}

pub(crate) fn clear_cond(conds: &mut Vec<Condition>, kind: &str) {
    conds.retain(|c| c.kind != kind);
}

/// How long the shim waits for a hypervisor's socket (spec/12-reconciliation.md
/// D22): `base`, plus, with passthrough devices, 1 s per GiB of guest memory
/// and 1 s per 2 GiB of the devices' memory BARs, up to 15 minutes. Before its
/// API answers, Cloud Hypervisor maps the VM's memory into the IOMMU once and
/// each device's BARs after it, 4 KiB at a time on a 6.8 host: on prism2, 4 GiB
/// took 3.6 s and an A100's 64 GiB BAR 27 s.
fn ready_timeout_secs(base: u64, mem_size_mib: u32, bar_mib: &[u64]) -> u64 {
    const MAX: u64 = 15 * 60;
    if bar_mib.is_empty() {
        return base;
    }
    let mem = u64::from(mem_size_mib).div_ceil(1024);
    let bars = bar_mib.iter().sum::<u64>().div_ceil(2048);
    (base + mem + bars).min(MAX.max(base))
}

/// The MiB of memory BARs 0–5 in a device's sysfs `resource` file (one
/// `start end flags` line per resource; the ROM and SR-IOV BARs follow).
fn mem_bar_mib(resource: &str) -> u64 {
    const IORESOURCE_MEM: u64 = 0x200;
    let hex = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0);
    let bytes: u64 = resource
        .lines()
        .take(6)
        .filter_map(|l| {
            let mut f = l.split_whitespace().map(hex);
            let (start, end, flags) = (f.next()?, f.next()?, f.next()?);
            (end > start && flags & IORESOURCE_MEM != 0).then(|| end - start + 1)
        })
        .sum();
    bytes.div_ceil(1 << 20)
}

fn crash_delay(restarts: u32) -> u64 {
    let n = restarts.saturating_sub(1).min(16);
    (CRASH_BACKOFF_BASE << n).min(CRASH_BACKOFF_MAX)
}

/// The spec fields that need a new launch to take effect (§7.3).
fn launch_relevant(spec: &VmSpec) -> serde_json::Value {
    let c = &spec.config;
    let is_elastic = c.is_elastic();
    let is_pylon = c.hypervisor == HypervisorType::Pylon;
    let vcpu_count_repr = if is_elastic || is_pylon {
        serde_json::Value::Null
    } else {
        serde_json::json!(c.vcpu_count)
    };
    let (min_vcpus_repr, max_vcpus_repr) = if is_pylon {
        (serde_json::Value::Null, serde_json::Value::Null)
    } else {
        (
            serde_json::json!(c.min_vcpus),
            serde_json::json!(c.max_vcpus),
        )
    };
    serde_json::json!({
        "vcpu_count": vcpu_count_repr,
        "min_vcpus": min_vcpus_repr,
        "max_vcpus": max_vcpus_repr,
        "mem_size_mib": c.mem_size_mib,
        "kernel_args": c.kernel_args,
        // The kernel booted, by hand or followed from the guest: both
        // take effect at the next launch (spec/23-kernel-boot.md K12).
        "kernel_image": c.kernel_image,
        "kernel_from_disk": c.kernel_from_disk,
        "credential": c.credential,
        "hugepages": c.wants_hugepages(),
        "data_disks": c.data_disks,
        // Held down or brought up applies live, through the port (spec/33
        // D14): not a reason to restart.
        "networks": c
            .networks
            .iter()
            .map(|a| crate::models::NetworkAttachment {
                down: false,
                ..a.clone()
            })
            .collect::<Vec<_>>(),
    })
}

/// What `port_drift` does with one NIC's port.
#[derive(Debug, PartialEq, Eq)]
enum PortDriftStep {
    /// There, and up as asked.
    Fine,
    /// There and held down: ask netd to hold it again, quietly, as
    /// ovs-vswitchd forgets the hold when it restarts (glidex#839).
    HoldAgain,
    /// Gone, or held down or brought up since: attach it again.
    Attach,
}

fn port_drift_step(present: bool, held: bool, wanted_down: bool) -> PortDriftStep {
    match (present && held == wanted_down, wanted_down) {
        (true, false) => PortDriftStep::Fine,
        (true, true) => PortDriftStep::HoldAgain,
        (false, _) => PortDriftStep::Attach,
    }
}

/// `launch.json`'s `spec`: the generation and spec it was built from.
fn launched_spec(paths: &crate::paths::VmPaths) -> Option<VmSpec> {
    let f = LaunchFile::read(&paths.launch).ok()?;
    serde_json::from_value(f.spec.get("spec")?.clone()).ok()
}

pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, VmManagerError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| VmManagerError::PersistenceError(format!("task failed: {}", e)))
}

/// One call on the VM's `shim.sock`.
pub(crate) async fn shim_call<T: Send + 'static>(
    sock: String,
    f: impl FnOnce(&mut ShimClient) -> Result<T, glidex_vm_shim::client::ShimError> + Send + 'static,
) -> Result<T, String> {
    blocking(move || {
        let mut c = ShimClient::connect(std::path::Path::new(&sock)).map_err(|e| e.to_string())?;
        f(&mut c).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Queue pairs for a NIC: the user's choice, else one per vCPU (up to 4)
/// for vhost-user, where a single queue pins the NIC to one OVS PMD, else 1.
pub(crate) fn nic_queue_pairs(
    requested: Option<u8>,
    kind: glidex_ovs::vm_port::VmPortKind,
    vcpus: u8,
) -> u8 {
    requested.unwrap_or(match kind {
        glidex_ovs::vm_port::VmPortKind::VhostUser => {
            glidex_ovs::tuning::default_vhost_queue_pairs(vcpus as u32)
        }
        glidex_ovs::vm_port::VmPortKind::Tap => 1,
    })
}

/// How stale `status.last_reconciled_at` may get before an otherwise
/// unchanged status is written to refresh it.
const RECONCILED_STAMP_SECS: u64 = 600;

/// What of a status is written at once (spec/14-clustering.md D27): all of
/// it but the conditions' messages and reasons, with the conditions in
/// kind order.
fn acted_on(s: &VmStatus) -> VmStatus {
    let mut s = s.clone();
    for c in &mut s.conditions {
        c.message.clear();
        c.reason.clear();
    }
    s.conditions.sort_by(|a, b| a.kind.cmp(&b.kind));
    s
}

/// The port a NIC gets: on its network's bridge, or, on a cluster network,
/// on `br-int` as the logical port OVN knows (spec/14-clustering.md §11.3, §11.5).
pub(crate) fn port_spec(
    vm_id: &str,
    net: &crate::network::Network,
    nic: u8,
    mac: String,
    queue_pairs: u8,
    att: &crate::models::NetworkAttachment,
    placed_on_dpu: bool,
) -> VmPortSpec {
    let cluster = net.scope == crate::network::NetworkScope::Cluster;
    VmPortSpec {
        bridge: if cluster {
            glidex_ovs::ovn::BR_INT.to_string()
        } else {
            net.bridge.clone()
        },
        vm_id: vm_id.to_string(),
        nic_index: nic,
        kind: net.port_type,
        mac,
        // The logical switch decides VLANs on a cluster network.
        vlan: if cluster { None } else { net.vlan },
        mtu: net.mtu,
        queue_pairs,
        ovn_lport: cluster.then(|| glidex_ovs::names::port_name(vm_id, nic).unwrap_or_default()),
        port_security: att.port_security,
        allowed_addresses: att.allowed_addresses.clone(),
        // Placement chose the DPU (spec/31-dpu.md §8.4); netd gets the
        // network's policy, so an `auto` NIC may still fall back.
        backend: if cluster && placed_on_dpu {
            net.backend
        } else {
            glidex_ovs::vm_port::PortBackend::Host
        },
        // A fork's NIC until brought up (spec/33 D14).
        down: att.down.then_some(true),
    }
}

/// Outcome of a round: requeue after this long, or wait for an event.
type Next = Result<Option<Duration>, VmManagerError>;

/// A failed launch, and whether the intent record was already written
/// (after it, the next round's observation handles the failure).
struct LaunchFailure {
    error: Box<VmManagerError>,
    intent: bool,
}

/// Each VFIO device's uncorrectable AER errors now (address → count);
/// devices without AER are left out.
fn device_errors_now(devices: &[String]) -> std::collections::BTreeMap<String, u64> {
    devices
        .iter()
        .filter_map(|d| {
            let a = crate::scheduler::pci_address(d);
            crate::topology::read_aer(&a).map(|c| (a, c.uncorrectable()))
        })
        .collect()
}

/// What is wrong with a running VM's VFIO devices (spec/22-host-topology.md
/// §5.4): gone from the bus, or uncorrectable AER errors since its launch.
/// `exists` and `errors` read the host (sysfs), as parameters for tests.
fn device_problems(
    devices: &[String],
    baseline: &std::collections::BTreeMap<String, u64>,
    exists: impl Fn(&str) -> bool,
    errors: impl Fn(&str) -> Option<u64>,
) -> Vec<String> {
    devices
        .iter()
        .filter_map(|d| {
            let a = crate::scheduler::pci_address(d);
            if !exists(&a) {
                return Some(format!("{a} is gone from the PCI bus"));
            }
            let now = errors(&a)?;
            let then = baseline.get(&a).copied().unwrap_or(0);
            (now > then).then(|| {
                format!(
                    "{a} had {} uncorrectable PCIe errors since the VM started",
                    now - then
                )
            })
        })
        .collect()
}

/// `DeviceHealthy` for a VM with VFIO devices, and a `DeviceError` event
/// when it turns false. Reported only; nothing is stopped (H18).
fn device_health(st: &mut VmStatus, events: &mut Vec<Event>) {
    let Some(inst) = st.instance.as_ref() else {
        return;
    };
    if inst.vfio_devices.is_empty() {
        clear_cond(&mut st.conditions, "DeviceHealthy");
        return;
    }
    let problems = device_problems(
        &inst.vfio_devices,
        &inst.device_errors,
        |a| {
            std::path::Path::new("/sys/bus/pci/devices")
                .join(a)
                .exists()
        },
        |a| crate::topology::read_aer(a).map(|c| c.uncorrectable()),
    );
    let was_bad = st
        .conditions
        .iter()
        .any(|c| c.kind == "DeviceHealthy" && c.status == Tristate::False);
    if problems.is_empty() {
        set_cond(
            &mut st.conditions,
            "DeviceHealthy",
            Tristate::True,
            "Healthy",
            "",
        );
    } else {
        let msg = problems.join("; ");
        if !was_bad {
            events.push(Event::new(
                "controller",
                EventKind::Warning,
                "DeviceError",
                msg.clone(),
            ));
        }
        set_cond(
            &mut st.conditions,
            "DeviceHealthy",
            Tristate::False,
            "DeviceError",
            msg,
        );
    }
}

fn before_intent(e: impl Into<VmManagerError>) -> LaunchFailure {
    LaunchFailure {
        error: Box::new(e.into()),
        intent: false,
    }
}

impl VmManager {
    /// Replace `status` (never `spec`) of VM `id`, as observed under
    /// `read_gen`. Returns the stored VM, `None` if it is gone.
    pub(crate) async fn write_status(
        &self,
        id: &str,
        read_gen: u64,
        mut status: VmStatus,
        events: Vec<Event>,
    ) -> Result<Option<Vm>, VmManagerError> {
        let mut vms = self.vms.write().await;
        let Some(cur) = vms.get(id).cloned() else {
            return Ok(None);
        };
        // spec/14-clustering.md §4.1: a round that observes nothing new writes
        // nothing, so `last_reconciled_at` is left out of the comparison and
        // stamped only with another change, or at most every 10 minutes.
        let now = crate::tenancy::now();
        status.observed_generation = read_gen;
        status.last_reconciled_at = cur.status.last_reconciled_at;
        // The migration record has its own writers (`write_migration`, the
        // leader's steps), which a round started before them mustn't undo
        // (spec/32-live-migration.md §4).
        status.migration = cur.status.migration.clone();
        // So does the link to the operation running on the VM, written with
        // the record (spec/34-operations.md D7).
        status.operation = cur.status.operation.clone();
        if status.phase != cur.status.phase {
            status.phase_since = Some(now);
        }
        // D27: a condition keeps its transition time while its status holds,
        // also when the round cleared it and set it again.
        for c in &mut status.conditions {
            if let Some(old) = cur
                .status
                .conditions
                .iter()
                .find(|o| o.kind == c.kind && o.status == c.status)
            {
                c.last_transition_at = old.last_transition_at;
            }
        }
        // D27: a change only to conditions' messages or reasons waits for the
        // stamp; a status change of any condition is written at once.
        if acted_on(&cur.status) == acted_on(&status)
            && events.is_empty()
            && now.saturating_sub(cur.status.last_reconciled_at) < RECONCILED_STAMP_SECS
        {
            return Ok(Some(cur));
        }
        status.last_reconciled_at = now;
        let mut vm = cur;
        vm.status = status;
        vm.resource_version += 1;
        self.put_locked(&mut vms, vm, events).map(Some)
    }

    /// Write a harmless status change, to exercise a node's write path
    /// (tests of partitions and the outbox).
    #[doc(hidden)]
    pub async fn __touch_status_for_tests(&self, id: &str) -> Result<(), VmManagerError> {
        let Some(vm) = self.vm(id).await else {
            return Err(VmManagerError::VmNotFound(id.into()));
        };
        let mut st = vm.status.clone();
        st.launch_failures += 1;
        self.write_status(id, vm.generation, st, vec![])
            .await
            .map(|_| ())
    }

    /// Set or clear `status.migration`, as the leader would, for tests of
    /// the steps that follow.
    #[doc(hidden)]
    pub async fn __set_migration_for_tests(
        &self,
        id: &str,
        migration: Option<crate::models::Migration>,
    ) -> Result<(), VmManagerError> {
        let mut vms = self.vms.write().await;
        let Some(mut vm) = vms.get(id).cloned() else {
            return Err(VmManagerError::VmNotFound(id.into()));
        };
        vm.status.migration = migration;
        vm.resource_version += 1;
        self.put_locked(&mut vms, vm, vec![]).map(|_| ())
    }

    /// D12: `spec.power = Stopped` after an exit nobody asked for, unless
    /// the user changed the spec since it was observed.
    async fn stop_spec_after_exit(
        &self,
        id: &str,
        observed_gen: u64,
        actor: &str,
        reason: &str,
        message: String,
    ) -> Result<(), VmManagerError> {
        let mut vms = self.vms.write().await;
        let Some(cur) = vms.get(id).cloned() else {
            return Ok(());
        };
        if cur.generation != observed_gen || cur.spec.power == PowerState::Stopped {
            return Ok(());
        }
        let mut vm = cur;
        vm.spec.power = PowerState::Stopped;
        vm.generation += 1;
        vm.resource_version += 1;
        let ev = Event::new(actor, EventKind::Normal, reason, message.clone());
        let (project, target) = (vm.project.clone(), format!("vm:{}", vm.id));
        self.put_locked(&mut vms, vm, vec![ev])?;
        crate::store::audit_system(
            &self.store.database(),
            "vm-controller",
            "stopVm",
            Some(&project),
            &target,
            serde_json::json!({ "cause": actor, "reason": reason, "message": message }),
        );
        Ok(())
    }

    /// This VM's private copy of the UEFI variable store (QEMU firmware
    /// boot), so boot entries the guest writes survive a restart.
    pub(crate) fn firmware_vars_path(&self, vm_id: &str) -> String {
        self.data_dir
            .join("firmware-vars")
            .join(format!("{}.fd", vm_id))
            .to_string_lossy()
            .into_owned()
    }

    pub(crate) async fn observe(&self, vm: &Vm) -> Result<Seen, VmManagerError> {
        let unit = self.runner().unit_active(&vm.id).await;
        let v = vm.clone();
        blocking(move || liveness(&v, unit)).await
    }

    /// One round for VM `id` (§9.1).
    pub async fn reconcile_vm(&self, id: &str) -> Next {
        let Some(vm) = self.vm(id).await else {
            return Ok(None);
        };
        // Another node's VM: that node's controller owns it (spec/14-clustering.md §8.1).
        if !self.is_local(&vm) {
            return Ok(None);
        }
        // While a migration copies, or once the guest has left, the
        // instance is the migration's: its exit isn't a stop or a crash
        // (spec/32-live-migration.md §4).
        if vm.status.migrating().is_some_and(|m| {
            m.sent || matches!(m.phase, MigrationPhase::Copying | MigrationPhase::Switching)
        }) {
            return Ok(Some(Duration::from_secs(2)));
        }
        if vm.deletion_requested_at.is_none() {
            self.write_folder_record(&vm);
        }
        let generation = vm.generation;
        let mut st = vm.status.clone();
        let mut events: Vec<Event> = Vec::new();
        let seen = self.observe(&vm).await?;
        let paths = vm.paths();

        // Fill in what the shim reported about our instance.
        if let (Some(inst), Some(f)) = (st.instance.as_mut(), seen.file.as_ref())
            && f.instance_id == inst.instance_id
        {
            inst.shim_pid = Some(f.shim_pid);
            inst.shim_starttime = Some(f.shim_starttime);
            inst.hypervisor_pid = f.hypervisor_pid.or(inst.hypervisor_pid);
            inst.hypervisor_starttime = f.hypervisor_starttime.or(inst.hypervisor_starttime);
        }

        match &seen.liveness {
            Liveness::Unknown(why) => {
                st.phase = VmPhase::Unknown;
                set_cond(
                    &mut st.conditions,
                    "HypervisorReachable",
                    Tristate::Unknown,
                    "CannotVerify",
                    why.clone(),
                );
                set_cond(
                    &mut st.conditions,
                    "Ready",
                    Tristate::Unknown,
                    "CannotVerify",
                    "the instance's state cannot be established",
                );
                self.write_status(id, generation, st, events).await?;
                return Ok(Some(Duration::from_secs(10)));
            }
            Liveness::Live => {
                let recorded = st.instance.as_ref().map(|i| i.instance_id.clone());
                match &seen.file {
                    Some(f) if recorded.as_deref() != Some(f.instance_id.as_str()) => {
                        // A live instance we have no (matching) record of: by
                        // D8 it is the only one this VM can have; adopt it.
                        st.instance = Some(self.adopted_ref(&vm, f));
                        events.push(Event::new(
                            "controller",
                            EventKind::Warning,
                            "AdoptedUnrecorded",
                            format!("adopted instance {}", f.instance_id),
                        ));
                    }
                    None if recorded.is_none() => {
                        st.phase = VmPhase::Unknown;
                        set_cond(
                            &mut st.conditions,
                            "HypervisorReachable",
                            Tristate::Unknown,
                            "LegacyOrphan",
                            "a hypervisor answers on this VM's socket but no shim reports it; stop that process",
                        );
                        set_cond(
                            &mut st.conditions,
                            "Ready",
                            Tristate::Unknown,
                            "LegacyOrphan",
                            "an unmanaged hypervisor holds this VM",
                        );
                        self.write_status(id, generation, st, events).await?;
                        return Ok(Some(Duration::from_secs(30)));
                    }
                    _ => {}
                }
            }
            Liveness::Dead => {}
        }
        clear_cond(&mut st.conditions, "HypervisorReachable");
        let live = seen.liveness == Liveness::Live;
        let file = seen.file.clone().filter(|f| {
            st.instance
                .as_ref()
                .is_some_and(|i| i.instance_id == f.instance_id)
        });

        // ---- 3. exit ------------------------------------------------------
        if let Some(inst) = st.instance.clone() {
            let exited = file.as_ref().is_some_and(|f| f.phase == Phase::Exited);
            if live && exited {
                // The shim keeps the console until released.
                let _ = shim_call(paths.shim_socket.clone(), |c| c.release()).await;
                st.phase = VmPhase::Stopping;
                self.write_status(id, generation, st, events).await?;
                return Ok(Some(Duration::from_millis(300)));
            }
            if !live {
                return self
                    .finish_exit(&vm, st, inst, file, &seen.boot_id, events)
                    .await;
            }
        }

        // ---- 2. deletion -----------------------------------------------------
        let deleting = vm.deletion_requested_at.is_some();
        if deleting && !live {
            return match self.finalize_deletion(&vm).await {
                Ok(()) => Ok(None),
                // A disk's create is still running; it starts no other.
                Err(VmManagerError::Image(ImageError::Busy(_))) => Ok(Some(Duration::from_secs(2))),
                Err(e) => Err(e),
            };
        }

        let desired = if deleting {
            PowerState::Stopped
        } else {
            vm.spec.power
        };
        if desired == PowerState::Stopped {
            if live {
                return self.stop_round(&vm, st, events).await;
            }
            // ---- 4. stopped: release the ports and disks -------------------
            if !st.nics.is_empty() {
                self.detach_ports(&vm.id, &mut st, None).await?;
            }
            if !st.staged_disks.is_empty() {
                st.staged_disks = self.unstage_disks(&vm.id, &st.staged_disks).await;
            }
            st.phase = VmPhase::Stopped;
            st.stop_deadline = None;
            st.next_restart_at = None;
            clear_cond(&mut st.conditions, "CrashLoopBackOff");
            clear_cond(&mut st.conditions, "RestartRequired");
            clear_cond(&mut st.conditions, "DevicesPending");
            set_cond(
                &mut st.conditions,
                "ConsoleReady",
                Tristate::False,
                "NotRunning",
                "",
            );
            set_cond(&mut st.conditions, "Ready", Tristate::True, "Converged", "");
            self.write_status(id, generation, st, events).await?;
            return Ok(None);
        }

        st.stop_deadline = None;
        if !live {
            return self.launch_round(&vm, st, events).await;
        }
        self.running_round(&vm, st, file, events).await
    }

    /// An `InstanceRef` for a live instance found without a record.
    pub(crate) fn adopted_ref(&self, vm: &Vm, f: &InstanceFile) -> InstanceRef {
        let paths = vm.paths();
        let launched = LaunchFile::read(&paths.launch).ok();
        let launched_generation = launched
            .as_ref()
            .and_then(|l| l.spec.get("generation").and_then(|g| g.as_u64()))
            .unwrap_or(vm.generation);
        let spec = launched_spec(&paths);
        let c = spec.as_ref().map(|s| &s.config).unwrap_or(vm.config());
        InstanceRef {
            instance_id: f.instance_id.clone(),
            runner: self.runner().record(&vm.id),
            boot_id: f.boot_id.clone(),
            launched_generation,
            disks: c
                .root_disk
                .iter()
                .chain(c.data_disks.iter())
                .cloned()
                .collect(),
            vfio_devices: c.vfio_devices.clone(),
            vsock_cid: launched.as_ref().and_then(|l| l.vsock_cid),
            // A receive's launch names the socket whether or not the
            // source's guest has the device: unknown, so none.
            vsock: launched.as_ref().is_some_and(|l| {
                l.receive.is_none() && (l.vsock_socket.is_some() || l.vsock_cid.is_some())
            }),
            shim_pid: Some(f.shim_pid),
            shim_starttime: Some(f.shim_starttime),
            hypervisor_pid: f.hypervisor_pid,
            hypervisor_starttime: f.hypervisor_starttime,
            launched_at: f.launched_at,
            growpart_disk: None,
            growpart_seq: None,
            cpu_affinity: launched.map(|l| l.cpu_affinity).unwrap_or_default(),
            launched_max_vcpus: Some(c.effective_max_vcpus()),
            applied_cpu_policy: None,
            device_errors: device_errors_now(&c.vfio_devices),
            received_usage: None,
        }
    }

    /// §7.5: the instance is gone; record why and act on it.
    async fn finish_exit(
        &self,
        vm: &Vm,
        mut st: VmStatus,
        inst: InstanceRef,
        file: Option<InstanceFile>,
        boot: &str,
        mut events: Vec<Event>,
    ) -> Next {
        let now = crate::tenancy::now();
        // When it really exited (the shim's record), not when we noticed:
        // metering ends allocation there (spec/13-metering.md §6.4).
        let mut exited_at = now;
        let mut usage = None;
        let (cause, code, signal, message) = if inst.boot_id != boot {
            (ExitCause::HostReboot, None, None, None)
        } else if let Some(e) = file.as_ref().and_then(|f| f.exit.clone()) {
            exited_at = e.at.min(now);
            usage = e.usage;
            (e.cause, e.code, e.signal, e.message)
        } else if file.is_none() {
            // An intent whose launch never happened.
            (ExitCause::Lost, None, None, None)
        } else {
            // The shim died without recording an exit.
            (
                ExitCause::Lost,
                None,
                None,
                Some("the shim died without recording how the hypervisor ended".into()),
            )
        };
        let shim_died = cause == ExitCause::Lost && file.is_some();
        let disk_ids = match &usage {
            Some(u) if !u.disks.is_empty() => {
                glidex_vm_shim::LaunchFile::read(&crate::paths::vm_paths(&vm.id).launch)
                    .ok()
                    .filter(|l| l.instance_id == inst.instance_id)
                    .map(|l| crate::metering::sources::launched_disk_ids(&l.spec))
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        st.last_exit = Some(ExitRecord {
            at: exited_at,
            instance_id: inst.instance_id.clone(),
            cause,
            code,
            signal,
            message: message.clone(),
            usage,
            disk_ids,
            launched_at: inst.launched_at,
        });
        st.instance = None;
        st.phase = VmPhase::Stopped;
        st.stop_deadline = None;
        // Its pairs' Direct Translated P2P goes back off (H34).
        if !inst.vfio_devices.is_empty() {
            self.sync_switch_p2p(None, Some(&vm.id)).await;
        }
        set_cond(
            &mut st.conditions,
            "ConsoleReady",
            Tristate::False,
            "NotRunning",
            "",
        );
        clear_cond(&mut st.conditions, "DevicesPending");
        let ran_for = now.saturating_sub(inst.launched_at);
        let mut stop: Option<(&str, &str, String)> = None;
        let kind = match cause {
            ExitCause::Requested | ExitCause::HostReboot => EventKind::Normal,
            _ => EventKind::Warning,
        };
        events.push(Event::new(
            "controller",
            kind,
            "InstanceExited",
            match (cause, message.as_deref().and_then(|m| m.lines().next())) {
                // Why a launch or a migration's receive failed, as the
                // shim recorded it.
                (ExitCause::LaunchFailed | ExitCause::MigrationFailed, Some(why))
                    if !why.is_empty() =>
                {
                    format!(
                        "instance {} ended: {}: {}",
                        inst.instance_id,
                        cause.as_str(),
                        why
                    )
                }
                _ => format!("instance {} ended: {}", inst.instance_id, cause.as_str()),
            },
        ));
        match cause {
            ExitCause::Requested => {}
            // A migration's target that never ran the guest: the VM runs
            // on where it was (spec/32-live-migration.md decision 9).
            ExitCause::MigrationFailed => {}
            ExitCause::Lost if !shim_died => {}
            ExitCause::Terminated => {
                stop = Some((
                    "systemd",
                    "Terminated",
                    "the VM's unit was stopped outside glidex".into(),
                ))
            }
            ExitCause::CleanExit => {
                stop = Some((
                    "guest",
                    "CleanExit",
                    "guest powered off; desired state set to stopped".into(),
                ))
            }
            ExitCause::HostReboot => {
                if vm.spec.on_host_boot == crate::models::HostBootPolicy::Stop {
                    stop = Some((
                        "host",
                        "HostReboot",
                        "host rebooted; on_host_boot is stop".into(),
                    ));
                }
            }
            ExitCause::LaunchFailed => {
                st.launch_failures += 1;
                st.next_restart_at = Some(now + backoff(st.launch_failures).as_secs());
                st.phase = VmPhase::Failed;
                set_cond(
                    &mut st.conditions,
                    "Ready",
                    Tristate::False,
                    "LaunchFailed",
                    message.clone().unwrap_or_default(),
                );
            }
            ExitCause::Crashed | ExitCause::Lost => {
                if ran_for >= STABLE_SECS {
                    st.restart_count = 0;
                }
                match vm.spec.restart_policy {
                    RestartPolicy::OnFailure => {
                        st.restart_count += 1;
                        let delay = crash_delay(st.restart_count);
                        st.next_restart_at = Some(now + delay);
                        set_cond(
                            &mut st.conditions,
                            "CrashLoopBackOff",
                            Tristate::True,
                            "BackingOff",
                            format!("restarting in {} s", delay),
                        );
                        set_cond(
                            &mut st.conditions,
                            "Ready",
                            Tristate::False,
                            "Crashed",
                            format!(
                                "the hypervisor crashed; restart {} in {} s",
                                st.restart_count, delay
                            ),
                        );
                    }
                    RestartPolicy::Never => {
                        set_cond(
                            &mut st.conditions,
                            "Ready",
                            Tristate::False,
                            "Crashed",
                            "the hypervisor crashed; restart_policy is never",
                        );
                        stop = Some((
                            "controller",
                            "Crashed",
                            "the hypervisor crashed; desired state set to stopped".into(),
                        ));
                    }
                }
            }
        }

        self.write_status(&vm.id, vm.generation, st, events).await?;
        // Disks the spec no longer references lose their claim with the
        // instance (D11). Released here: on a cluster the disk's worker
        // may be another node, which hears nothing of this exit.
        for d in &inst.disks {
            if let Ok(mut disk) = self.images.get_disk(d) {
                self.release_if_unclaimed(&mut disk).await?;
            }
            self.queue.add(Key::Disk(d.clone()));
        }
        if let Some((actor, reason, msg)) = stop {
            self.stop_spec_after_exit(&vm.id, vm.generation, actor, reason, msg)
                .await?;
        }
        Ok(Some(Duration::ZERO))
    }

    /// Desired stopped with a live instance (§9.1 step 4).
    async fn stop_round(&self, vm: &Vm, mut st: VmStatus, events: Vec<Event>) -> Next {
        let now = crate::tenancy::now();
        let grace = vm.spec.stop_grace_secs as u64;
        let deadline = *st
            .stop_deadline
            .get_or_insert(now + grace + STOP_SLACK_SECS);
        let paths = vm.paths();
        let inst = st.instance.clone();
        let sent = shim_call(paths.shim_socket.clone(), move |c| c.stop(grace)).await;
        if sent.is_err() || now >= deadline {
            // Escalate (§8.8): the unit (or the verified shim), then SIGKILL.
            let runner = self.runner();
            let shim = inst.as_ref().and_then(|i| i.shim_pid.zip(i.shim_starttime));
            let pids: Vec<(u32, u64)> = inst
                .iter()
                .flat_map(|i| {
                    [
                        i.shim_pid.zip(i.shim_starttime),
                        i.hypervisor_pid.zip(i.hypervisor_starttime),
                    ]
                })
                .flatten()
                .collect();
            if now >= deadline + STOP_SLACK_SECS {
                let _ = runner.kill(&vm.id, &pids).await;
            } else if (now >= deadline || sent.is_err())
                && let Err(e) = runner.stop(&vm.id, shim).await
            {
                tracing::warn!(vm_id = %vm.id, "stopping the instance: {}", e);
            }
        }
        st.phase = VmPhase::Stopping;
        set_cond(
            &mut st.conditions,
            "Ready",
            Tristate::False,
            "Progressing",
            "stopping",
        );
        self.write_status(&vm.id, vm.generation, st, events).await?;
        Ok(Some(Duration::from_secs(
            deadline.saturating_sub(now).clamp(1, 5),
        )))
    }

    /// Lets go of what staging held for `vm_id`'s disks `ids` (a hyperstor
    /// volume's lease, spec/24-storage.md §11.2); returns those that couldn't
    /// be, to try again.
    pub(crate) async fn unstage_disks(&self, vm_id: &str, ids: &[String]) -> Vec<String> {
        let images = self.images.clone();
        let ids = ids.to_vec();
        let vm_id = vm_id.to_string();
        blocking(move || {
            ids.into_iter()
                .filter(|id| {
                    let Ok(d) = images.get_disk(id) else {
                        return false;
                    };
                    match images.driver(&d).and_then(|drv| drv.unstage(&d)) {
                        Ok(()) => false,
                        Err(e) => {
                            tracing::warn!(vm_id = %vm_id, disk = %d.name, "detaching the disk: {}", e);
                            true
                        }
                    }
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    /// Detach this VM's ports: all of them, or those `keep` rejects.
    pub(crate) async fn detach_ports(
        &self,
        vm_id: &str,
        st: &mut VmStatus,
        keep: Option<&(dyn Fn(&NicStatus) -> bool + Sync)>,
    ) -> Result<(), VmManagerError> {
        // The ports' counters go with them: meter them first (metering §5.4).
        if st.nics.iter().any(|n| !keep.is_some_and(|k| k(n))) {
            self.meter_final_sample().await;
        }
        let _ports = self.ports_lock.lock().await;
        let mut remaining = Vec::new();
        for nic in std::mem::take(&mut st.nics) {
            if keep.is_some_and(|k| k(&nic)) {
                remaining.push(nic);
                continue;
            }
            let netd = self.netd.clone();
            let (id, idx) = (vm_id.to_string(), nic.nic_index);
            match blocking(move || {
                netd.call::<serde_json::Value>(Op::DetachVmPort {
                    vm_id: id,
                    nic_index: idx,
                })
            })
            .await?
            {
                Ok(_) => {}
                Err(NetError::Unavailable(e)) => {
                    // netd's own sync removes it once it is back.
                    tracing::warn!(
                        vm_id,
                        nic = idx,
                        "glidex-netd unavailable; port left for its next sync: {}",
                        e
                    );
                    remaining.push(nic);
                }
                Err(e) => {
                    tracing::warn!(vm_id, nic = idx, "glidex-netd detach failed: {}", e);
                    remaining.push(nic);
                }
            }
        }
        st.nics = remaining;
        Ok(())
    }

    /// Desired running or paused, no live instance (§9.1 step 5).
    async fn launch_round(&self, vm: &Vm, mut st: VmStatus, events: Vec<Event>) -> Next {
        let now = crate::tenancy::now();
        if let Some(at) = st.next_restart_at.filter(|at| *at > now) {
            if st.phase != VmPhase::Failed {
                st.phase = VmPhase::Stopped;
            }
            self.write_status(&vm.id, vm.generation, st, events).await?;
            return Ok(Some(Duration::from_secs(at - now)));
        }
        clear_cond(&mut st.conditions, "CrashLoopBackOff");

        // A kernel the guest installed (spec/23-kernel-boot.md §10.5): extract
        // it first, so the bindings below use what this records.
        let followed: Vm;
        let vm = if vm.config().kernel_from_disk || st.disk_kernel.is_some() {
            let followed_disk = self.follow_disk_kernel(vm, &mut st).await;
            if let Ok(false) = followed_disk {
                // Extracting on this node for the leader (§10.2).
                set_cond(
                    &mut st.conditions,
                    "KernelExtracted",
                    Tristate::Unknown,
                    "Extracting",
                    "extracting the kernel from the root disk",
                );
                self.write_status(&vm.id, vm.generation, st, events).await?;
                return Ok(Some(Duration::from_secs(3)));
            }
            if let Err(e) = followed_disk {
                set_cond(
                    &mut st.conditions,
                    "Ready",
                    Tristate::False,
                    "KernelNotExtracted",
                    e.to_string(),
                );
                if !matches!(st.phase, VmPhase::Failed) {
                    st.phase = VmPhase::Stopped;
                }
                self.write_status(&vm.id, vm.generation, st, events).await?;
                return Ok(Some(Duration::from_secs(30)));
            }
            followed = Vm {
                status: st.clone(),
                ..vm.clone()
            };
            &followed
        } else {
            vm
        };

        // Dependencies: disks, and this node's copy of the firmware or
        // kernel image.
        // A boot image's file not yet here is `ImageNotCached`, and the
        // image is queued so that this node fetches it now rather than at
        // the next resync (spec/36-image-service.md §8).
        let boot = |vm: &Vm| -> Result<_, VmManagerError> {
            Ok((self.firmware_binding(vm)?, self.kernel_binding(vm)?))
        };
        let mut not_cached = false;
        let bindings = match self.disk_bindings(vm).and_then(|(root, data)| {
            let (fw, k) = boot(vm).inspect_err(|e| {
                not_cached = matches!(e, VmManagerError::Image(ImageError::NotReady(_)));
            })?;
            Ok((root, data, fw, k))
        }) {
            Ok(b) => {
                set_cond(
                    &mut st.conditions,
                    "DisksReady",
                    Tristate::True,
                    "Ready",
                    "",
                );
                // What staging attached here, to detach once it stops.
                let c = vm.config();
                st.staged_disks = c
                    .root_disk
                    .iter()
                    .chain(c.data_disks.iter())
                    .filter(|id| {
                        self.images
                            .get_disk(id)
                            .is_ok_and(|d| self.images.is_hyperstor(&d))
                    })
                    .cloned()
                    .collect();
                b
            }
            Err(e) => {
                if not_cached {
                    let c = vm.config();
                    for id in c
                        .firmware_image
                        .as_deref()
                        .into_iter()
                        .chain(vm.boot_kernel())
                    {
                        self.queue
                            .add(crate::controller::queue::Key::Image(id.to_string()));
                    }
                }
                let reason = match &e {
                    _ if not_cached => "ImageNotCached",
                    VmManagerError::Image(ImageError::Busy(_)) => "DiskBusy",
                    VmManagerError::DiskMoving { .. } => "DiskMoving",
                    VmManagerError::Image(ImageError::NotReady(_)) => "DiskNotReady",
                    VmManagerError::Image(ImageError::NotFound(_))
                    | VmManagerError::Image(ImageError::Io(_)) => "DiskMissing",
                    _ => "DiskNotReady",
                };
                set_cond(
                    &mut st.conditions,
                    "DisksReady",
                    Tristate::False,
                    reason,
                    e.to_string(),
                );
                set_cond(
                    &mut st.conditions,
                    "Ready",
                    Tristate::False,
                    reason,
                    e.to_string(),
                );
                if !matches!(st.phase, VmPhase::Failed) {
                    st.phase = VmPhase::Stopped;
                }
                self.write_status(&vm.id, vm.generation, st, events).await?;
                return Ok(Some(Duration::from_secs(5)));
            }
        };
        for att in &vm.config().networks {
            match self.networks.get(&att.network) {
                Ok(Some(_)) => {}
                _ => {
                    let msg = format!("network {} does not exist", att.network);
                    set_cond(
                        &mut st.conditions,
                        "NetworkReady",
                        Tristate::False,
                        "NetworkNotReady",
                        msg.clone(),
                    );
                    set_cond(
                        &mut st.conditions,
                        "Ready",
                        Tristate::False,
                        "NetworkNotReady",
                        msg,
                    );
                    self.write_status(&vm.id, vm.generation, st, events).await?;
                    return Ok(Some(Duration::from_secs(5)));
                }
            }
        }

        st.phase = VmPhase::Provisioning;
        set_cond(
            &mut st.conditions,
            "Ready",
            Tristate::False,
            "Progressing",
            "provisioning",
        );
        // A new instance takes the spec as it is now, with new ports.
        clear_cond(&mut st.conditions, "RestartRequired");
        st.conditions
            .retain(|c| !(c.kind == "NetworkReady" && c.reason == "PortLost"));
        let Some(stored) = self
            .write_status(&vm.id, vm.generation, st.clone(), events)
            .await?
        else {
            return Ok(None);
        };
        st = stored.status;
        // Ports kept from an earlier instance stay ours whatever happens
        // this round (D16); only ports this round adds are undone.
        let kept: Vec<u8> = st.nics.iter().map(|n| n.nic_index).collect();

        match self.provision_and_start(vm, &mut st, bindings).await {
            Ok(()) => {
                st.phase = VmPhase::Starting;
                set_cond(
                    &mut st.conditions,
                    "Ready",
                    Tristate::False,
                    "Progressing",
                    "starting",
                );
                self.write_status(&vm.id, vm.generation, st, vec![]).await?;
                self.watch_instance(&vm.id).await;
                Ok(Some(Duration::from_millis(500)))
            }
            Err(LaunchFailure { error, intent }) => {
                let e = *error;
                if !intent {
                    // Nothing launched: undo this round's ports.
                    let keep = |n: &NicStatus| kept.contains(&n.nic_index);
                    self.detach_ports(&vm.id, &mut st, Some(&keep)).await?;
                }
                st.launch_failures += 1;
                st.next_restart_at =
                    Some(crate::tenancy::now() + backoff(st.launch_failures).as_secs());
                st.phase = VmPhase::Failed;
                let reason = match &e {
                    VmManagerError::Network(NetError::Unavailable(_)) => "NetdUnavailable",
                    VmManagerError::Credential(_) => "CredentialError",
                    VmManagerError::FolderUnreachable(_) => "FolderUnreachable",
                    VmManagerError::Image(ImageError::ToolMissing { .. }) => "ToolUnavailable",
                    VmManagerError::HypervisorError(HypervisorError::CloudInit(m))
                        if m.contains("not installed") || m.contains("not found") =>
                    {
                        "ToolUnavailable"
                    }
                    _ => "ProvisioningFailed",
                };
                set_cond(
                    &mut st.conditions,
                    "Ready",
                    Tristate::False,
                    reason,
                    e.to_string(),
                );
                let ev = Event::new("controller", EventKind::Warning, reason, e.to_string());
                self.write_status(&vm.id, vm.generation, st.clone(), vec![ev])
                    .await?;
                Ok(Some(backoff(st.launch_failures)))
            }
        }
    }

    /// Seed, firmware vars, ports, `launch.json`, intent, runner (§9.1
    /// step 5.1-5.5). The error says whether the intent was written.
    /// Give `config` the devices picked for `vm`'s pool requests
    /// (spec/22-host-topology.md §9), grouped as on the host, and have their
    /// switch-local P2P set.
    async fn ready_devices(&self, vm: &Vm, config: &mut VmConfig) {
        for d in vm
            .status
            .placement
            .iter()
            .flat_map(|p| p.pool_devices.iter())
        {
            let path = format!("/sys/bus/pci/devices/{}", d.address);
            if !config.vfio_devices.contains(&path) {
                config.vfio_devices.push(path);
            }
        }
        // Devices close on the host stay close in the guest
        // (spec/27-gpu-vms.md G21).
        config.vfio_switch_groups = crate::hypervisor::switch_groups_here(&config.vfio_devices);
        // Switch-local P2P for its trusted devices, set before the guest
        // can use them (spec/22-host-topology.md H34).
        if !config.vfio_devices.is_empty() {
            self.sync_switch_p2p(Some((vm.name.clone(), config.vfio_devices.clone())), None)
                .await;
        }
    }

    /// Writes VM `vm`'s cloud-init seed for `config` at its runtime path:
    /// at each launch, and on a migration's target, whose received guest
    /// has the seed attached (spec/32-live-migration.md §4). Returns the
    /// root disk whose growpart the seed carries, and its sequence.
    pub(crate) async fn write_seed(
        &self,
        vm: &Vm,
        config: &VmConfig,
        root: Option<&crate::images::Disk>,
        park: crate::hypervisor::pylon::Park,
    ) -> Result<(Option<String>, Option<u64>), VmManagerError> {
        let paths = vm.paths();
        let mut growpart_disk = None;
        let mut growpart_seq = None;
        let seed_path = paths.cloud_init.clone();
        let mut seed = match &config.credential {
            Some(username) => {
                let cred = self.credentials.get(&vm.project, username)?;
                cloud_init::SeedConfig::for_credential(&vm.id, &vm.name, &cred)
            }
            None => cloud_init::SeedConfig::for_vm(&vm.id, &vm.name),
        };
        seed.nic_macs = config
            .networks
            .iter()
            .enumerate()
            .map(|(i, a)| {
                a.mac.clone().unwrap_or_else(|| {
                    glidex_ovs::names::mac_address(&vm.id, i as u8).unwrap_or_default()
                })
            })
            .collect();
        seed.growpart = root.is_some_and(|d| d.pending_growpart);
        if seed.growpart {
            growpart_disk = root.map(|d| d.id.clone());
            growpart_seq = root.map(|d| d.applied_extend_root_seq);
        }
        // The agent only where its first heartbeat may park vCPUs safely:
        // with park=vmm the guest stalls on parked vCPUs (P18, P19).
        if vm.hypervisor() == HypervisorType::Pylon && park == crate::hypervisor::pylon::Park::Kvm {
            let path = crate::hypervisor::pylon::PYLON_GUEST_AGENT;
            seed.pylon_guest_agent = blocking(move || std::fs::read(path))
                .await?
                .ok()
                .map(std::sync::Arc::new);
            if seed.pylon_guest_agent.is_none() {
                tracing::warn!(vm_id = %vm.id, path, "no Pylon guest agent on this host; pylond won't see the guest's demand");
            }
        }
        // On by default; the guest unit starts it only with a vsock device.
        if config.metadata_helper != Some(false) {
            let path = crate::vsock::GUEST_HELPER;
            seed.metadata_helper = blocking(move || std::fs::read(path))
                .await?
                .ok()
                .map(std::sync::Arc::new);
            if seed.metadata_helper.is_none() {
                tracing::info!(vm_id = %vm.id, path, "no glidex-meta on this host; the guest's metadata goes over the network only");
            }
        }
        // On by default too; its unit also starts only with a vsock device.
        if config.guest_agent != Some(false) {
            let path = crate::vsock::GUEST_AGENT;
            seed.guest_agent = blocking(move || std::fs::read(path))
                .await?
                .ok()
                .map(std::sync::Arc::new);
            if seed.guest_agent.is_none() {
                tracing::info!(vm_id = %vm.id, path, "no glidex-agent on this host; the guest has no agent (its forks need nic-up)");
            }
        }
        if seed.ssh_authorized_keys.is_empty() && seed.passwd_hash.is_none() {
            tracing::info!(vm_id = %vm.id, "VM has no login credential; the guest has no way to log in");
        }
        let s = seed.clone();
        blocking(move || cloud_init::write_seed_image(&seed_path, &s)).await??;
        Ok((growpart_disk, growpart_seq))
    }

    async fn provision_and_start(
        &self,
        vm: &Vm,
        st: &mut VmStatus,
        (root, data, firmware, kernel): LaunchBindings,
    ) -> Result<(), LaunchFailure> {
        let paths = vm.paths();
        crate::paths::ensure_vm_dir(&vm.id)
            .map_err(|e| before_intent(HypervisorError::ProcessStart(e)))?;
        let mut config = vm.config().clone();
        self.launch_folder(vm, &mut config, &paths.cloud_init)
            .await
            .map_err(before_intent)?;
        config.root_disk_binding = root.as_ref().map(|(b, _)| b.clone());
        config.data_disk_bindings = data;
        if firmware.is_some() {
            config.firmware_path = firmware;
        }
        if let Some((kernel, initrd)) = kernel {
            config.kernel_image_path = kernel;
            config.initrd_path = initrd;
        }
        if config.firmware_path.is_some() && vm.hypervisor() == HypervisorType::Qemu {
            config.firmware_vars_path = Some(self.firmware_vars_path(&vm.id));
            if let Some(id) = &config.firmware_image {
                let template = self.images.firmware_vars_template(id);
                config.firmware_vars_template = template
                    .exists()
                    .then(|| template.to_string_lossy().into_owned());
            }
        }

        // 5.1 the cloud-init seed (regenerated on every launch).
        let mut growpart_disk = None;
        let mut growpart_seq = None;
        if config.generates_seed() {
            (growpart_disk, growpart_seq) = self
                .write_seed(
                    vm,
                    &config,
                    root.as_ref().map(|(_, d)| d),
                    crate::hypervisor::pylon::park_mode_here(),
                )
                .await
                .map_err(before_intent)?;
            config.cloud_init_path = Some(paths.cloud_init.clone());
        }

        // 5.2 the ports: record each in status before attaching it (D16).
        config.nic_bindings = self.attach_ports(vm, st).await.map_err(before_intent)?;
        // Guest RAM in the pages the scheduler counted (spec/22-host-topology.md
        // §8a.3), checked against what is free now: per NUMA node it is bound
        // to (one, or each share of an `aligned` VM), or host-wide.
        let placement = vm.status.placement.as_ref();
        let wants: Vec<(Option<u32>, u64)> = match placement {
            Some(p) if !p.numa.is_empty() => p
                .numa
                .iter()
                .map(|s| (Some(s.node), s.memory_mib))
                .collect(),
            p => vec![(p.and_then(|p| p.numa_node), config.mem_size_mib as u64)],
        };
        match placement.and_then(|p| p.page_kib) {
            Some(kib) => {
                let huge = kib != crate::models::SMALL_PAGE_KIB;
                config.hugepages = Some(huge);
                if huge {
                    config.hugepage_size = Some(crate::models::hugepage_size_name(kib));
                    for (numa, need) in wants {
                        let spare =
                            blocking(move || crate::hypervisor::hugepages_spare_mib(kib, numa))
                                .await
                                .map_err(before_intent)?;
                        if spare < need {
                            return Err(before_intent(
                                crate::hypervisor::HypervisorError::Unsupported(format!(
                                    "not enough free {} hugepages{}: {} MiB free, the VM needs {} MiB",
                                    crate::models::hugepage_size_name(kib),
                                    numa.map(|n| format!(" on NUMA node {n}"))
                                        .unwrap_or_default(),
                                    spare,
                                    need
                                )),
                            ));
                        }
                    }
                }
            }
            // No size recorded: a standalone host, or placed before the
            // scheduler counted pages. vhost-user over 4 KiB guest pages makes
            // OVS's PMDs take TLB misses on every packet, and a passthrough
            // VM's memory is pinned page by page; back the guest with
            // hugepages when the host has them to spare.
            None => {
                if config.implicit_hugepages()
                    && (config.has_passthrough() || crate::hypervisor::needs_shared_memory(&config))
                    && blocking(move || {
                        wants
                            .iter()
                            .all(|&(k, mib)| crate::hypervisor::hugepages_available_for(mib, k))
                    })
                    .await
                    .map_err(before_intent)?
                {
                    config.hugepages = Some(true);
                    config.hugepage_size = Some(crate::models::hugepage_size_name(2048));
                }
            }
        }

        // Where it runs (spec/22-host-topology.md §7): its RAM bound to its
        // NUMA node; dedicated vCPUs each on a CPU it holds, every thread
        // on those; a shared VM on what dedicated VMs leave, once any are
        // here. A placement that no longer holds fails the start.
        let (numa, held) = vm
            .status
            .placement
            .as_ref()
            .map(|p| (p.numa_node, p.cpus.clone()))
            .unwrap_or_default();
        config.host_numa_node = numa;
        config.host_numa = vm
            .status
            .placement
            .as_ref()
            .map(|p| p.numa.clone())
            .unwrap_or_default();
        self.ready_devices(vm, &mut config).await;
        let (cpu_affinity, launch_pins) = if held.is_empty() {
            (self.local_shared_pool().await, Vec::new())
        } else {
            let n = config.vcpu_count as usize;
            let online = crate::hypervisor::online_cpus();
            if held.len() < n {
                return Err(before_intent(HypervisorError::Unsupported(format!(
                    "the placement holds {} CPUs for {} dedicated vCPUs",
                    held.len(),
                    n
                ))));
            }
            if let Some(c) = held.iter().find(|c| !online.contains(c)) {
                return Err(before_intent(HypervisorError::Unsupported(format!(
                    "CPU {c} of the placement is offline"
                ))));
            }
            let pins = held[..n].to_vec();
            match vm.hypervisor() {
                crate::hypervisor::HypervisorType::CloudHypervisor
                | crate::hypervisor::HypervisorType::Pylon => {
                    config.vcpu_pins = pins;
                    (held, Vec::new())
                }
                crate::hypervisor::HypervisorType::Qemu => (held, pins),
            }
        };

        config.vsock = self.vsock_binding(vm).await;

        // 5.3 launch.json
        let instance_id = uuid::Uuid::new_v4().to_string();
        let d = driver(vm.hypervisor());
        let args = {
            let c = config.clone();
            let api = paths.api_socket.clone();
            blocking(move || d.launch_args(&c, &api))
                .await
                .map_err(before_intent)?
                .map_err(before_intent)?
        };
        // A fork's first launch restores it instead (spec/33 §5.4).
        let (args, restore) = if vm.spec.fork_of.is_some() && vm.status.restore_pending {
            let me = self.arc();
            let (v, c, api) = (vm.clone(), config.clone(), paths.api_socket.clone());
            match blocking(move || me.fork_restore(&v, &c, &api))
                .await
                .map_err(before_intent)?
            {
                Ok(Some((a, r))) => (a, Some(r)),
                Ok(None) => (args, None),
                Err(why) => {
                    return Err(before_intent(HypervisorError::Unsupported(format!(
                        "restoring the fork: {why}"
                    ))));
                }
            }
        } else {
            (args, None)
        };
        let settings = self.settings();
        let bar_mib = {
            let devices = config.vfio_devices.clone();
            blocking(move || {
                devices
                    .iter()
                    .map(|d| {
                        mem_bar_mib(
                            &std::fs::read_to_string(format!("{d}/resource")).unwrap_or_default(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(before_intent)?
        };
        let ready_timeout =
            ready_timeout_secs(settings.ready_timeout_secs, config.mem_size_mib, &bar_mib);
        // Shared disks' locks: the shim takes them before the hypervisor
        // starts (spec/24-storage.md S16).
        let volume_locks = config
            .root_disk_binding
            .iter()
            .chain(config.data_disk_bindings.iter())
            .filter_map(|b| b.lock().map(String::from))
            .collect();
        let launch = LaunchFile {
            volume_locks,
            version: glidex_vm_shim::launch::LAUNCH_VERSION,
            vm_id: vm.id.clone(),
            instance_id: instance_id.clone(),
            hypervisor: vm.hypervisor().launch_kind(),
            argv: args.argv,
            fallback: args.fallback,
            api_socket: paths.api_socket.clone(),
            console_socket: paths.console_socket.clone(),
            shim_socket: paths.shim_socket.clone(),
            log_path: paths.log.clone(),
            log_max_bytes: settings.log_max_bytes,
            ready_timeout_secs: ready_timeout,
            host_shutdown_grace_secs: settings.host_shutdown_grace_secs,
            spec: serde_json::json!({ "generation": vm.generation, "spec": vm.spec }),
            meter_poll_secs: settings.meter_poll_secs,
            cpu_affinity: cpu_affinity.clone(),
            vcpu_pins: launch_pins,
            cpu_weight: config.effective_cpu_weight(),
            job: false,
            receive: None,
            restore,
            vsock_socket: config.vsock.as_ref().and_then(|v| v.socket.clone()),
            vsock_cid: host_cid(&config),
            vsock_relay: config
                .vsock
                .as_ref()
                .is_some_and(|v| v.socket.is_some())
                .then(crate::vsock::relay),
        };
        launch
            .write(&paths.launch)
            .map_err(|e| before_intent(HypervisorError::ProcessStart(e)))?;
        // Block volumes: the VM's unit may open exactly these (S18).
        let devices: Vec<String> = config
            .root_disk_binding
            .iter()
            .chain(config.data_disk_bindings.iter())
            .filter(|b| b.is_block())
            .map(|b| b.path().to_string_lossy().into_owned())
            .collect();
        let id = vm.id.clone();
        tokio::task::spawn_blocking(move || crate::datastore::lvm::allow_devices(&id, devices))
            .await
            .map_err(|e| before_intent(VmManagerError::PersistenceError(e.to_string())))?
            .map_err(before_intent)?;

        // 5.4 the intent record, before anything runs.
        let runner = self.runner();
        let boot = glidex_vm_shim::util::boot_id()
            .map_err(|e| before_intent(HypervisorError::ProcessStart(e)))?;
        let c = vm.config();
        // Started with its disks: a takeover is done.
        st.takeover_disks = false;
        st.instance = Some(InstanceRef {
            instance_id: instance_id.clone(),
            runner: runner.record(&vm.id),
            boot_id: boot,
            launched_generation: vm.generation,
            disks: c
                .root_disk
                .iter()
                .chain(c.data_disks.iter())
                .cloned()
                .collect(),
            vfio_devices: config.vfio_devices.clone(),
            vsock_cid: host_cid(&config),
            vsock: config.vsock.is_some(),
            shim_pid: None,
            shim_starttime: None,
            hypervisor_pid: None,
            hypervisor_starttime: None,
            launched_at: crate::tenancy::now(),
            growpart_disk,
            growpart_seq,
            cpu_affinity,
            launched_max_vcpus: Some(config.effective_max_vcpus()),
            applied_cpu_policy: Some(crate::models::AppliedCpuPolicy {
                min_vcpus: config.effective_min_vcpus(),
                max_vcpus: config.effective_max_vcpus(),
                weight: config.effective_cpu_weight(),
            }),
            device_errors: device_errors_now(&config.vfio_devices),
            received_usage: None,
        });
        st.never_started = false;
        // What the guest may now use, until its next boot (spec/32 §9):
        // CPUID, or on aarch64 its vCPU's ID registers (decision 24).
        let cpu = crate::node::NodeCpu::read();
        st.boot_arm = cpu.as_ref().and_then(|c| c.arm.clone());
        let tsc_khz = cpu.as_ref().and_then(|c| c.tsc_khz);
        st.boot_pylon = if vm.hypervisor() == HypervisorType::Pylon {
            let release = blocking(|| crate::node::program_version("pylond"))
                .await
                .map_err(before_intent)?;
            crate::hypervisor::pylon::BootPylon::of(&launch.argv, release, tsc_khz)
        } else {
            None
        };
        st.boot_cpuid = cpu.map(|c| c.kvm_cpuid).filter(|c| !c.is_empty());
        let ev = Event::new(
            "controller",
            EventKind::Normal,
            "Launching",
            format!("launching instance {}", instance_id),
        );
        if let Some(stored) = self
            .write_status(&vm.id, vm.generation, st.clone(), vec![ev])
            .await
            .map_err(before_intent)?
        {
            *st = stored.status;
        }

        // 5.5 start the shim, and wait for it to leave `launching`.
        runner
            .start(&vm.id, &paths, ready_timeout)
            .await
            .map_err(|e| LaunchFailure {
                error: Box::new(
                    HypervisorError::ProcessStart(std::io::Error::other(e.to_string())).into(),
                ),
                intent: true,
            })?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(ready_timeout + 5);
        loop {
            match InstanceFile::read(&paths.instance) {
                Ok(Some(f)) if f.instance_id == instance_id && f.phase != Phase::Launching => {
                    if let Some(inst) = st.instance.as_mut() {
                        inst.shim_pid = Some(f.shim_pid);
                        inst.shim_starttime = Some(f.shim_starttime);
                        inst.hypervisor_pid = f.hypervisor_pid;
                        inst.hypervisor_starttime = f.hypervisor_starttime;
                    }
                    return Ok(());
                }
                _ if tokio::time::Instant::now() >= deadline => return Ok(()),
                _ => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    /// Poll `ovn_status` until every port in `lports` has `ovn-installed`,
    /// for up to 10 s (§11.5 step 2).
    async fn wait_ovn_installed(&self, lports: &[String]) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let netd = self.netd.clone();
            let st = blocking(move || netd.call::<glidex_ovs::ovn::OvnStatus>(Op::OvnStatus)).await;
            if let Ok(Ok(st)) = st
                && lports
                    .iter()
                    .all(|p| st.ports.iter().any(|x| &x.lport == p && x.ovn_installed))
            {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Attach (or re-attach: netd is idempotent) every NIC of the spec,
    /// first detaching ports the spec no longer has or has with another
    /// MAC. Each port is written to `status.nics` before netd attaches it.
    async fn attach_ports(
        &self,
        vm: &Vm,
        st: &mut VmStatus,
    ) -> Result<Vec<NicBinding>, VmManagerError> {
        let networks = vm.config().networks.clone();
        let spec = vm.spec_nics();
        let stale = |n: &NicStatus| {
            spec.iter().any(|(i, network, mac)| {
                *i == n.nic_index && *network == n.network && mac.eq_ignore_ascii_case(&n.mac)
            })
        };
        if st.nics.iter().any(|n| !stale(n)) {
            self.detach_ports(&vm.id, st, Some(&stale)).await?;
        }
        if networks.is_empty() {
            return Ok(Vec::new());
        }
        let _ports = self.ports_lock.lock().await;
        let mut out = Vec::new();
        let mut fell_back: Vec<usize> = Vec::new();
        for (i, att) in networks.iter().enumerate() {
            let net = self
                .networks
                .get(&att.network)?
                .ok_or_else(|| NetError::NotFound(att.network.clone()))?;
            let mac = match &att.mac {
                Some(m) => m.clone(),
                None => glidex_ovs::names::mac_address(&vm.id, i as u8)
                    .map_err(|e| NetError::Invalid(e.to_string()))?,
            };
            if !st.nics.iter().any(|n| n.nic_index as usize == i) {
                st.nics.push(NicStatus {
                    network: net.id.clone(),
                    nic_index: i as u8,
                    mac: mac.clone(),
                    port: None,
                    ipv4: None,
                    port_ok: false,
                    metadata_index: None,
                    backend: None,
                    vfio: None,
                    down: false,
                });
                if let Some(stored) = self
                    .write_status(&vm.id, vm.generation, st.clone(), vec![])
                    .await?
                {
                    *st = stored.status;
                }
            }
            let queue_pairs =
                nic_queue_pairs(att.queue_pairs, net.port_type, vm.config().vcpu_count);
            let on_dpu = vm
                .status
                .placement
                .as_ref()
                .is_some_and(|p| p.backend_of(i as u8) == glidex_dpu::Backend::Dpu);
            let spec = port_spec(&vm.id, &net, i as u8, mac.clone(), queue_pairs, att, on_dpu);
            let netd = self.netd.clone();
            let res: AttachResult = blocking(move || netd.call(Op::AttachVmPort(spec))).await??;
            if let Some(n) = st.nics.iter_mut().find(|n| n.nic_index as usize == i) {
                n.port = Some(res.port.clone());
                n.ipv4 = res.ipv4;
                n.metadata_index = res.metadata_index;
                n.port_ok = true;
                n.down = att.down;
                // Where it landed: the leader moves `requested-chassis` to
                // match a fallback (spec/31-dpu.md §8.4).
                n.backend =
                    (net.backend != glidex_ovs::vm_port::PortBackend::Host).then_some(res.backend);
                n.vfio = match &res.binding {
                    glidex_ovs::vm_port::VmPortBinding::Vfio { bdf } => {
                        Some(crate::hypervisor::full_bdf(bdf))
                    }
                    _ => None,
                };
            }
            if on_dpu && res.backend == glidex_dpu::Backend::Host {
                fell_back.push(i);
            }
            out.push(NicBinding {
                id: format!("net{}", i),
                mac,
                binding: res.binding,
                queue_pairs,
                mtu: net.mtu,
            });
        }
        // An `auto` NIC the DPU couldn't take is on the host's chassis: the
        // data path is enforced on the host (spec/31-dpu.md §11).
        if fell_back.is_empty() {
            if st
                .conditions
                .iter()
                .any(|c| c.kind == "NetworkDegraded" && c.status == Tristate::True)
            {
                set_cond(
                    &mut st.conditions,
                    "NetworkDegraded",
                    Tristate::False,
                    "DpuBackend",
                    "",
                );
            }
        } else {
            set_cond(
                &mut st.conditions,
                "NetworkDegraded",
                Tristate::True,
                "HostBackend",
                format!(
                    "NIC{} {} fell back to the host's chassis: the node's DPU was unavailable",
                    if fell_back.len() == 1 { "" } else { "s" },
                    fell_back
                        .iter()
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        }
        // Ports on OVN networks carry traffic once ovn-controller has their
        // flows (§11.5): wait a little, then launch anyway and say so.
        let lports: Vec<String> = networks
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                self.networks
                    .get(&a.network)
                    .ok()
                    .flatten()
                    .is_some_and(|n| n.scope == crate::network::NetworkScope::Cluster)
            })
            .filter_map(|(i, _)| glidex_ovs::names::port_name(&vm.id, i as u8).ok())
            .collect();
        if !lports.is_empty() {
            if self.wait_ovn_installed(&lports).await {
                if st
                    .conditions
                    .iter()
                    .any(|c| c.kind == "NetworkReady" && c.reason == "PortNotInstalled")
                {
                    set_cond(
                        &mut st.conditions,
                        "NetworkReady",
                        Tristate::True,
                        "Ready",
                        "",
                    );
                }
            } else {
                set_cond(
                    &mut st.conditions,
                    "NetworkReady",
                    Tristate::False,
                    "PortNotInstalled",
                    "OVN has not installed the port's flows yet; traffic starts when it does",
                );
            }
        }
        Ok(out)
    }

    /// A live instance whose guest should be running or paused (§9.1
    /// steps 6-8).
    async fn running_round(
        &self,
        vm: &Vm,
        mut st: VmStatus,
        file: Option<InstanceFile>,
        events: Vec<Event>,
    ) -> Next {
        if file.as_ref().is_none_or(|f| f.phase == Phase::Launching) {
            st.phase = VmPhase::Starting;
            self.write_status(&vm.id, vm.generation, st, events).await?;
            return Ok(Some(Duration::from_secs(1)));
        }
        let paths = vm.paths();
        let d = driver(vm.hypervisor());
        let api = paths.api_socket.clone();
        let observed = match blocking(move || d.observe(&api)).await? {
            Ok(o) => o,
            Err(e) => {
                set_cond(
                    &mut st.conditions,
                    "HypervisorReachable",
                    Tristate::False,
                    "Unreachable",
                    e.to_string(),
                );
                self.write_status(&vm.id, vm.generation, st, events).await?;
                return Ok(Some(Duration::from_secs(5)));
            }
        };
        set_cond(
            &mut st.conditions,
            "HypervisorReachable",
            Tristate::True,
            "Reachable",
            "",
        );
        set_cond(
            &mut st.conditions,
            "ConsoleReady",
            Tristate::True,
            "Ready",
            "",
        );
        let mut events = events;
        match observed.guest {
            GuestState::NotCreated | GuestState::Created => {
                // Cannot happen with D9; never patched up through the API.
                let _ = shim_call(paths.shim_socket.clone(), |c| c.kill()).await;
                set_cond(
                    &mut st.conditions,
                    "Ready",
                    Tristate::False,
                    "HypervisorError",
                    "the hypervisor runs no booted VM; killed",
                );
                events.push(Event::new(
                    "controller",
                    EventKind::Warning,
                    "HypervisorError",
                    "the hypervisor runs no booted VM; killed it",
                ));
                self.write_status(&vm.id, vm.generation, st, events).await?;
                return Ok(Some(Duration::from_secs(1)));
            }
            GuestState::Shutdown => {
                self.write_status(&vm.id, vm.generation, st, events).await?;
                return Ok(Some(Duration::from_secs(1)));
            }
            GuestState::Running | GuestState::Paused => {}
        }

        // ---- 7. drift ----------------------------------------------------------
        if !st.nics.is_empty() {
            self.port_drift(vm, &mut st, &mut events).await?;
        }
        self.cpu_drift(vm, &mut st, &mut events).await;
        device_health(&mut st, &mut events);
        let mut guest = observed.guest;
        let d = driver(vm.hypervisor());
        if vm.spec.power == PowerState::Paused && guest == GuestState::Running {
            let api = paths.api_socket.clone();
            match blocking(move || d.pause(&api)).await? {
                Ok(()) => guest = GuestState::Paused,
                Err(e) => events.push(Event::new(
                    "controller",
                    EventKind::Warning,
                    "PauseFailed",
                    e.to_string(),
                )),
            }
        } else if vm.spec.power == PowerState::Running && guest == GuestState::Paused {
            let api = paths.api_socket.clone();
            match blocking(move || d.resume(&api)).await? {
                Ok(()) => guest = GuestState::Running,
                Err(e) => events.push(Event::new(
                    "controller",
                    EventKind::Warning,
                    "ResumeFailed",
                    e.to_string(),
                )),
            }
        }

        // VFIO: hot-plug what the spec has and the guest lacks, and back.
        // What the spec names and what its pool requests got.
        let mut wanted: Vec<String> = vm.config().vfio_devices.clone();
        for d in vm
            .status
            .placement
            .iter()
            .flat_map(|p| p.pool_devices.iter())
        {
            let path = format!("/sys/bus/pci/devices/{}", d.address);
            if !wanted.contains(&path) {
                wanted.push(path);
            }
        }
        let have: Vec<String> = observed
            .device_ids
            .iter()
            .filter_map(|i| crate::hypervisor::observed_vfio_id(i))
            .collect();
        let mut held: Vec<String> = st
            .instance
            .as_ref()
            .map(|i| i.vfio_devices.clone())
            .unwrap_or_default();
        let to_add: Vec<String> = wanted
            .iter()
            .filter(|p| !have.contains(&vfio_device_id(p)))
            .cloned()
            .collect();
        let to_remove: Vec<String> = held
            .iter()
            .filter(|p| !wanted.contains(p) && have.contains(&vfio_device_id(p)))
            .cloned()
            .collect();
        if !to_add.is_empty() || !to_remove.is_empty() {
            if guest != GuestState::Running {
                set_cond(
                    &mut st.conditions,
                    "DevicesPending",
                    Tristate::True,
                    "GuestPaused",
                    "devices change once the guest runs",
                );
            } else {
                let mut failed = Vec::new();
                for p in to_add {
                    let (api, path) = (paths.api_socket.clone(), p.clone());
                    match blocking(move || d.add_device(&api, &path)).await? {
                        Ok(()) => {
                            if !held.contains(&p) {
                                held.push(p);
                            }
                        }
                        Err(e) => failed.push(format!("{}: {}", p, e)),
                    }
                }
                for p in to_remove {
                    let (api, path) = (paths.api_socket.clone(), p.clone());
                    match blocking(move || d.remove_device(&api, &path)).await? {
                        Ok(()) => held.retain(|h| *h != p),
                        Err(e) => failed.push(format!("{}: {}", p, e)),
                    }
                }
                if failed.is_empty() {
                    clear_cond(&mut st.conditions, "DevicesPending");
                } else {
                    set_cond(
                        &mut st.conditions,
                        "DevicesPending",
                        Tristate::True,
                        "HotplugFailed",
                        failed.join("; "),
                    );
                }
            }
        } else {
            clear_cond(&mut st.conditions, "DevicesPending");
        }
        held.retain(|p| wanted.contains(p) || have.contains(&vfio_device_id(p)));
        if let Some(inst) = st.instance.as_mut() {
            inst.vfio_devices = held;
        }

        // 7b. vCPU resize / live elasticity drift (spec/30-pylon.md §4.3)
        // Pylon boots with all max_vcpus in the MADT and arbitrates cores cooperatively
        // via pylond without ACPI hot-unplug.
        if vm.hypervisor() == HypervisorType::Pylon {
            let desired_min = vm.spec.config.effective_min_vcpus();
            let desired_max = vm.spec.config.effective_max_vcpus();
            let desired_weight = vm.spec.config.effective_cpu_weight();
            let launched_max = st
                .instance
                .as_ref()
                .and_then(|i| i.launched_max_vcpus)
                .unwrap_or(desired_max);

            let applied = st
                .instance
                .as_ref()
                .and_then(|i| i.applied_cpu_policy.as_ref());

            let current_min = applied.map(|a| a.min_vcpus).unwrap_or(desired_min);
            let current_max = applied.map(|a| a.max_vcpus).unwrap_or(launched_max);
            let current_weight = applied.map(|a| a.weight).unwrap_or(desired_weight);

            let drift = applied.is_none()
                || current_min != desired_min
                || current_max != desired_max
                || current_weight != desired_weight;

            if drift {
                if guest != GuestState::Running {
                    set_cond(
                        &mut st.conditions,
                        "VcpuResizePending",
                        Tristate::True,
                        "GuestPaused",
                        "vCPU policy applies once the guest runs",
                    );
                } else {
                    let api = paths.api_socket.clone();
                    let effective_max = desired_max.min(launched_max);
                    let effective_min = desired_min.min(effective_max);
                    match blocking(move || {
                        d.update_policy(
                            &api,
                            Some(effective_min as u32),
                            Some(effective_max as u32),
                            Some(desired_weight),
                        )
                    })
                    .await?
                    {
                        Ok(()) => {
                            clear_cond(&mut st.conditions, "VcpuResizePending");
                            if let Some(inst) = st.instance.as_mut() {
                                inst.applied_cpu_policy = Some(crate::models::AppliedCpuPolicy {
                                    min_vcpus: effective_min,
                                    max_vcpus: effective_max,
                                    weight: desired_weight,
                                });
                            }
                        }
                        Err(e) => {
                            set_cond(
                                &mut st.conditions,
                                "VcpuResizePending",
                                Tristate::True,
                                "ResizeFailed",
                                e.to_string(),
                            );
                        }
                    }
                }
            } else {
                clear_cond(&mut st.conditions, "VcpuResizePending");
            }

            // Whether pylond manages the VM (spec/30-pylon.md P16): the VMM
            // logs a refused registration only to the console log.
            if guest == GuestState::Running {
                use crate::hypervisor::pylon;
                let api = paths.api_socket.clone();
                let reg = blocking(move || {
                    pylon::pylond_registration(
                        pylon::DEFAULT_PYLOND_SOCKET,
                        pylon::pylon_vm_id(&api),
                    )
                })
                .await?;
                // The VMM registers as it starts; give it a moment.
                let settled = st.instance.as_ref().is_none_or(|i| {
                    crate::tenancy::now().saturating_sub(i.launched_at) >= PYLON_REGISTER_SECS
                });
                match reg {
                    Ok(pylon::PylondRegistration::Listed) => set_cond(
                        &mut st.conditions,
                        "PylonManaged",
                        Tristate::True,
                        "Registered",
                        "pylond manages the VM's cores",
                    ),
                    Ok(pylon::PylondRegistration::NotListed) if settled => set_cond(
                        &mut st.conditions,
                        "PylonManaged",
                        Tristate::False,
                        "NotRegistered",
                        "pylond has no registration for the VM: it refused it (the VMM says why \
                         in the console log, `gxctl log`) or restarted since; restart the VM",
                    ),
                    Ok(pylon::PylondRegistration::NoPylond) => set_cond(
                        &mut st.conditions,
                        "PylonManaged",
                        Tristate::False,
                        "NoPylond",
                        "glidex-pylond isn't running on this node",
                    ),
                    Ok(pylon::PylondRegistration::NotListed) => {}
                    Err(e) => set_cond(
                        &mut st.conditions,
                        "PylonManaged",
                        Tristate::Unknown,
                        "PylondError",
                        e.to_string(),
                    ),
                }
            }
        } else if let Some(observed_vcpus) = observed.vcpu_count {
            let desired_vcpus = vm.spec.config.vcpu_count;
            let launched_max = st
                .instance
                .as_ref()
                .and_then(|i| i.launched_max_vcpus)
                .unwrap_or_else(|| vm.spec.config.effective_max_vcpus());
            let floor = 1;
            if observed_vcpus != desired_vcpus && (floor..=launched_max).contains(&desired_vcpus) {
                if guest != GuestState::Running {
                    set_cond(
                        &mut st.conditions,
                        "VcpuResizePending",
                        Tristate::True,
                        "GuestPaused",
                        "vCPU resize applies once the guest runs",
                    );
                } else {
                    let api = paths.api_socket.clone();
                    match blocking(move || d.resize_vcpus(&api, desired_vcpus)).await? {
                        Ok(()) => {
                            clear_cond(&mut st.conditions, "VcpuResizePending");
                        }
                        Err(e) => {
                            set_cond(
                                &mut st.conditions,
                                "VcpuResizePending",
                                Tristate::True,
                                "ResizeFailed",
                                e.to_string(),
                            );
                        }
                    }
                }
            } else {
                clear_cond(&mut st.conditions, "VcpuResizePending");
            }
        }

        st.phase = if guest == GuestState::Paused {
            VmPhase::Paused
        } else {
            VmPhase::Running
        };
        // A fork's guest runs: restored; it boots from its disks from now
        // on (spec/33 D12), and its restore directory goes.
        let restored = st.restore_pending && guest == GuestState::Running;
        if restored {
            st.restore_pending = false;
            let dir = crate::sandbox::checkpoint::fork_dir_of(
                self.db_path().parent().unwrap_or(std::path::Path::new("/")),
                &vm.id,
            );
            let _ = blocking(move || std::fs::remove_dir_all(dir)).await;
        }
        let post_fork_recheck = self.post_fork(vm, &mut st, restored, &mut events);
        let now = crate::tenancy::now();
        if let Some(inst) = st.instance.as_mut() {
            if now.saturating_sub(inst.launched_at) >= STABLE_SECS {
                st.restart_count = 0;
            }
            // The seed carried a root-partition grow and the guest booted
            // it: say so; the disk controller clears its flag (each
            // controller writes only its own object, §6.2).
            if guest == GuestState::Running
                && let Some(disk) = inst.growpart_disk.take()
            {
                st.seed_growpart_seq = inst.growpart_seq.take();
                self.queue.add(crate::controller::queue::Key::Disk(disk));
            }
        }
        st.launch_failures = 0;
        st.next_restart_at = None;

        // ---- 8. RestartRequired, Ready ------------------------------------------
        let launched = blocking(move || launched_spec(&paths)).await?;
        let restart_required = launched.as_ref().is_some_and(|l| {
            if vm.hypervisor() == HypervisorType::Pylon {
                let launched_max = l.config.effective_max_vcpus();
                let desired_max = vm.spec.config.effective_max_vcpus();
                if desired_max > launched_max {
                    return true;
                }
            }
            launch_relevant(l) != launch_relevant(&vm.spec)
        });
        if restart_required {
            set_cond(
                &mut st.conditions,
                "RestartRequired",
                Tristate::True,
                "ConfigChanged",
                "changes take effect at the next start",
            );
        } else if st
            .conditions
            .iter()
            .any(|c| c.kind == "RestartRequired" && c.reason == "ConfigChanged")
        {
            clear_cond(&mut st.conditions, "RestartRequired");
        }
        let converged = matches!(
            (vm.spec.power, st.phase),
            (PowerState::Running, VmPhase::Running) | (PowerState::Paused, VmPhase::Paused)
        ) && !st
            .conditions
            .iter()
            .any(|c| c.kind == "DevicesPending" && c.status == Tristate::True);
        if converged {
            set_cond(&mut st.conditions, "Ready", Tristate::True, "Converged", "");
        } else {
            set_cond(
                &mut st.conditions,
                "Ready",
                Tristate::False,
                "Progressing",
                format!(
                    "guest is {:?}, desired {}",
                    guest,
                    power_name(vm.spec.power)
                ),
            );
        }
        clear_cond(&mut st.conditions, "CrashLoopBackOff");
        self.write_status(&vm.id, vm.generation, st, events).await?;
        Ok(if converged {
            post_fork_recheck
        } else {
            Some(Duration::from_secs(2))
        })
    }

    /// A fork's post-fork hook (spec/33-agent-sandboxes.md D27, D28): set
    /// when its guest has just run (`restored`) from its checkpoint, then
    /// `done` on its agent's report or `timed_out` 60 s on, with an event
    /// each time. When to look again while it waits.
    fn post_fork(
        &self,
        vm: &Vm,
        st: &mut VmStatus,
        restored: bool,
        events: &mut Vec<Event>,
    ) -> Option<Duration> {
        use crate::models::PostFork;
        let f = vm.spec.fork_of.as_ref()?;
        let cur = match st.post_fork {
            None if restored => None,
            Some(PostFork::Pending) => Some((PostFork::Pending, st.post_fork_since)),
            _ => return None,
        };
        let agent = cur.is_some()
            || crate::sandbox::checkpoint::find(&self.database(), &f.checkpoint)
                .ok()
                .flatten()
                .is_some_and(|c| c.guest_agent);
        let reported = self.agents.take_report(&vm.id);
        let (next, since, recheck) =
            crate::sandbox::post_fork::next(cur, agent, reported, crate::tenancy::now());
        if st.post_fork != Some(next) {
            let (kind, reason, message) = match next {
                PostFork::NoAgent => (
                    EventKind::Normal,
                    "PostForkNone",
                    "its checkpoint's VM had no guest agent: its NICs stay held until nic-up",
                ),
                PostFork::Pending => (
                    EventKind::Normal,
                    "PostForkPending",
                    "waiting up to 60 s for its guest agent's post-fork hook",
                ),
                PostFork::Done => (
                    EventKind::Normal,
                    "PostForkDone",
                    "its guest agent ran the post-fork hook: its NICs are up",
                ),
                PostFork::TimedOut => (
                    EventKind::Warning,
                    "PostForkTimedOut",
                    "no post-fork hook from its guest agent in 60 s: its NICs stay held until nic-up",
                ),
            };
            events.push(Event::new("controller", kind, reason, message.to_string()));
        }
        st.post_fork = Some(next);
        st.post_fork_since = since;
        recheck
    }

    /// A running shared VM follows the CPUs dedicated VMs leave free on its
    /// node (spec/22-host-topology.md §8.1): the shim moves its threads when
    /// that set changes, back to every online CPU once no dedicated VM is
    /// left. Dedicated VMs keep the CPUs they launched on.
    async fn cpu_drift(&self, vm: &Vm, st: &mut VmStatus, events: &mut Vec<Event>) {
        if vm
            .status
            .placement
            .as_ref()
            .is_some_and(|p| !p.cpus.is_empty())
        {
            return;
        }
        let Some(inst) = st.instance.as_ref() else {
            return;
        };
        let want = self.local_shared_pool().await;
        if want == inst.cpu_affinity {
            return;
        }
        let cpus = if want.is_empty() {
            crate::hypervisor::online_cpus()
        } else {
            want.clone()
        };
        match shim_call(vm.paths().shim_socket.clone(), move |c| {
            c.set_affinity(&cpus)
        })
        .await
        {
            Ok(_) => {
                if let Some(i) = st.instance.as_mut() {
                    i.cpu_affinity = want;
                }
            }
            Err(e) => events.push(Event::new(
                "controller",
                EventKind::Warning,
                "CpuAffinityFailed",
                format!("moving its threads off dedicated CPUs: {e}"),
            )),
        }
    }

    /// §10.3: a live instance's ports, against what OVS has. An OVS port
    /// gone while its tap remains, or a vhost-user port gone, is re-added
    /// (`attach_vm_port` is idempotent, F5). A tap that is gone is not
    /// re-created: the hypervisor holds an fd to the old device, so a new
    /// one would be connected to nothing (`PortLost`, restart needed).
    async fn port_drift(
        &self,
        vm: &Vm,
        st: &mut VmStatus,
        events: &mut Vec<Event>,
    ) -> Result<(), VmManagerError> {
        let netd = self.netd.clone();
        let bridges = match blocking(move || {
            netd.call::<Vec<glidex_netd::proto::BridgeRecord>>(Op::ListBridges)
        })
        .await?
        {
            Ok(b) => b,
            Err(_) => return Ok(()), // netd away: nothing to compare with
        };
        let mut lost = Vec::new();
        for i in 0..st.nics.len() {
            let nic = st.nics[i].clone();
            let Some(port) = nic.port.clone() else {
                continue;
            };
            // A DPU port isn't on this host's OVS: netd restores it from
            // its own records (spec/31-dpu.md §7.4).
            if nic.backend == Some(glidex_dpu::Backend::Dpu) {
                continue;
            }
            let Ok(Some(net)) = self.networks.get(&nic.network) else {
                continue;
            };
            let live = bridges
                .iter()
                .find(|b| b.spec.name == net.bridge)
                .and_then(|b| b.live.as_ref());
            // There and up as asked: nothing to do. A NIC brought up (or
            // held down) since is attached again: netd sets its port's
            // state (spec/33 D14). One still held is attached again on
            // every pass, quietly: the hold is OpenFlow port state that
            // ovs-vswitchd forgets when it restarts (glidex#839).
            let wanted_down = vm
                .config()
                .networks
                .get(nic.nic_index as usize)
                .is_some_and(|a| a.down);
            // OVN's `br-int` has no bridge record (netd §11.3): there is no
            // knowing whether the port is there, but a NIC held down, or
            // brought up since, is still netd's to apply (glidex#840).
            let present = match live {
                Some(live) => live.ports.contains(&port),
                None if !nic.down && !wanted_down => continue,
                None => true,
            };
            let unchanged = match port_drift_step(present, nic.down, wanted_down) {
                PortDriftStep::Fine => {
                    st.nics[i].port_ok = true;
                    continue;
                }
                PortDriftStep::HoldAgain => true,
                PortDriftStep::Attach => false,
            };
            let tap = net.port_type == glidex_ovs::vm_port::VmPortKind::Tap;
            if tap && !std::path::Path::new("/sys/class/net").join(&port).exists() {
                st.nics[i].port_ok = false;
                lost.push(port);
                continue;
            }
            let Some(att) = vm.config().networks.get(nic.nic_index as usize) else {
                continue;
            };
            let spec = port_spec(
                &vm.id,
                &net,
                nic.nic_index,
                nic.mac.clone(),
                nic_queue_pairs(att.queue_pairs, net.port_type, vm.config().vcpu_count),
                att,
                false,
            );
            // Held down until now and asked up: bring its port up.
            let mut spec = spec;
            if nic.down && !wanted_down {
                spec.down = Some(false);
            }
            let _ports = self.ports_lock.lock().await;
            let netd = self.netd.clone();
            match blocking(move || netd.call::<AttachResult>(Op::AttachVmPort(spec))).await? {
                Ok(_) if unchanged => st.nics[i].port_ok = true,
                Ok(r) => {
                    st.nics[i].port_ok = true;
                    st.nics[i].metadata_index = r.metadata_index;
                    st.nics[i].down = wanted_down;
                    events.push(if present {
                        Event::new(
                            "controller",
                            EventKind::Normal,
                            if wanted_down { "NicHeldDown" } else { "NicUp" },
                            format!("NIC {} ({port})", nic.nic_index),
                        )
                    } else {
                        Event::new(
                            "controller",
                            EventKind::Warning,
                            "PortRestored",
                            format!("re-added {} to {}", port, net.bridge),
                        )
                    });
                }
                Err(e) => {
                    st.nics[i].port_ok = false;
                    events.push(Event::new(
                        "controller",
                        EventKind::Warning,
                        "PortRestoreFailed",
                        format!("{}: {}", port, e),
                    ));
                }
            }
        }
        if lost.is_empty() {
            if st
                .conditions
                .iter()
                .any(|c| c.kind == "NetworkReady" && c.reason == "PortLost")
            {
                set_cond(
                    &mut st.conditions,
                    "NetworkReady",
                    Tristate::True,
                    "Ready",
                    "",
                );
            }
        } else {
            let msg = format!(
                "tap {} is gone; restart the VM to get a new one",
                lost.join(", ")
            );
            if !st
                .conditions
                .iter()
                .any(|c| c.kind == "NetworkReady" && c.reason == "PortLost")
            {
                events.push(Event::new(
                    "controller",
                    EventKind::Warning,
                    "PortLost",
                    msg.clone(),
                ));
            }
            set_cond(
                &mut st.conditions,
                "NetworkReady",
                Tristate::False,
                "PortLost",
                msg.clone(),
            );
            set_cond(
                &mut st.conditions,
                "RestartRequired",
                Tristate::True,
                "PortLost",
                msg,
            );
        }
        Ok(())
    }

    /// Work off a deleted VM's finalizers and drop the record (§6.3). The
    /// instance is gone.
    pub(crate) async fn finalize_deletion(&self, vm: &Vm) -> Result<(), VmManagerError> {
        let has = |f: &str| vm.finalizers.iter().any(|x| x == f);
        // Ports and the VM's NAT reservations.
        if has(FINALIZER_PORTS) && (!vm.config().networks.is_empty() || !vm.status.nics.is_empty())
        {
            self.meter_final_sample().await;
            let _ports = self.ports_lock.lock().await;
            let netd = self.netd.clone();
            let id = vm.id.clone();
            match blocking(move || netd.call::<serde_json::Value>(Op::ReleaseVm { vm_id: id }))
                .await?
            {
                Ok(_) => {}
                // No ports to remove: netd being away only leaks a NAT
                // reservation, as before.
                Err(e) if vm.status.nics.is_empty() => {
                    tracing::warn!(vm_id = %vm.id, "glidex-netd release failed: {}", e)
                }
                Err(e) => return Err(e.into()),
            }
        }
        // Disks: what staging held let go first (a hyperstor volume can't
        // be deleted while attached), then the owned root disk's (and a
        // fork's clones') storage removed (unless kept), then claims cleared.
        if has(FINALIZER_DISKS) && !vm.status.staged_disks.is_empty() {
            let left = self.unstage_disks(&vm.id, &vm.status.staged_disks).await;
            if !left.is_empty() {
                return Err(ImageError::Busy(format!(
                    "VM {}'s disks couldn't be detached yet: {}",
                    vm.name,
                    left.join(", ")
                ))
                .into());
            }
        }
        // A create still running on one of its disks would write the disk
        // back after it went: wait for it (spec/24-storage.md S29).
        if has(FINALIZER_DISKS) {
            let c = vm.config();
            if let Some(id) = c
                .root_disk
                .iter()
                .chain(c.data_disks.iter())
                .find(|id| self.images.busy_op(id) == Some("create"))
            {
                return Err(ImageError::Busy(format!(
                    "VM {}'s disk {id} is still being created; deleted once that attempt ends",
                    vm.name
                ))
                .into());
            }
        }
        // Its folder, before the record that names it (spec/39-vm-folders.md
        // §3): not there now, this is tried again.
        if has(FINALIZER_RUNTIME) {
            self.remove_folder(vm).await?;
        }
        let mut detach = Vec::new();
        let mut owned = Vec::new();
        if has(FINALIZER_DISKS) {
            let c = vm.config();
            let mut ids: Vec<&String> = c.root_disk.iter().chain(c.data_disks.iter()).collect();
            if let Some(i) = &vm.status.instance {
                ids.extend(i.disks.iter());
            }
            // A disk detached while running keeps its claim after the
            // instance is gone too, until the disk controller next sees it.
            let claimed = self.attached_disk_ids(&vm.id);
            ids.extend(claimed.iter());
            ids.sort();
            ids.dedup();
            for id in ids {
                let Ok(mut d) = self.images.get_disk(id) else {
                    continue;
                };
                // A fork's clones, data disks too, are its own: left
                // behind, they would keep its checkpoint's snapshots.
                let fork_clone = vm.spec.fork_of.is_some()
                    && d.owner.as_deref() == Some(vm.id.as_str())
                    && matches!(d.origin, crate::images::DiskOrigin::Fork { .. });
                let own = has(FINALIZER_OWNED_DISK)
                    && (fork_clone || (c.owns_root_disk && Some(id) == c.root_disk.as_ref()));
                let works_on = self.is_local_disk(&d);
                // Purged from the trash too, here or by its worker (S46).
                if own && has(FINALIZER_PURGE_OWNED_DISKS) {
                    d.purge = true;
                }
                match disk_on_vm_delete(&mut d, &vm.id, own, works_on) {
                    DiskOnDelete::Delete => owned.push(d),
                    DiskOnDelete::Put => detach.push(d),
                    DiskOnDelete::Untouched => {}
                }
            }
        }
        // Their storage goes before their records (spec/24-storage.md S43).
        // The VM's recorded deletion is what makes that safe: it is never
        // taken back, and after a crash here this runs again and finds the
        // storage gone. One try: a disk whose storage can't be removed now
        // is left to the disk controller, and doesn't hold the VM.
        let mut busy = Vec::new();
        let mut stuck = Vec::new();
        for mut d in std::mem::take(&mut owned) {
            // Moving onto hyperstor, it has a volume there too, which only
            // its record names: the move ends first (spec/24-storage.md
            // §8.6), and then the disk controller deletes the disk.
            if d.moves_onto_volume() {
                d.deletion_requested_at.get_or_insert(crate::tenancy::now());
                detach.push(d);
                continue;
            }
            busy.push(self.images.begin(&d.id, "delete")?);
            let (images, disk) = (self.images.clone(), d.clone());
            match blocking(move || images.remove_disk_storage(&disk)).await? {
                Ok(()) => owned.push(d),
                Err(e) => {
                    d.deletion_requested_at.get_or_insert(crate::tenancy::now());
                    stuck.push((d.id.clone(), e.to_string()));
                    detach.push(d);
                }
            }
        }
        let ev_key = event_key("vm", &vm.id);
        {
            let mut vms = self.vms.write().await;
            match self.store.commit(Commit {
                delete_vm: Some(&vm.id),
                put_disks: detach.iter().collect(),
                delete_disks: owned.iter().map(|d| d.id.as_str()).collect(),
                ..Default::default()
            }) {
                Ok(()) => {}
                // The server asked and the VM's node both finish a stopped
                // VM's deletion, and the other was first. Its write settled
                // the disks; one it left to its worker is that disk's
                // controller's to delete.
                Err(crate::store::PersistenceError::VmNotFound(_)) => {
                    detach.append(&mut owned);
                }
                Err(e) => return Err(e.into()),
            }
            vms.remove(&vm.id);
        }
        let _ = self.store.delete_events(&ev_key);
        // As the store has them, not as written above: a disk's worker may
        // have deleted its record since, or the other server settled it.
        let ids: Vec<String> = detach.iter().map(|d| d.id.clone()).collect();
        self.images.sync_keys(crate::store::TableId::Disks, &ids);
        for d in &owned {
            self.images.uncache_disk(&d.id);
        }
        drop(busy);
        for (id, why) in stuck {
            // Not in the write above: a VM's node may ask its disk's
            // deletion there and nothing more (cluster/sync.rs).
            if let Err(e) = self.record_delete_failed(&id, why) {
                tracing::warn!(disk = %id, "recording why the disk is still there: {e}");
            }
            self.queue.add(Key::Disk(id));
        }
        if has(FINALIZER_RUNTIME) {
            let _ = std::fs::remove_file(self.firmware_vars_path(&vm.id));
            crate::paths::remove_vm_dir(&vm.id);
            self.folders_written.lock().unwrap().remove(&vm.id);
            // Its unit's block devices (S18); under /run, so a stord that is
            // away only leaves one until the next boot.
            let id = vm.id.clone();
            if let Ok(Err(e)) =
                blocking(move || crate::datastore::lvm::allow_devices(&id, Vec::new())).await
            {
                tracing::warn!(vm_id = %vm.id, "removing the VM unit's devices: {}", e);
            }
        }
        self.notify_changed();
        tracing::info!(vm_id = %vm.id, name = %vm.name, "VM deleted");
        Ok(())
    }

    /// Queue `id` for its controller (also used by the API after writes).
    pub fn enqueue_vm(&self, id: &str) {
        self.queue.add(Key::Vm(id.to_string()));
    }
}

/// What deleting a VM does to one of its disks.
#[derive(Debug, PartialEq)]
enum DiskOnDelete {
    /// This node removes its file, and its record goes with the VM's.
    Delete,
    /// Its record is written with the VM's deletion.
    Put,
    /// Not the VM's to change, or nothing to change.
    Untouched,
}

/// The VM's claim on disk `d` goes (D11). The VM's own root disk is deleted
/// by this node when it works on it; else (a hyperstor disk's worker is a
/// server, S22) its deletion is asked of its worker, as the API asks it. A
/// kept disk outlives its VM: it is no one's now.
fn disk_on_vm_delete(
    d: &mut crate::images::Disk,
    vm: &str,
    own: bool,
    works_on: bool,
) -> DiskOnDelete {
    if d.attached_to.as_deref().is_some_and(|a| a != vm) {
        return DiskOnDelete::Untouched;
    }
    let before = d.clone();
    d.attached_to = None;
    if own {
        if works_on {
            return DiskOnDelete::Delete;
        }
        d.deletion_requested_at.get_or_insert(crate::tenancy::now());
    } else if d.owner.as_deref() == Some(vm) {
        d.owner = None;
    }
    if *d == before {
        DiskOnDelete::Untouched
    } else {
        DiskOnDelete::Put
    }
}

/// The vsock CID `config`'s launch holds on the host: QEMU's, never Cloud
/// Hypervisor's (`crate::vsock`).
fn host_cid(config: &crate::models::VmConfig) -> Option<u32> {
    config
        .vsock
        .as_ref()
        .filter(|v| v.socket.is_none())
        .map(|v| v.cid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_problems_are_errors_since_launch_or_a_device_gone() {
        let base: std::collections::BTreeMap<String, u64> =
            [("0000:87:00.0".to_string(), 2)].into();
        let devs = vec![
            "/sys/bus/pci/devices/0000:87:00.0".to_string(),
            "0000:90:00.0".to_string(),
        ];
        // Errors from before the launch don't count.
        let p = device_problems(&devs, &base, |_| true, |_| Some(2));
        assert_eq!(
            p,
            vec!["0000:90:00.0 had 2 uncorrectable PCIe errors since the VM started"]
        );
        let p = device_problems(&devs, &base, |a| a != "0000:87:00.0", |_| Some(0));
        assert_eq!(p, vec!["0000:87:00.0 is gone from the PCI bus"]);
        assert!(device_problems(&devs, &base, |_| true, |_| None).is_empty());
    }

    #[test]
    fn conditions_track_transitions() {
        let mut c = Vec::new();
        set_cond(&mut c, "Ready", Tristate::False, "Progressing", "a");
        let t0 = c[0].last_transition_at;
        set_cond(&mut c, "Ready", Tristate::False, "Progressing", "b");
        assert_eq!(
            (c.len(), c[0].message.as_str(), c[0].last_transition_at),
            (1, "b", t0)
        );
        set_cond(&mut c, "Ready", Tristate::True, "Converged", "");
        assert_eq!(c[0].reason, "Converged");
        clear_cond(&mut c, "Ready");
        assert!(c.is_empty());
    }

    #[test]
    fn crash_backoff_is_10s_doubling_to_5min() {
        assert_eq!(
            [1, 2, 3, 5, 6, 30].map(crash_delay),
            [10, 20, 40, 160, 300, 300]
        );
    }

    #[test]
    fn passthrough_gives_the_hypervisor_longer_to_answer() {
        assert_eq!(
            ready_timeout_secs(30, 16384, &[]),
            30,
            "no devices: the base"
        );
        // prism2's ch1k: 4 GiB, a ConnectX-6 (one 32 MiB BAR) and an A100
        // (16 MiB, 64 GiB, 32 MiB). It answered after 31 s.
        assert_eq!(ready_timeout_secs(30, 4096, &[32, 65_584]), 30 + 4 + 33);
        // A part GiB counts whole.
        assert_eq!(ready_timeout_secs(30, 1536, &[32]), 30 + 2 + 1);
        // Eight A100s and 1 TiB: capped.
        assert_eq!(ready_timeout_secs(30, 1 << 20, &[65_584; 8]), 900);
    }

    #[test]
    fn memory_bars_are_read_from_sysfs() {
        // An A100: BARs 0, 1 and 3, an expansion ROM, and an empty SR-IOV BAR.
        let a100 = "\
0x00000000f3000000 0x00000000f3ffffff 0x0000000000040200
0x0000022000000000 0x0000022fffffffff 0x000000000014220c
0x0000000000000000 0x0000000000000000 0x0000000000000000
0x0000023420000000 0x0000023421ffffff 0x000000000014220c
0x0000000000000000 0x0000000000000000 0x0000000000000000
0x000000000000e000 0x000000000000e07f 0x0000000000040101
0x00000000f2000000 0x00000000f207ffff 0x0000000000046200
0x0000000000000000 0x0000000000000000 0x0000000000000000
";
        assert_eq!(
            mem_bar_mib(a100),
            16 + 65_536 + 32,
            "I/O ports and the ROM don't count"
        );
        assert_eq!(mem_bar_mib(""), 0);
    }

    /// spec/14-clustering.md §4.1 / C0: an idle VM causes no store write across
    /// ten resync rounds.
    #[tokio::test]
    async fn an_unchanged_status_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VmManager::with_db_path(dir.path().join("glidex.db")).unwrap();
        let config: crate::models::VmConfig = serde_json::from_value(serde_json::json!({
            "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": "", "firmware_path": "/f.fd"
        }))
        .unwrap();
        let vm = manager.create_vm("idle".into(), config).await.unwrap();
        let cur = manager.get_vm(&vm.id).await.unwrap();
        // The first write stamps `last_reconciled_at`.
        manager
            .write_status(&vm.id, cur.generation, cur.status.clone(), vec![])
            .await
            .unwrap();
        let db = manager.database();
        let before = db.revision();
        for _ in 0..10 {
            let cur = manager.get_vm(&vm.id).await.unwrap();
            manager
                .write_status(&vm.id, cur.generation, cur.status.clone(), vec![])
                .await
                .unwrap();
        }
        assert_eq!(db.revision(), before, "ten idle rounds wrote to the store");
        // D27: a condition cleared and set again with the same status, or a
        // change only to its message, waits for the stamp.
        let cond = |status: Tristate, message: &str, at: u64| Condition {
            kind: "HypervisorReachable".into(),
            status,
            reason: "Reachable".into(),
            message: message.into(),
            last_transition_at: at,
        };
        let mut st = manager.get_vm(&vm.id).await.unwrap().status;
        st.conditions = vec![cond(Tristate::True, "", 1)];
        manager
            .write_status(&vm.id, vm.generation, st, vec![])
            .await
            .unwrap();
        let before = db.revision();
        for (i, message) in ["", "", "a new message"].into_iter().enumerate() {
            let mut st = manager.get_vm(&vm.id).await.unwrap().status;
            st.conditions = vec![cond(Tristate::True, message, 100 + i as u64)];
            manager
                .write_status(&vm.id, vm.generation, st, vec![])
                .await
                .unwrap();
        }
        assert_eq!(db.revision(), before, "condition bookkeeping wrote");
        let stored = manager.get_vm(&vm.id).await.unwrap().status;
        assert_eq!(stored.conditions[0].last_transition_at, 1);
        // A condition's status change is written at once.
        let mut st = stored;
        st.conditions = vec![cond(Tristate::False, "", 200)];
        manager
            .write_status(&vm.id, vm.generation, st, vec![])
            .await
            .unwrap();
        assert_eq!(db.revision(), before + 1);
        let before = db.revision();
        // A real change is written.
        let mut changed = manager.get_vm(&vm.id).await.unwrap().status;
        changed.never_started = !changed.never_started;
        manager
            .write_status(&vm.id, vm.generation, changed, vec![])
            .await
            .unwrap();
        assert_eq!(db.revision(), before + 1);
    }

    /// A disk detached while its VM ran keeps the VM's claim (D11); if the
    /// VM is deleted before anything releases it, the deletion does.
    #[tokio::test]
    async fn deleting_a_vm_releases_disks_detached_while_it_ran() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VmManager::with_db_path(dir.path().join("glidex.db")).unwrap();
        let config: crate::models::VmConfig = serde_json::from_value(serde_json::json!({
            "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": "", "firmware_path": "/f.fd"
        }))
        .unwrap();
        let vm = manager.create_vm("gone".into(), config).await.unwrap();
        let disk = |id: &str, owner: Option<&str>| -> crate::images::Disk {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "format": "raw", "size_bytes": 1 << 20,
                "origin": {"kind": "blank"}, "created_at": 0,
                "attached_to": vm.id, "owner": owner,
            }))
            .unwrap()
        };
        // In no spec of the VM: one detached while it ran, one a root disk
        // it was made with and keeps (keep_disk).
        manager.images.put_disk(&disk("detached", None)).unwrap();
        manager
            .images
            .put_disk(&disk("kept", Some(&vm.id)))
            .unwrap();
        assert!(manager.delete_vm(&vm.id).await.unwrap());
        for id in ["detached", "kept"] {
            let d = manager.images.get_disk(id).unwrap();
            assert_eq!((d.attached_to, d.owner), (None, None), "{id}");
        }
    }

    /// Two servers can finish one VM's deletion at once: the one asked, and
    /// the VM's node. The one that comes second, still with the VM and its
    /// disk in its cache, leaves the store as the first left it: the disk
    /// isn't written back, nor is one still to be deleted by its worker
    /// dropped from the cache.
    #[tokio::test]
    async fn a_vms_deletion_finished_twice_leaves_its_disk_as_the_first_did() {
        let dir = tempfile::tempdir().unwrap();
        let manager = VmManager::with_db_path(dir.path().join("glidex.db")).unwrap();
        let config: crate::models::VmConfig = serde_json::from_value(serde_json::json!({
            "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": "", "firmware_path": "/f.fd"
        }))
        .unwrap();
        // `first_asked`: the first server left the disk to its worker;
        // else it deleted the disk's record.
        for (works_here, first_asked) in [(false, false), (true, true), (true, false)] {
            let mut vm = manager
                .create_vm("twice".into(), config.clone())
                .await
                .unwrap();
            vm.finalizers = FINALIZERS.iter().map(|f| f.to_string()).collect();
            vm.spec.config.root_disk = Some("root".into());
            vm.spec.config.owns_root_disk = true;
            let mut disk: crate::images::Disk = serde_json::from_value(serde_json::json!({
                "id": "root", "name": "root", "format": "raw", "size_bytes": 1 << 20,
                "origin": {"kind": "blank"}, "created_at": 0,
                "attached_to": vm.id, "owner": vm.id,
            }))
            .unwrap();
            if !works_here {
                disk.node = Some("elsewhere".into());
            }
            manager.images.put_disk(&disk).unwrap();
            // The first server's write, not yet in this one's caches.
            let mut asked = disk.clone();
            asked.attached_to = None;
            asked.deletion_requested_at = Some(1);
            manager
                .store
                .commit(Commit {
                    delete_vm: Some(&vm.id),
                    put_disks: first_asked.then_some(&asked).into_iter().collect(),
                    delete_disks: if first_asked { vec![] } else { vec!["root"] },
                    ..Default::default()
                })
                .unwrap();
            assert!(manager.images.get_disk("root").is_ok());

            manager.finalize_deletion(&vm).await.unwrap();
            assert!(manager.vm(&vm.id).await.is_none());
            let (stored, _) =
                crate::store::stored_disk_and_failure(&manager.store.database(), "root", 0)
                    .unwrap();
            let want = first_asked.then_some(asked);
            assert_eq!(stored, want, "stored, works here: {works_here}");
            assert_eq!(
                manager.images.get_disk("root").ok(),
                want,
                "cached, works here: {works_here}"
            );
        }
    }

    /// A deleted VM goes though its own disk's storage can't be removed:
    /// the disk stays, let go and being deleted, with why, and goes once
    /// its storage does (S43, #994). In the normal case both go at once.
    #[tokio::test]
    async fn a_vm_goes_though_its_disks_storage_cant_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let m = VmManager::with_db_path(dir.path().join("glidex.db")).unwrap();
        let config: crate::models::VmConfig = serde_json::from_value(serde_json::json!({
            "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": "", "firmware_path": "/f.fd"
        }))
        .unwrap();
        for stuck in [false, true] {
            // The same name each time: the last one's is free again.
            let mut vm = m.create_vm("own".into(), config.clone()).await.unwrap();
            vm.finalizers = FINALIZERS.iter().map(|f| f.to_string()).collect();
            vm.spec.config.root_disk = Some("own-root".into());
            vm.spec.config.owns_root_disk = true;
            let disk: crate::images::Disk = serde_json::from_value(serde_json::json!({
                "id": "own-root", "name": "own-root", "format": "raw", "size_bytes": 1 << 20,
                "origin": {"kind": "blank"}, "created_at": 0,
                "attached_to": vm.id, "owner": vm.id,
            }))
            .unwrap();
            m.images.put_disk(&disk).unwrap();
            let path = m.images.disk_path(&disk);
            if stuck {
                // A file can't be removed where a directory is.
                std::fs::create_dir_all(&path).unwrap();
            } else {
                std::fs::write(&path, b"data").unwrap();
            }

            m.finalize_deletion(&vm).await.unwrap();
            assert!(m.vm(&vm.id).await.is_none(), "the VM went, stuck: {stuck}");
            if !stuck {
                assert!(m.images.get_disk("own-root").is_err());
                assert!(!path.exists());
                continue;
            }
            let d = m.images.get_disk("own-root").unwrap();
            assert_eq!(d.attached_to, None);
            assert!(d.deletion_requested_at.is_some());
            assert!(
                crate::controller::disk::delete_failed(&d),
                "{:?}",
                d.conditions
            );
            std::fs::remove_dir(&path).unwrap();
            std::fs::write(&path, b"data").unwrap();
            m.reconcile_disk("own-root").await.unwrap();
            assert!(m.images.get_disk("own-root").is_err(), "then the disk did");
            assert!(!path.exists());
        }
    }

    /// The root disk a deleted VM owns goes with it where this node works
    /// on it; elsewhere (a hyperstor disk's worker, S22) its worker is asked
    /// to delete it. Nothing is written for a disk with nothing to change.
    #[test]
    fn a_deleted_vms_disks_are_deleted_asked_released_or_left() {
        let disk = |attached: Option<&str>, owner: Option<&str>| -> crate::images::Disk {
            serde_json::from_value(serde_json::json!({
                "id": "d", "name": "d", "format": "raw", "size_bytes": 1 << 20,
                "origin": {"kind": "blank"}, "created_at": 0,
                "attached_to": attached, "owner": owner,
            }))
            .unwrap()
        };
        let mut d = disk(Some("vm"), Some("vm"));
        assert_eq!(
            disk_on_vm_delete(&mut d, "vm", true, true),
            DiskOnDelete::Delete
        );

        let mut d = disk(Some("vm"), Some("vm"));
        assert_eq!(
            disk_on_vm_delete(&mut d, "vm", true, false),
            DiskOnDelete::Put
        );
        assert!(d.deletion_requested_at.is_some());
        assert_eq!(
            (d.attached_to.as_deref(), d.owner.as_deref()),
            (None, Some("vm"))
        );

        let mut d = disk(Some("vm"), Some("vm"));
        assert_eq!(
            disk_on_vm_delete(&mut d, "vm", false, false),
            DiskOnDelete::Put
        );
        assert_eq!(
            (d.attached_to, d.owner, d.deletion_requested_at),
            (None, None, None)
        );

        let mut d = disk(None, None);
        assert_eq!(
            disk_on_vm_delete(&mut d, "vm", false, false),
            DiskOnDelete::Untouched
        );
        let mut d = disk(Some("other"), Some("vm"));
        assert_eq!(
            disk_on_vm_delete(&mut d, "vm", true, false),
            DiskOnDelete::Untouched
        );
    }

    #[test]
    fn launch_relevant_counts_the_kernel() {
        let spec: VmSpec = serde_json::from_value(serde_json::json!({
            "config": {
                "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r",
                "kernel_args": "", "kernel_image": "k1",
            }
        }))
        .unwrap();
        let mut other = spec.clone();
        other.config.kernel_image = Some("k2".into());
        assert_ne!(launch_relevant(&spec), launch_relevant(&other));
        let mut follow = spec.clone();
        follow.config.kernel_from_disk = true;
        assert_ne!(launch_relevant(&spec), launch_relevant(&follow));
    }

    /// A port held down is held again on every pass, as ovs-vswitchd
    /// forgets it on a restart (glidex#839); one up as asked is left alone;
    /// one gone or changed is attached again.
    #[test]
    fn a_held_down_port_is_held_again_on_every_pass() {
        use super::{PortDriftStep::*, port_drift_step};
        assert_eq!(port_drift_step(true, true, true), HoldAgain);
        assert_eq!(port_drift_step(true, false, false), Fine);
        assert_eq!(port_drift_step(true, true, false), Attach);
        assert_eq!(port_drift_step(true, false, true), Attach);
        assert_eq!(port_drift_step(false, false, false), Attach);
        assert_eq!(port_drift_step(false, true, true), Attach);
    }

    /// A NIC held down or brought up applies live, through its port: no
    /// restart for it; another network change still needs one (spec/33
    /// D14).
    #[test]
    fn a_nic_held_down_or_up_needs_no_restart() {
        let spec: VmSpec = serde_json::from_value(serde_json::json!({
            "config": {
                "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": "",
                "networks": [{ "network": "lab", "down": true }],
            }
        }))
        .unwrap();
        assert!(spec.config.networks[0].down);
        let mut up = spec.clone();
        up.config.networks[0].down = false;
        assert_eq!(launch_relevant(&spec), launch_relevant(&up));
        let mut moved = spec.clone();
        moved.config.networks[0].network = "other".into();
        assert_ne!(launch_relevant(&spec), launch_relevant(&moved));
    }

    #[test]
    fn launch_relevant_elastic_vs_fixed() {
        let fixed_spec: VmSpec = serde_json::from_value(serde_json::json!({
            "config": {
                "vcpu_count": 2,
                "mem_size_mib": 1024,
                "rootfs_path": "/r",
                "kernel_args": "",
            }
        }))
        .unwrap();

        let mut fixed_spec_changed = fixed_spec.clone();
        fixed_spec_changed.config.vcpu_count = 4;
        assert_ne!(
            launch_relevant(&fixed_spec),
            launch_relevant(&fixed_spec_changed),
            "changing vcpu_count on fixed VM must change launch_relevant"
        );

        let elastic_spec: VmSpec = serde_json::from_value(serde_json::json!({
            "config": {
                "vcpu_count": 2,
                "min_vcpus": 1,
                "max_vcpus": 8,
                "mem_size_mib": 1024,
                "rootfs_path": "/r",
                "kernel_args": "",
            }
        }))
        .unwrap();

        let mut elastic_spec_resized = elastic_spec.clone();
        elastic_spec_resized.config.vcpu_count = 6;
        assert_eq!(
            launch_relevant(&elastic_spec),
            launch_relevant(&elastic_spec_resized),
            "changing vcpu_count within elastic range must NOT change launch_relevant"
        );

        let pylon_spec: VmSpec = serde_json::from_value(serde_json::json!({
            "config": {
                "hypervisor": "pylon",
                "vcpu_count": 4,
                "min_vcpus": 1,
                "max_vcpus": 4,
                "cpu_weight": 100,
                "mem_size_mib": 1024,
                "rootfs_path": "/r",
                "kernel_args": "",
            }
        }))
        .unwrap();

        let mut pylon_spec_scaled = pylon_spec.clone();
        pylon_spec_scaled.config.min_vcpus = Some(2);
        pylon_spec_scaled.config.cpu_weight = Some(250);
        assert_eq!(
            launch_relevant(&pylon_spec),
            launch_relevant(&pylon_spec_scaled),
            "changing min_vcpus or cpu_weight on Pylon VM must NOT change launch_relevant"
        );
    }

    /// A netd in `run_dir` that answers `acs_above` with the topology
    /// tests' tree before glidex sets anything, and sends on the ports of
    /// each `switch_p2p`. Other ops get an error.
    fn switch_p2p_netd(run_dir: &std::path::Path) -> std::sync::mpsc::Receiver<Vec<String>> {
        use glidex_netd::proto::{ErrorBody, PROTOCOL_VERSION, Request, Response};
        use std::io::{BufRead, Write};
        let listener = std::os::unix::net::UnixListener::bind(
            run_dir.join(glidex_netd::proto::FULL_SOCKET_NAME),
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(mut s) = s else { return };
                let lines = std::io::BufReader::new(s.try_clone().unwrap()).lines();
                for line in lines.map_while(Result::ok) {
                    let req: Request = serde_json::from_str(&line).unwrap();
                    let resp = match req.op {
                        Op::Hello { .. } => Response::ok(
                            req.id,
                            serde_json::json!({ "protocol": PROTOCOL_VERSION, "netd_version": "test" }),
                        ),
                        Op::AcsAbove { .. } => Response::ok(
                            req.id,
                            serde_json::to_value(crate::topology::tests::dt_off_report()).unwrap(),
                        ),
                        Op::SwitchP2p { ports } => {
                            let _ = tx.send(ports);
                            Response::ok(req.id, serde_json::json!({}))
                        }
                        op => Response::err(req.id, ErrorBody::new("unknown_op", op.name())),
                    };
                    writeln!(s, "{}", serde_json::to_string(&resp).unwrap()).unwrap();
                }
            }
        });
        rx
    }

    /// spec/22-host-topology.md H34, §5.3b: a launch has netd set Direct
    /// Translated P2P for the VM's trusted pair before the guest starts,
    /// a report keeps it while the VM runs, and the VM's exit puts it
    /// back. Without a `switch_p2p` pool netd isn't asked.
    #[tokio::test(flavor = "multi_thread")]
    async fn switch_local_p2p_is_set_at_launch_and_put_back_at_exit() {
        const GPU: &str = "0000:87:00.0";
        const NIC: &str = "0000:88:00.0";
        let dir = tempfile::tempdir().unwrap();
        let sent = switch_p2p_netd(dir.path());
        let next = || {
            sent.recv_timeout(Duration::from_secs(10))
                .expect("no switch_p2p sent")
        };
        let manager = VmManager::with_db_path_and_netd(
            dir.path().join("glidex.db"),
            crate::network::Netd::new(dir.path()),
        )
        .unwrap();
        manager
            .switch_p2p_tree
            .set(crate::topology::tests::dt_off_tree())
            .unwrap();
        let config: crate::models::VmConfig = serde_json::from_value(serde_json::json!({
            "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": "", "firmware_path": "/f.fd"
        }))
        .unwrap();
        let mut vm = manager.create_vm("p2p".into(), config).await.unwrap();
        vm.status.placement = Some(
            serde_json::from_value(serde_json::json!({
                "node": manager.local_node_id(), "at": 0,
                "pool_devices": [
                    { "pool": "gpus", "address": GPU },
                    { "pool": "nics", "address": NIC },
                ],
            }))
            .unwrap(),
        );

        let mut config = vm.config().clone();
        manager.ready_devices(&vm, &mut config).await;
        assert_eq!(
            config.vfio_devices,
            [GPU, NIC].map(|a| format!("/sys/bus/pci/devices/{a}"))
        );
        assert!(
            sent.try_recv().is_err(),
            "netd asked without a switch_p2p pool"
        );

        let pool = |name: &str, address: &str, switch_p2p: bool| -> crate::config::PciPool {
            serde_json::from_value(serde_json::json!({
                "name": name, "match": { "addresses": [address] }, "switch_p2p": switch_p2p,
            }))
            .unwrap()
        };
        let mut cfg = crate::config::Config::default();
        cfg.pci.pools = vec![pool("gpus", GPU, false), pool("nics", NIC, true)];
        manager.configure(&cfg);
        let mut config = vm.config().clone();
        manager.ready_devices(&vm, &mut config).await;
        assert_eq!(next(), ["0000:82:01.0"], "the trusted NIC's port only");

        // Running: a report keeps it.
        let inst: InstanceRef = serde_json::from_value(serde_json::json!({
            "instance_id": "i", "runner": { "kind": "detached" }, "boot_id": "b",
            "launched_generation": vm.generation, "launched_at": 0,
            "vfio_devices": config.vfio_devices,
        }))
        .unwrap();
        vm.status.instance = Some(inst.clone());
        manager.vms.write().await.insert(vm.id.clone(), vm.clone());
        manager.sync_switch_p2p(None, None).await;
        assert_eq!(next(), ["0000:82:01.0"]);

        manager
            .finish_exit(&vm, vm.status.clone(), inst, None, "b", Vec::new())
            .await
            .unwrap();
        assert!(next().is_empty(), "the exit put it back");
    }
}
