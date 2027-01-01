# Pylon and CPU elasticity

Status: **P0–P7 built** (§11; P4's host e2e not run yet), and P22–P25.
P7's sharing by weight failed in Pylon (§11). Extends
[04-hypervisors.md](04-hypervisors.md) (drivers, command lines, live resize),
[22-host-topology.md](22-host-topology.md) (CPU policies, reserved CPUs,
scheduler), [03-data-model.md](03-data-model.md) (`VmConfig`, `HypervisorType`),
[12-reconciliation.md](12-reconciliation.md) (live vCPU drift, VM sandbox) and
[05-installer.md](05-installer.md).

A VM in glidex today gets a fixed `vcpu_count` at launch, with one of two
CPU policies ([22-host-topology.md](22-host-topology.md) H6):

- `cpu_policy: shared`: every vCPU thread floats over the host's
  shareable CPUs under Linux EEVDF (`sched_fair`). When two VMs burst on
  the same physical CPU, the host time-slices their vCPU threads, causing
  lock-holder preemption, IPI spin wait and cache thrashing.
- `cpu_policy: dedicated`: each vCPU owns a physical CPU exclusively.
  There is no double-scheduling tax, but idle cores sit unused and a VM
  cannot burst beyond its static allocation.

Changing `vcpu_count` on a running VM always sets `RestartRequired=True`
([03-data-model.md](03-data-model.md)) and waits for a reboot, even though all
three hypervisor backends can change a running guest's active CPU count.

This document makes two changes:

1. **Generalized CPU elasticity across all hypervisors (§3–§5):** a VM
   can specify `min_vcpus`, `max_vcpus` and `cpu_weight` alongside
   `vcpu_count`. On **Pylon**, the guest and `pylond` scale active
   physical cores between `min_vcpus` (`0..=max_vcpus`) and `max_vcpus`
   autonomously in ~3–6 µs. On **Cloud Hypervisor** and **QEMU**, the
   same fields configure hotpluggable vCPU slots (`boot=vcpu_count,
   max=max_vcpus`), apply `cpu_weight` through cgroup v2 `cpu.weight`,
   and actuate live `vcpu_count` edits through **ACPI CPU hotplug**
   (`PUT /vm.resize` on Cloud Hypervisor, QMP `device_add` / `device_del`
   on QEMU) without restarting the VM.
2. **Pylon (`HypervisorType::Pylon`) as a third hypervisor backend
   (§6–§9):** integrates `CMKL-APEX/pylon` (the Pylon VMM binary,
   `pylond` node arbiter daemon and `scx_pylon` `sched_ext` BPF
   dispatcher) into glidex's driver trait, shim allowlist, systemd
   sandbox, node discovery, scheduler and installer.

## 1. Scope

- **In:**
  - Generalized elasticity fields (`min_vcpus`, `max_vcpus`,
    `cpu_weight`) on `VmConfig` and the REST, RPC, CLI and UI layers.
  - Live vCPU resize (`HypervisorDriver::resize_vcpus`) in the VM
    controller for running VMs when `vcpu_count` changes within
    `[min_vcpus, max_vcpus]`.
  - `HypervisorType::Pylon` (`pylon` binary), its `--pylon` launch
    arguments, 8 KiB shared control page (`PylonSharedPage`), and
    `ChClient` reuse.
  - Host arbiter daemon (`glidex-pylond.service`) and `scx_pylon` BPF
    scheduler lifecycle, core pool partitioning with
    [22-host-topology.md](22-host-topology.md), and fallback when Pylon or
    `sched_ext` is unavailable on a host.
  - Quotas and metering for elastic VMs.
- **Out:**
  - Guest kernel driver internals (`pv-pylon` Linux kmod and Asterinas
    `ostd` hooks live in `CMKL-APEX/pylon`).
  - Live memory resize (virtio-mem / ACPI memory hotplug).
  - Cross-host live migration of Pylon VMs: 32-live-migration.md LM9
    (decisions 29–34).

## 2. Decisions

| # | Topic | Decision | Reason |
|---|---|---|---|
| P1 | Generalized parameters | `VmConfig` gains `min_vcpus: Option<u8>`, `max_vcpus: Option<u8>` and `cpu_weight: Option<u32>` (1..=10000, default 100). They are valid on **every** hypervisor (`pylon`, `cloudhypervisor`, `qemu`). When omitted, `min_vcpus = max_vcpus = vcpu_count` and `cpu_weight = 100`. | Callers express workload elasticity once (`min_vcpus`, `max_vcpus`, `cpu_weight`); the backend chooses the actuation mechanism (µs shared-memory parking on Pylon, 10–100 ms ACPI hotplug + cgroup v2 weight on Cloud Hypervisor and QEMU). |
| P2 | Actuation per backend | On `pylon`, all `max_vcpus` are created at boot (`--cpus boot=max,max=max`), `vcpu_id >= vcpu_count` start parked in the VMM (`initial_active_vcpus=vcpu_count`), and `pylond` scales active cores in `[min_vcpus, max_vcpus]` by guest demand and `cpu_weight`. On `cloudhypervisor` and `qemu`, the guest boots with `vcpu_count` online CPUs and `max_vcpus` ACPI slots; `PATCH` of `vcpu_count` within `[min_vcpus, max_vcpus]` resizes live over the hypervisor API without setting `RestartRequired`. | Pylon avoids ACPI `stop_machine` overhead by parking already-online vCPUs in the VMM; stock Cloud Hypervisor and QEMU have no shared-page park loop, so ACPI hotplug + cgroup weight is their native mechanism. |
| P3 | Scale-to-zero (`min_vcpus = 0`) | `min_vcpus = 0` is allowed on `pylon` (0-core hibernation; `pylond` wakes a vCPU on guest timer expiry or host virtio RX doorbell). On `cloudhypervisor` and `qemu`, `min_vcpus` is clamped to at least 1 (or rejected at admission when `hypervisor != pylon`), because x86/ARM guests cannot ACPI-offline their bootstrap processor (`CPU0`). | Preserves Pylon's scale-to-zero capability while respecting the architectural floor of ACPI hotplug. |
| P4 | Hypervisor identity & fallback | `HypervisorType` gains `Pylon` (`"pylon"`, proto `HYPERVISOR_PYLON = 3`, binary `/usr/local/bin/pylon`). In addition, a node without `pylon` or `pylond` can still run any elastic VM configured for `cloudhypervisor` or `qemu` via ACPI hotplug; if a VM requests `cpu_policy: elastic` without pinning `hypervisor`, the scheduler prefers nodes advertising feature `pylon` and falls back to `cloudhypervisor` ACPI hotplug when none is present. | Lets clusters mix Pylon-capable nodes (kernel ≥ 6.12 with `CONFIG_SCHED_ext`) and standard KVM hosts seamlessly. |
| P5 | Firmware sharing | `HypervisorType::Pylon` shares the `cloudhv-edk2` (`CLOUDHV.fd` / `CLOUDHV_EFI.fd`) firmware catalog entry and images with `HypervisorType::CloudHypervisor`. | Pylon is a Cloud Hypervisor fork and boots the exact same EDK2 build; duplicating downloads or image records wastes disk and operator steps. |
| P6 | Shim & client reuse | `PylonDriver` uses `ChClient` (`glidex-hv-client`) for all control-socket operations (`ping`, `observe`, `pause`, `resume`, `add_device`, `remove_device`, `resize_vcpus`, `power_button`, `shutdown_vmm`, `block_stats`). `HypervisorType::Pylon::launch_kind()` maps to `HypervisorKind::CloudHypervisor` in `launch.json`, and `/usr/local/bin/pylon` is added to the shim's default binary allowlist. | Pylon's HTTP API over `--api-socket` is byte-for-byte identical to Cloud Hypervisor's. |
| P7 | Shared page & socket paths in sandbox | *Superseded by P14 for the shared page.* Each Pylon VM's 8,192-byte shared page is placed at `/run/glidex-cp/vms/<vm-id>/pylon.shm` (inside the VM's existing tmpfs runtime directory, `0600` `glidex:glidex`), not `/dev/shm`. `glidex-vm@.service` adds `-/run/pylon` to `ReadWritePaths` so the VMM can connect to `/run/pylon/pylond.sock` and send its `shm` and `eventfd` descriptors via `SCM_RIGHTS`. | Keeps `/dev/shm` closed under `DevicePolicy=closed` and avoids world-visible files in `/dev/shm`. |
| P8 | Host core partitioning | On a node running `pylond`, Core 0 runs `pylond` Plane 1 (control socket) + OS/housekeeping, Core 1 (or the first sibling-free core reserved for it) runs `pylond` Plane 2 (the `_rdtsc`/`_tpause` matrix engine), and both are recorded in `TopologySummary.reserved_cpus` (`ReservedFor::Pylon`). `pylond` manages the node's shareable CPU pool (online CPUs minus `reserved_cpus` minus `dedicated` VMs' CPUs). | Prevents `dedicated` VMs, OVS-DPDK PMDs and `pylond`'s polling engine from stepping on each other. |
| P9 | Quotas and scheduler accounting | Quotas and scheduler load count `vcpu_count` as the VM's baseline CPU request (matching non-elastic VMs) and check that `max_vcpus` does not exceed the node's (or NUMA node's) shareable CPU count. Metering samples actual cgroup v2 `cpu.stat` (`usage_usec`), which reflects the exact physical CPU time consumed under both Pylon and ACPI hotplug. | Tenants are billed for the CPU time they actually consume and cannot create a VM whose `max_vcpus` can never fit on its host. |
| P10 | Pinned Pylon release | `glidex-install` pins Pylon like Cloud Hypervisor and the UEFI firmware: `PYLON_VERSION` (first `v0.0.8-rc1`) and, per asset, a sha256 (`PYLON_ASSETS`). It downloads `pylon-x86_64` and `pylond-x86_64` from that tag's GitHub release of `CMKL-APEX/pylon` with `download_verified`, and installs each to `/usr/local/bin/pylon` and `/usr/local/bin/pylond` when the installed file's sha256 differs. Both are glibc builds (`x86_64-unknown-linux-gnu`); `pylond` needs `libelf1t64`, `zlib1g` and `libzstd1`, which the installer adds; they are built on Ubuntu 24.04 and need its glibc or later. A replaced `pylon` applies to VMs launched afterwards; a replaced `pylond` restarts `glidex-pylond`. Only x86_64: `--with-pylon` on another architecture fails with a message. On aarch64 the installer instead puts Pylon's `cloud-hypervisor-static-aarch64` from the same pinned release at the `cloud-hypervisor` path, with or without `--with-pylon` (since #949; `PYLON_VMM_AARCH64` in `glidex-install`; 32-live-migration.md decision 27); `pylon` and `pylond` stay x86_64 only. | What runs on a host was whatever build sat in `target/release` or a sibling `../pylon` checkout, with no version or commit check: on 2026-11-11 the HGX host ran a `-dirty` build, the R9700 host another commit, and neither had pylon#76 (BAR mappings `MADV_HUGEPAGE`, 60 s → 12 s for an A100 VM on 6.17). A pin says which Pylon a glidex release was tested with, and the sha256 catches a replaced asset. `pylond` links `libelf`, `libz` and `libzstd` (libbpf, for `scx_pylon`), so a static musl build isn't simple. |
| P11 | Opt-in per host | Pylon is installed only with `--with-pylon`. The installer saves it in its options file, so later runs on that host keep Pylon updated; `--no-pylon` stops that (`--remove-pylon` uninstalls). A Pylon build lying in `target/release` or `../pylon` is no longer installed by itself. | Cloud Hypervisor stays the default hypervisor; downloading Pylon onto every host would put an unused binary with `cap_net_admin` on hosts that don't run Pylon VMs. |
| P12 | Local builds | `--pylon-from <dir>` installs `<dir>/pylon` (or `<dir>/cloud-hypervisor`) and `<dir>/pylond` instead of the release, prints their `--version` and warns when it ends in `-dirty`. It is not saved: the next run without it installs the pinned release again. | Pylon development still needs to try a build on a host, but explicitly; a silently picked-up local build is how the hosts drifted. |
| P13 | Release assets | On a `v*` tag, Pylon's release workflow builds `x86_64-unknown-linux-gnu` and attaches `pylon-x86_64` (the VMM), `pylond-x86_64` and `SHA256SUMS` to the tag's draft release, next to the release's other files (`cloud-hypervisor`, `pylond`, `scx_pylon` and the rest), which glidex doesn't use. A maintainer publishes it: a draft's files can't be downloaded without a GitHub token. The sha256s pinned in glidex come from that `SHA256SUMS`, checked against a download. The release VMM reports `cloud-hypervisor v55.0.0`, not the tag, since CI checks out without tags, so a host's Pylon is identified by its sha256. | The workflow inherited from Cloud Hypervisor attaches `cloud-hypervisor` and `ch-remote` only, and no `pylond`. |
| P14 | Shared page as a memfd | glidex passes no `shm=` in `--pylon`. Since Pylon `v0.0.8-rc2` the VMM creates the shared page as a `memfd` with its size sealed, sends it to `pylond`, which refuses any other kind of file, and refuses `shm=<path>`. This replaces P7's `pylon.shm` file; P7's `-/run/pylon` in `ReadWritePaths` stays, for the socket. The VMM and `pylond` must come from the same release (they share a host page with its own version), which the pin (P10) gives. | A file at a path could be opened, replaced or truncated by other local users (Pylon's reason); a `memfd` needs no path in the sandbox. |
| P15 | Park mode per host | At launch, the driver passes `park=kvm` in `--pylon` when `scx_pylon` is attached on the node (`/sys/kernel/sched_ext/state` is `enabled` and `/sys/kernel/sched_ext/root/ops` is `pylon`), and `park=vmm` otherwise. Read on the node that launches the VM, once per launch: a VM keeps its mode until it restarts. | Pylon `v0.0.8-rc2`'s VMM parks in KVM unless told otherwise, and `pylond` refuses such a VM without `scx_pylon`, so the VM runs unmanaged. On 2026-11-13 that was every Pylon VM on the three-server test cluster: the HGX host's kernel 6.8 has no `sched_ext`, the R9700 host runs `--no-scx` after `scx_pylon` crashed it, and it wasn't attached on the single-A100 host. Parking in KVM is the faster path, so it is kept where it works. |
| P16 | An unmanaged Pylon VM is visible | For a running Pylon VM, the controller asks `pylond` for the VM's stats (the request metering already sends). Condition `PylonManaged` is `True` while `pylond` lists the VM, and `False` with reason `NotRegistered` when `pylond` answers without it, or `NoPylond` when its socket is missing; the message points at the VM's console log, where the VMM writes why `pylond` refused it. `gxctl get` prints the condition when it is `False`. | The VMM only logs a refused registration in the guest console log, and `gxctl scale` reports `Success` because it records the desired policy; nothing told an operator the VM had no core management. A `pylond` restart also drops every registration ([pylon#60](https://github.com/CMKL-APEX/pylon/issues/60)), which the condition shows too. |
| P17 | `pylond`'s log level | `glidex-pylond.service` sets `RUST_LOG=info`; `/etc/default/glidex-pylond` can override it. | `pylond` logs through `env_logger` with no default level, so only errors reached the journal: on the single-A100 host it attached no `scx_pylon` and the warning saying why was filtered out. |
| P18 | A Pylon guest boots with few vCPUs active | Where the VM parks in KVM (`park=kvm`, P15), the driver passes `initial_active_vcpus=<min_vcpus>` (at least 1): the guest starts at its floor and `pylond` adds cores on demand up to `max_vcpus` (Q1, settled). With `park=vmm` it passes `max_vcpus`, and every vCPU stays active: on 2026-11-13 on the single-A100 host a guest started on one vCPU stalled about 25 s after boot, once the agent's first heartbeat had `pylond` park the other three (RCU stalls, then `soft lockup - CPU#0` in `systemd`); work and interrupts sent to a parked vCPU wait until `pylond` wakes it, and the agent, on the stuck CPU 0, couldn't report demand to wake it. A KVM park wakes on an interrupt; `--cpus boot=max,max=max` stays, so every vCPU exists in the guest. | `pylond` gives a managed CPU only to a *parked* vCPU (Pylon's arbitration, phase 3). With every vCPU active from boot nothing is ever parked: on 2026-11-13 the VM `Prest` (16 vCPUs, elastic 1–16) on the single-A100 host got no core under load even with the guest agent reporting `runnable_threads` 16; every vCPU stayed `RUNNING (unassigned)` and ran on any of the host's 256 CPUs. Pylon `v0.0.8-rc2` boots only `initial_active_vcpus` and the guest agent's first heartbeat parks the rest; without the agent every vCPU keeps running (Pylon's guest guide), so booting fewer active is safe for a guest without it. |
| P19 | The guest agent in Pylon guests | glidex puts the pinned release's `pylon-guest-agent-static` (checked against a pinned sha256) into a Pylon guest through its cloud-init seed disk where the VM parks in KVM (with `park=vmm` its heartbeat would park vCPUs the guest then stalls on: P18), and runs it as root, pinned to guest CPU 0 (Q2, settled): `write_files` puts the agent (base64) and a systemd unit `pylon-guest-agent.service` in the guest, so the guest needs no network. The installer downloads the agent with `pylon` and `pylond` (a third `PYLON_ASSETS` entry; its sha256 is GitHub's digest for the asset, as the release's `SHA256SUMS` lists only the other two) to `/usr/local/share/glidex/pylon-guest-agent`, and the control plane reads it from there when it builds a Pylon VM's seed. A guest image without cloud-init gets no agent; the docs say how to add it by hand. | `pylond` decides cores from the demand the agent writes to the shared page; without it `runnable_threads` stays 0 and `pylond` never moves a core (Pylon's troubleshooting guide; seen on `Prest` before the agent was started by hand). |
| P20 | Cloud Hypervisor VMs under `sched_ext` run without kernel core scheduling | Where a `sched_ext` scheduler is attached on the node (`/sys/kernel/sched_ext/state` is `enabled`, read at each launch), the Cloud Hypervisor driver adds `core_scheduling=off` to `--cpus`. Elsewhere Cloud Hypervisor keeps its default (`vm`). Pylon VMs are unchanged: Pylon's VMM runs a vCPU without a cookie when `pylond`'s guard refuses one, and `scx_pylon` keeps Pylon's vCPU threads off their SMT siblings. So on such a node plain Cloud Hypervisor VMs lose the kernel's isolation from each other's sibling hyperthreads. Settled by the owner on 2026-11-18 (glidex#547). | On kernels without the `sched_ext` core-scheduling fixes, a core-scheduling cookie next to `sched_ext` can hang the host (pylon#15), so `pylond` (`--core-sched-guard auto`, `--core-sched-deny eperm`, the defaults) refuses new cookies with `EPERM` while `scx_pylon` is attached, and Cloud Hypervisor v53 then won't start a VM (seen on 2026-11-17 on a kernel 7.0 test server). Turning it off in glidex says what is lost; `--core-sched-deny enodev` would do the same silently. |
| P21 | **On a 6.17 kernel the installer warns that `pylond`'s engine CPU starves** | *Superseded by P24 on 2026-11-28, and dropped:* `--with-pylon` and `--pylon-from` print a warning when the running kernel is 6.17 (`/proc/sys/kernel/osrelease`), naming #687 and the kernels that work (7.0, 6.8). They don't refuse: the install works, and the fix is the kernel. Settled by the owner on 2026-11-28 (glidex#687), with Pylon's engine unchanged. | On Ubuntu's `6.17.0-42-generic` a thread on the engine CPU gets no CPU time while the engine runs, kernel workers included (PH1, §12). The engine is an ordinary `SCHED_OTHER` thread that polls in user space without system calls, and the root run queue's `avg_vruntime` doesn't advance while its cgroup's entity runs, so waiting threads never become eligible. 6.8 and 7.0 don't do this. |
| P22 | **Pylon off stops `pylond`** | On a host with `pylond` installed, a run with Pylon off (`--no-pylon`, or saved so in `install.conf`) stops and disables `glidex-pylond` and says so; the binaries and the unit file stay. A run with Pylon on (`--with-pylon`, saved, or `--pylon-from`) enables it and starts it again. A host with nothing saved (installed before P11) keeps today's behaviour: enabled and running. The node keeps listing the `pylon` hypervisor while the binary is there; P23 keeps new Pylon VMs off it. | Until #689 the installer enabled and restarted `pylond` whenever the binary was there, so an operator who disabled it by hand (on the 6.17 node, #687) got it back with every upgrade. `--remove-pylon` deletes the binaries, more than "off for now". |
| P23 | **Pylon VMs are placed only where `pylond` runs** | In a cluster the scheduler refuses a node for a Pylon VM when the node reports `pylond: false` (its socket is missing), with the reason "pylond is not running". VMs already running there keep running. A single host doesn't filter, as for the other hypervisors: a Pylon VM started there without `pylond` runs unmanaged (P16). | A Pylon VM without `pylond` runs, but unmanaged (`PylonManaged` `False`, `NoPylond`), which is not what was asked for. With P22 an operator turns `pylond` off on a node, and new Pylon VMs should go elsewhere. |
| P24 | **`pylond` runs in a slice of its own** | `glidex-pylond.service` sets `Slice=pylon.slice`, so `pylond` runs in a top-level `pylon.slice` (systemd creates it), not `system.slice`. The installer restarts `pylond` when the unit changes, which moves it. With PH1 passing with the installed unit on the 6.17 node, P21's warning is dropped. | On a 6.17 kernel the starvation needs the engine's root-level entity to be `system.slice`, whose weight on the engine CPU follows the whole slice's load and changes at every tick. In a slice of its own, that entity carries only `pylond`'s load. On the 6.17 node, with `pylond` run by hand (pylon#137), a nice-0 probe on the engine CPU got 0.16 s in 15 s under `system.slice`, and 7.17 s and 7.10 s (a fair half, as on 6.8 and 7.0) under `pylon.slice`, with no kernel worker stuck. |
| P25 | **aarch64 VMs are not elastic** | An aarch64 VM can't have `min_vcpus` < `max_vcpus`. Create refuses them with an aarch64 image, kernel or firmware; on a standalone aarch64 host, and an update of a VM placed on an aarch64 node, refuse them too; the scheduler refuses an aarch64 node for an elastic VM. A change of `vcpu_count` applies at the next start, as for any fixed-size VM. | Checked on an aarch64 host with Cloud Hypervisor v55.0 (2026-12-14): growing a running VM from 1 to 4 vCPUs fails (`Failed to create Vcpu`, EBUSY: arm64 KVM adds no vCPU once the GIC is set up); shrinking from 4 to 2 is accepted by Cloud Hypervisor, but the guest's ACPI handler fails (`\_SB.PRES.CPLK` not found) and the guest keeps its CPUs. Pylon is x86_64 only. |

### 2.1 Questions settled for P7

- **Q1. How many vCPUs a Pylon guest boots with active:** `min_vcpus`,
  at least 1 (P18). Considered: `vcpu_count` (it means `max_vcpus` for
  an elastic Pylon VM today), always 1.
- **Q2. How the agent gets into the guest:** cloud-init on the seed
  disk, the agent pinned by the installer (P19). Considered: a download
  from the release at first boot (needs internet in the guest); docs
  only.

## 3. Generalized CPU Elasticity Model

### 3.1 `VmConfig` and API fields

`VmConfig` (`crates/glidex-control-plane/src/models.rs`) gains three
optional fields:

```rust
pub struct VmConfig {
    pub vcpu_count: u8,
    /// Minimum active vCPUs (`0..=vcpu_count` on Pylon; `1..=vcpu_count`
    /// on Cloud Hypervisor and QEMU). Absent: `vcpu_count` (fixed size).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_vcpus: Option<u8>,
    /// Maximum active vCPUs (`vcpu_count..=64` on Pylon; `vcpu_count..=255`
    /// on Cloud Hypervisor and QEMU). Absent: `vcpu_count` (fixed size).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vcpus: Option<u8>,
    /// Relative CPU scheduling weight (`1..=10000`, default `100`).
    /// Drives `pylond` `priority_weight` on Pylon and cgroup v2
    /// `cpu.weight` on all hypervisors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_weight: Option<u32>,
    // ...
}
```

Helper methods on `VmConfig`:

- `effective_min_vcpus(&self) -> u8`: `self.min_vcpus.unwrap_or(self.vcpu_count)`
- `effective_max_vcpus(&self) -> u8`: `self.max_vcpus.unwrap_or(self.vcpu_count)`
- `effective_cpu_weight(&self) -> u32`: `self.cpu_weight.unwrap_or(100)`
- `is_elastic(&self) -> bool`: `self.effective_min_vcpus() < self.effective_max_vcpus()`

### 3.2 Admission invariants

Checked at `POST /vms` and `PATCH /vms/{id}` (`state.rs`):

1. `vcpu_count >= 1`.
2. `min_vcpus <= vcpu_count <= max_vcpus` (`400 invalid_config` if
   violated).
3. `min_vcpus == 0` is accepted only when `hypervisor == Pylon` (or when
   `cpu_policy == Elastic` and the cluster has a Pylon node); on
   `cloudhypervisor` and `qemu`, `min_vcpus == 0` returns `400
   invalid_config` (`"min_vcpus = 0 (scale-to-zero) requires the pylon
   hypervisor; cloudhypervisor and qemu require min_vcpus >= 1"`).
4. On `pylon`, `max_vcpus <= 64` (`pylon_abi::MAX_VCPUS`).
5. `cpu_weight` must be in `1..=10000` (matching Linux cgroup v2
   `cpu.weight`).
6. `cpu_policy: dedicated` requires `min_vcpus == max_vcpus == vcpu_count`
   (`400 invalid_config`: dedicated VMs pin 1:1 to host CPUs and do not
   scale elastically).

### 3.3 Cross-hypervisor translation matrix

| Parameter / Operation | `pylon` (`CMKL-APEX/pylon`) | `cloudhypervisor` (upstream CH) | `qemu` (`qemu-system-*`) |
|---|---|---|---|
| **Boot topology** | `--cpus boot=<max>,max=<max>` | `--cpus boot=<vcpu_count>,max=<max>` | `-smp cpus=<vcpu_count>,maxcpus=<max>,sockets=1,cores=<max>,threads=1` |
| **Initial active vCPUs** | `--pylon …,initial_active_vcpus=<vcpu_count>` (`vcpu_id >= vcpu_count` start in `VCPU_STATE_PARKED`) | `boot=<vcpu_count>` (higher vCPUs are offline in ACPI MADT until hotplugged) | `cpus=<vcpu_count>` (higher CPU slots are unpopulated until `device_add`) |
| **Elasticity mechanism** | Cooperative shared-memory (`GPA 0xFEDF_0000`) + `pylond` + `scx_pylon` BPF (`~3–6 µs` handoff, zero guest `stop_machine`) | Host-driven ACPI CPU hotplug (`PUT /api/v1/vm.resize`, `10–100 ms`) | Host-driven ACPI CPU hotplug (QMP `device_add` / `device_del` `host-x86_64-cpu`, `10–100 ms`) |
| **Scale-to-zero (`min_vcpus = 0`)** | Supported: all vCPUs park; `pylond` wakes on `next_timer_tsc` or virtio RX doorbell | Not supported (`min_vcpus >= 1`; `CPU0` stays online) | Not supported (`min_vcpus >= 1`; `CPU0` stays online) |
| **Relative priority (`cpu_weight`)** | `--pylon …,priority_weight=<cpu_weight>` in `pylond` Matrix Engine + cgroup v2 `cpu.weight` | cgroup v2 `cpu.weight` on `glidex-vm@<id>.service` | cgroup v2 `cpu.weight` on `glidex-vm@<id>.service` |
| **Live `PATCH` of `vcpu_count` within `[min, max]`** | Updates `pylond` / shared page target without restart (`RestartRequired=False`) | Controller calls `PUT /api/v1/vm.resize` (`{"desired_vcpus": N}`); `RestartRequired=False` | Controller calls QMP `device_add` / `device_del` to match `N`; `RestartRequired=False` |
| **Live `PATCH` of `max_vcpus`** | Sets `RestartRequired=True` (applies at next boot) | Sets `RestartRequired=True` (ACPI MADT size is fixed at boot) | Sets `RestartRequired=True` (`maxcpus` is fixed at boot) |

## 4. Live vCPU Resize on Cloud Hypervisor and QEMU (ACPI Hotplug Fallback)

When a VM runs on `cloudhypervisor` or `qemu` (either by explicit choice
or because `pylon` is not installed on the node), `max_vcpus > vcpu_count`
prepares the guest's ACPI tables at boot for CPU hotplug.

### 4.1 Driver trait extension

`HypervisorDriver` (`crates/glidex-control-plane/src/hypervisor/mod.rs`)
and `Observed` (`crates/glidex-hv-client/src/lib.rs`) gain:

```rust
pub struct Observed {
    pub guest: GuestState,
    pub device_ids: Vec<String>,
    /// Currently online/allocated vCPUs reported by the VMM, when known.
    pub vcpu_count: Option<u8>,
}

pub trait HypervisorDriver: Send + Sync {
    // ... existing methods ...
    /// Resize the running guest's active vCPU count to `desired`
    /// (`min_vcpus..=max_vcpus`).
    fn resize_vcpus(&self, api_socket: &str, desired: u8) -> Result<(), HypervisorError>;
}
```

### 4.2 Per-backend implementation of `resize_vcpus` and `observe`

1. **Cloud Hypervisor (`ChClient`):**
   - `observe`: reads `/config/cpus/boot_vcpus` from `GET /api/v1/vm.info`
     into `Observed.vcpu_count` (CH updates `boot_vcpus` in `vm.info` on
     every `/vm.resize`).
   - `resize_vcpus(desired)`: sends `PUT /api/v1/vm.resize` with body
     `{"desired_vcpus": desired}`. Cloud Hypervisor updates ACPI CPU
     status and injects an ACPI GPE interrupt; the guest kernel onlines
     or offlines the vCPUs.
2. **QEMU (`QmpClient`):**
   - Launch: when `max_vcpus > vcpu_count`, QEMU is started with
     `-smp cpus=<vcpu_count>,maxcpus=<max_vcpus>,sockets=1,cores=<max_vcpus>,threads=1`.
   - `observe`: `query-cpus-fast` returns the currently attached vCPUs;
     `Observed.vcpu_count` is its length.
   - `resize_vcpus(desired)`: runs `query-hotpluggable-cpus` to inspect
     populated and unpopulated core slots.
     - To grow (`current < desired`): for each unpopulated slot up to
       `desired`, sends `device_add` with `driver` from the slot's
       `type` (e.g. `host-x86_64-cpu`), `socket-id`, `core-id`,
       `thread-id` and deterministic `id = "vcpu_<core_id>"`.
     - To shrink (`current > desired`): for each hotplugged slot
       `vcpu_<i>` where `i >= desired`, sends `device_del` with
       `id = "vcpu_<i>"`.
3. **Pylon (`PylonDriver`):**
   - Autonomous scaling within `[min_vcpus, max_vcpus]` happens in
     `pylond` without controller intervention.
   - If the user changes `vcpu_count`, `min_vcpus` or `cpu_weight` via
     `PATCH /vms/{id}`, `resize_vcpus` sends an updated registration /
     policy frame to `/run/pylon/pylond.sock` (or updates the VM's
     shared page floor/target), taking effect immediately.

### 4.3 Controller reconciliation (`reconcile_running`)

In `crates/glidex-control-plane/src/controller/vm.rs`:

- **Drift check (step 7b, alongside VFIO hotplug):** when a running VM's
  `observed.vcpu_count` differs from `vm.spec.config.vcpu_count` and the
  target `vcpu_count` is within `1..=launched_max_vcpus`, the controller
  calls `driver.resize_vcpus(&paths.api_socket, vm.spec.config.vcpu_count)`.
- **`RestartRequired` (`Vm::restart_required`):** a change to
  `vcpu_count` or `min_vcpus` or `cpu_weight` while running does **not**
  set `RestartRequired=True` as long as the new `vcpu_count` is within
  `[1, launched_max_vcpus]` (or `[0, launched_max_vcpus]` on Pylon) and
  `max_vcpus` itself has not changed.

## 5. Cgroup `cpu.weight` Actuation

`launch.json` (`crates/glidex-vm-shim/src/launch.rs`) gains:

```rust
#[serde(default = "default_cpu_weight")]
pub cpu_weight: u32, // 1..=10000, default 100
```

At launch (and on a live `SetCpuWeight` shim request when `cpu_weight`
is patched), `glidex-vm-shim` writes `cpu_weight` to its unit's cgroup v2
`cpu.weight` file (`/proc/self/cgroup` →
`/sys/fs/cgroup/glidex-vms.slice/glidex-vm@<id>.service/cpu.weight`) when
running under the systemd runner. This gives every hypervisor (`pylon`,
`cloudhypervisor`, `qemu`) proportional host CPU share out of the box.

## 6. Pylon VMM Driver (`HypervisorType::Pylon`)

### 6.1 Command line (`hypervisor/pylon.rs`)

`PylonDriver` builds on `cloud_hypervisor::args(config, api_socket)`
with three differences:

1. **Binary:** resolves `pylon` (`/usr/local/bin/pylon` or `/usr/bin/pylon`).
2. **`--cpus`:** sets `boot=<max_vcpus>,max=<max_vcpus>` so all possible
   vCPUs exist in the guest's MADT at boot and can be parked/unparked in
   microseconds without ACPI hotplug.
3. **`--pylon`:** appends:
   ```text
   --pylon socket=/run/pylon/pylond.sock,gpa=0xfedf0000,initial_active_vcpus=<max(min_vcpus,1)>,min_cores=<min_vcpus>,max_cores=<max_vcpus>,priority_weight=<cpu_weight>,vm_id=<u64_id>,park=<kvm|vmm>
   ```
   where:
   - `park` is `kvm` when `scx_pylon` is attached on the node, else `vmm`
     (P15);
   - there is no `shm`: the VMM makes the shared page a sealed `memfd`
     (P14);
   - `vm_id` is the lower 64 bits of the VM's UUIDv4 (non-zero; `1` if
     the fold is `0`), giving `pylond` and `PylonHeader.vm_id` a
     deterministic numeric identifier.

### 6.2 Shared memory ABI & Guest telemetry (`pylon-abi`)

The Pylon VMM maps its shared page, a sealed `memfd` (P14; 8,192 bytes,
`MAP_SHARED`, `MemoryVisibility::Shared`) at Guest Physical Address
`0xFEDF_0000`:

- `0x0000..0x0040`: `PylonHeader` (`magic = 0x50594C4F` `"PYLO"`,
  `version = 1`, `num_vcpus`, `vm_id`, `tsc_khz`).
- `0x0040..0x0080`: `PylonTelemetry` (guest-written `runnable_threads`,
  `head_wait_tsc`, `next_timer_tsc`, `rx_ring_cons_idx`,
  `stranded_work_bitmap`; host-written `allocated_cores`,
  `host_rx_doorbell`, `forced_preempt_count`).
- `0x1000..0x2000`: `[PylonVcpuSlot; 64]` (64-byte cache-line-aligned
  slots holding `state`, `in_critical_section`, `yield_count`,
  `revoke_requested`, `assigned_pcpu`, `host_tid`,
  `revoke_deadline_tsc`).

Unmodified guests without `pv-pylon` still boot and run normally on
Pylon: `initial_active_vcpus` (`vcpu_count`) start in
`VCPU_STATE_RUNNING`, and the guest can still be resized via `/vm.resize`
or `pylond` floor changes. Guests with `pv-pylon` write demand into
`PylonTelemetry` and respond to `revoke_requested` IPIs by parking at
safe preemption points (`in_critical_section == 0`).

## 7. Host Daemon (`glidex-pylond`) and Sandbox

### 7.1 `packaging/glidex-pylond.service`

`pylond` runs as a root systemd service on Pylon-enabled hosts (root is
required to load the `scx_pylon` eBPF `sched_ext_ops` program and pin its
polling engine thread):

```ini
[Unit]
Description=glidex Pylon microsecond core arbiter daemon
Documentation=https://github.com/CMKL-APEX/pylon
Before=glidex-control-plane.service

[Service]
Type=simple
User=root
Group=glidex
UMask=0007
RuntimeDirectory=pylon
RuntimeDirectoryMode=0750
ExecStart=/usr/local/bin/pylond --socket /run/pylon/pylond.sock --cores ${PYLON_CORES}
Restart=on-failure
RestartSec=2
```

- `Group=glidex` and `UMask=0007` make `/run/pylon/pylond.sock` `0770
  root:glidex`, so per-VM `glidex-vm@<id>.service` units (which run as
  `User=glidex`, `Group=glidex`) can connect and send their `SCM_RIGHTS`
  file descriptors, while unprivileged users on the host cannot.
- If `pylond` is stopped or restarted, running Pylon VMs stay up (their
  currently running vCPUs continue executing in KVM).

### 7.2 VM Unit Sandbox (`packaging/glidex-vm@.service.in`)

`glidex-vm@.service.in` adds `-/run/pylon` to `ReadWritePaths`:

```ini
ReadWritePaths=@HOME@ /run/glidex-cp/vms/%i -/run/glidex/vhost -/run/pylon -/srv/glidex
```

The `-` prefix means `systemd` ignores the path on hosts where
`glidex-pylond` is not installed. The shared page is a `memfd` (P14),
so `/dev/shm` remains inaccessible to VMs.

## 8. Node Discovery, Topology & Scheduler

### 8.1 Node features (`node.rs`)

`SelfProbe` (`crates/glidex-control-plane/src/node.rs`) checks
`[HypervisorType::CloudHypervisor, HypervisorType::Qemu, HypervisorType::Pylon]`.
`PylonDriver::is_available()` returns `true` when `resolve_binary("pylon")`
is `Some`. In addition, `NodeFeatures` reports `pylond: bool`
(`Path::new("/run/pylon/pylond.sock").exists()`).

### 8.2 Core pool coordination with `22-host-topology.md`

- `pylond` requires two host CPUs for itself (Plane 1 control thread and
  Plane 2 polling engine) and manages a set of tenant pCPUs.
- When `glidex-pylond` is active, its two engine CPUs are included in
  `TopologySummary.reserved_cpus`.
- Whenever a `dedicated` VM starts or stops on the node
  ([22-host-topology.md §7.1](22-host-topology.md#71-cpu-binding)), the VM
  controller updates the shared CPU pool (`local_shared_pool()`), which
  rebinds shared hypervisors and updates `pylond`'s tenant pCPU mask so
  `pylond` never dispatches elastic vCPUs onto a `dedicated` VM's pinned
  cores.

### 8.3 Scheduler filters

1. A VM with `hypervisor: pylon` requires a node whose
   `features.hypervisors` contains `"pylon"` and whose `features.pylond`
   is `true` (P23).
2. For any elastic VM (`max_vcpus > vcpu_count`), the node's shareable
   CPUs (or chosen NUMA node's shareable CPUs under `numa_policy:
   strict`) must be at least `max_vcpus`, while overcommit accounting
   counts `vcpu_count`.

## 9. Installer (`glidex-install`)

- `glidex-install --with-pylon` (saved for later runs, P11) installs
  the Pylon release pinned in `PYLON_VERSION`, each asset checked
  against its pinned sha256 (P10, P13):
  - `/usr/local/bin/pylon` (`0755`, with `cap_net_admin=ep` set via
    `setcap`, matching `cloud-hypervisor` so tap devices work inside
    non-root `glidex-vm@` units).
  - `/usr/local/bin/pylond` (`0755`) and
    `/etc/systemd/system/glidex-pylond.service`; `libelf1t64`,
    `zlib1g` and `libzstd1` for `pylond`.
  - Updates `/etc/glidex/vm-shim.json` (when written) and
    `glidex-install uninstall` (`--remove-pylon` / `--remove-cloud-hypervisor`).
- `--pylon-from <dir>` installs a local build instead, once (P12).
- `--no-pylon` (saved) stops and disables `glidex-pylond` and keeps the
  binaries; `--with-pylon` starts it again (P22, #689).

## 10. Milestones

Stacked PRs on `main`:

| Milestone | Scope | Key files |
|---|---|---|
| **P0: Spec** | This document (`spec/30-pylon.md`), linked in `spec/README.md`, `spec/SUMMARY.md`, `spec/progress.md`, and cross-referenced in `spec/04-hypervisors.md` and `spec/03-data-model.md`. | `spec/30-pylon.md`, `spec/04-hypervisors.md`, `spec/README.md`, `spec/SUMMARY.md`, `spec/progress.md` |
| **P1: `HypervisorType::Pylon` driver & shim** | Add `HYPERVISOR_PYLON = 3` in `common.proto`; add `HypervisorType::Pylon`, `PylonDriver` (`--pylon shm=…`), firmware sharing with `cloudhv-edk2`, shim allowlist (`pylon`), `glidex-vm@.service.in` `-/run/pylon` path, `gxctl` and UI picker. | `crates/glidex-api/proto/glidex/common/v1/common.proto`, `crates/glidex-vm-shim/src/launch.rs`, `crates/glidex-control-plane/src/hypervisor/`, `packaging/glidex-vm@.service.in`, `crates/glidex-ui/` |
| **P2: Generalized elasticity (`min_vcpus`, `max_vcpus`, `cpu_weight`) & ACPI hotplug fallback** | Add `min_vcpus`, `max_vcpus`, `cpu_weight` to `VmConfig` and protos; pass `max_vcpus` to CH (`--cpus boot=,max=`) and QEMU (`-smp cpus=,maxcpus=`); implement `HypervisorDriver::resize_vcpus` (CH `PUT /vm.resize`, QEMU QMP `device_add`/`device_del`) and controller live drift without `RestartRequired`; apply `cpu_weight` to cgroup v2 `cpu.weight` in `glidex-vm-shim`. | `crates/glidex-api/proto/glidex/vm/v1/vm.proto`, `crates/glidex-hv-client/src/{ch,qmp}.rs`, `crates/glidex-control-plane/src/{models,state,hypervisor,controller/vm}.rs`, `crates/glidex-vm-shim/src/{launch,supervisor}.rs` |
| **P3: `glidex-pylond` daemon, installer & topology integration** | Package `glidex-pylond.service`; add `pylon` and `pylond` installation and capabilities to `glidex-install`; report `pylond` status in `NodeFeatures` and reserve `pylond` engine cores in `host-topology`. | `packaging/glidex-pylond.service`, `crates/glidex-install/src/{main,uninstall}.rs`, `crates/glidex-control-plane/src/node.rs` |
| **P4: End-to-end tests** | Unit and functional tests covering `PylonDriver` argv, live vCPU resize on CH and QEMU, cgroup `cpu.weight`, and Pylon VM registration against `pylond`. | `crates/glidex-control-plane/src/hypervisor/`, `crates/glidex-e2e/` |
| **P5: Pinned Pylon release** | In Pylon: the release workflow attaches `pylon-x86_64`, `pylond-x86_64` and `SHA256SUMS` (P13); tags `v0.0.8-rc1` to `v0.0.8-rc4`, then `v0.0.8`, then `v0.0.9-rc1` to `v0.0.9-rc3`, then `v0.0.9`, then `v0.0.10`, then `v0.0.12`, then `v0.0.13`. In glidex: `PYLON_VERSION` and `PYLON_ASSETS`, download and verify, `--with-pylon` saved and no auto pick-up (P10, P11), `--pylon-from` (P12), `libelf1t64`/`zlib1g`/`libzstd1`; operator docs. | Pylon `.github/workflows/release.yaml`; `crates/glidex-install/src/main.rs`, `docs/public/src/operator-guide/` |
| **P6: Park mode and registration** | Tasks: (1) `park=` per host in `hypervisor/pylon.rs` (P15); (2) condition `PylonManaged` in the controller for running Pylon VMs, shown by `gxctl get` (P16); (3) `RUST_LOG=info` in `packaging/glidex-pylond.service` (P17); (4) the Pylon VM check on the three servers again: `pylond` lists the VM, `PylonManaged` is `True`, a `gxctl scale` reaches `pylond`. | `crates/glidex-control-plane/src/hypervisor/pylon.rs`, `crates/glidex-control-plane/src/controller/vm.rs`, `crates/gxctl/src/vm.rs`, `packaging/glidex-pylond.service` |
| **P7: Cores managed** | Tasks: (1) `initial_active_vcpus=<min_vcpus>` (P18); (2) the installer pins and downloads `pylon-guest-agent-static` to `/usr/local/share/glidex/pylon-guest-agent` (P19); (3) a Pylon VM's seed carries the agent and its unit (P19); (4) operator and user docs, with adding the agent by hand to an image without cloud-init; (5) a check on a host: a Pylon VM under load gets managed CPUs (`current_cores` above 0, vCPU threads on `pylond`'s CPUs), gives them back when idle, and two loaded VMs share the managed CPUs by weight. | `crates/glidex-control-plane/src/hypervisor/pylon.rs`, `crates/glidex-control-plane/src/images/` (seed), `crates/glidex-install/src/main.rs`, `docs/public/src/` |

## 11. Implementation status

| Milestone | Spec | Code | Tests | Not yet |
|---|---|---|---|---|
| P0 | Done | — | — | — |
| P1 | Done | Done | Done | — |
| P2 | Done | Done | Done | — |
| P3 | Done | Done | Done | — |
| P4 | Done | Done | Done | Host e2e |
| P5 | Done | Pylon: release assets (pylon#80); `v0.0.8-rc4` published (VMs register again after a `pylond` restart, pylon#60; the VMM and `pylond` must come from the same release; vCPU hotplug refused, which glidex never asks of a Pylon VM; the guest agent unchanged from rc3), its `SHA256SUMS` and GitHub's digests checked against an anonymous download. glidex: `PYLON_VERSION` `v0.0.8-rc4` and `PYLON_ASSETS`, then `v0.0.8` (rc4's code reporting version `0.0.8`, pylon#116; its `SHA256SUMS` and GitHub's digests checked against an anonymous download, 2026-11-16), then `v0.0.9-rc1` (Pylon main `8d38ec50`, based on Cloud Hypervisor v55.0 like glidex's own pin; the same shared page, ABI version 3, and the same `--pylon` options and `pylond` command line as `v0.0.8`; binaries report `0.0.9-dev`; its `SHA256SUMS` and GitHub's digests checked against an anonymous download, 2026-11-22), then `v0.0.9-rc2` (Pylon main `5b36ba51`; only `pylond` changed, with `scx_pylon`'s 3 ms host slice and its idle-CPU pick under core scheduling, pylon#128; `pylon-x86_64` and the guest agent are byte-identical to rc1's; its `SHA256SUMS` and GitHub's digests checked against an anonymous download, 2026-11-22), then `v0.0.9-rc3` (Pylon `18fba829`; only `pylond` changed: `scx_pylon` again refuses kernels before v6.19, pylon#133, which fixes a kernel BUG and soft lockups on a 6.17 host with rc2, pylon#132; `pylon-x86_64` and the guest agent are byte-identical to rc2's; its `SHA256SUMS` and GitHub's digests checked against an anonymous download, 2026-11-23), then `v0.0.9` (Pylon `e748fa19`; rc3's code with its components' versions set to `0.0.9`, pylon#135, so `pylond` reports `0.0.9` and the shared page is unchanged; all three assets differ from rc3's only by that; its `SHA256SUMS` and GitHub's digests checked against an anonymous download, 2026-11-23), then `v0.0.10` (Pylon `79cf63dc`; `pylond` warns at startup when it runs under `system.slice` on a 6.17 kernel and Pylon's documented unit sets `Slice=pylon.slice`, as glidex's does since P24, pylon#137, pylon#138; the shared-page ABI, the host page and the `--pylon` options are unchanged, so v0.0.9's and v0.0.10's VMM and `pylond` mix; `pylond` reports `0.0.10`; its `SHA256SUMS` and GitHub's digests checked against an anonymous download, 2026-11-28), then `v0.0.12` (Pylon `34613b90`; v0.0.11 skipped. Since v0.0.10: an opt-in adaptive engine, `--engine-mode adaptive`, with `poll` still the default; a vCPU that parked as it got its core no longer keeps it (pylon#145); `pylond` stops in order on `SIGTERM`; snapshot and restore of Pylon VMs (pylon spec 12, pylon#61), with live migration of a Pylon VM still refused. The shared-page ABI, the host page and the `--pylon` options are unchanged, so v0.0.10's and v0.0.12's VMM and `pylond` mix; its `SHA256SUMS` and GitHub's digests checked against an anonymous download, 2026-12-15), then `v0.0.13` (Pylon `461a6ba7`. Since v0.0.12: the VMM is Cloud Hypervisor 56.0 (Pylon's upstream syncs, pylon#170, pylon#171); it hands `pylond` `pylon-kick`'s own irqfds with a new `kicks` request (pylon#170), so a v0.0.12 `pylond` drops it and the two go together; live migration of a Pylon VM (pylon spec 13), which glidex still doesn't ask for (§1); aarch64 restores skip MIDR, REVIDR and AIDR (pylon#166; 32-live-migration.md decision 27). The shared-page ABI, the host page and the `--pylon` options are unchanged. `pylon-x86_64` and `pylond-x86_64` checked against `SHA256SUMS` and GitHub's digests, the guest agent against GitHub's digest, and all three against an anonymous download, 2026-12-22), `--pylon` without `shm=` (P14), download and verify, `--with-pylon` only (no pick-up), `--pylon-from`, `libelf1t64`/`zlib1g`/`libzstd1` | Options (`--pylon-from` not saved), the libraries only with Pylon on x86_64, the pinned assets' shape, `-dirty` detection | — (installed on the three test servers on 2026-11-13; Pylon VMs started there boot but run unmanaged: P6) |
| P6 | Done | `park=` per host (P15); `pylond_registration` and condition `PylonManaged` for running Pylon VMs, printed by `gxctl get` and the VM page when `False` (P16); `RUST_LOG=info` in the unit (P17); operator guide | `park_mode` against a fake `/sys/kernel/sched_ext` (absent, disabled, another scheduler, `pylon`) and `park=` in `--pylon`; `pylond_registration` against a fake socket (listed, rc2's empty answer, refused, no socket); UI e2e `vm-pylon-managed` (the VM page with the condition `True` and `False`) | Whether `pylond` gives a VM cores: the check's idle guest showed `current_cores 0` and no allocated core time after 40 s. The Pylon VM check on the three test servers (2026-11-13 07:50, main `f5955d8`): **passed** — `park=vmm` on all three, `pylond` registered and listed each VM, the guest booted; on the HGX host a `gxctl scale` reached `pylond` and `PylonManaged` turned `False` after a `pylond` restart. The run before P6 (2026-11-13 04:36) failed: `pylond` refused every VM. |
| P7 | Done | `initial_active_vcpus=<max(min_vcpus,1)>` (P18); the installer pins and installs `pylon-guest-agent-static` to `/usr/local/share/glidex/pylon-guest-agent` (P19); a Pylon VM's seed writes the agent to `/usr/local/sbin/pylon-guest-agent` and enables `pylon-guest-agent.service` (P19); operator and user docs | `pylon_args_*`: `min_vcpus` 2, 0 (boots on 1) and a fixed size; `pylon_assets_are_pinned` (destinations, modes); `user_data_installs_the_pylon_agent_only_when_given` (the base64 decodes to the agent, the unit, `runcmd`); functional `seed_image_holds_the_pylon_guest_agent` (a 1.7 MB agent in the 8 MiB seed) | Task 5, the host check, on the R9700 host with Pylon `v0.0.8-rc3` and `scx_pylon` attached for the check (2026-11-14, main `3677bd5`): managed cores **pass** (`park=kvm`, `initial_active_vcpus=1`, a loaded VM got `current_cores` 3–5 with its vCPU threads on `pylond`'s CPUs, no lockups); an idle VM cedes cores to a loaded one down to its `min_vcpus` **pass**; sharing by weight **fail** (weights 100 and 400, both loaded: about 3 : 3 cores of 6, Pylon's arbitration); idle cores stay assigned until another VM asks. The R9700 host runs `--no-scx` again after the check, and the HGX host (6.8) and the single-A100 host (no BPF LSM) can't attach `scx_pylon`, so no glidex VM's cores are managed in normal running. The check of 2026-11-13 10:22 on the single-A100 host found the stall above in every new Pylon VM (P18 at `min_vcpus` with `park=vmm`); the agent file was removed from the three servers at 10:32 and the fix limits P18 and P19 to `park=kvm`. Found on 2026-11-13: `Prest` on the single-A100 host got no managed CPU under load, with or without the guest agent. |

P21 is dropped: the installer no longer warns on 6.17. The kernel isn't
fixed, but with P24 PH1 passes on the 6.17 node, which stays on 6.17 with
Pylon on. The operator guide says to keep `pylond` in its own slice.

P22 is built: `pylond_actions` and `pylon_choice` in the installer,
tested by `no_pylon_stops_and_disables_pylond_and_with_pylon_starts_it_again`.
Not run on a host yet.

P23 is built: the scheduler's filter, tested by
`a_pylon_vm_goes_only_where_pylond_runs`. Not run on a host yet.

P24 is built: `Slice=pylon.slice` in `glidex-pylond.service`, tested by
`pylond_unit_is_sandboxed_with_glidex_group`. PH1 with the installed unit
passed on the 6.17 node (2026-11-28, §12).

P25 is built: `vcpus_fixed_on` in the scheduler and
`check_vcpus_resizable` at create and update, tested by
`an_elastic_vm_stays_off_aarch64_nodes` and `aarch64_vms_are_not_elastic`.
The Cloud Hypervisor check behind it ran on an aarch64 host (P25's
reason). glidex's refusal on the aarch64 host (2026-12-14, build
`55e67930`): **passed**, `gxctl create --min-vcpus 1 --max-vcpus 4` with an
arm64 image was refused with the P25 message.

## 12. Host checks

**PH1. Other threads on `pylond`'s engine CPU (#687).**
- **How:** a nice-0 busy loop pinned to the engine CPU (`taskset -c
  <engine-cpu>`), told to run for 10 s, with a watcher on other CPUs that
  moves it off after 15 s if it hasn't finished. **Pass:** it finishes,
  having had a share of the CPU. Run commands of the check itself pinned
  away from the engine CPU, or they can starve too.
- **2026-11-28,** the three-server test cluster, each node running
  `pylond 0.0.9 --cores 2-7 --no-scx` with the engine on CPU 1 and glidex
  `0.0.9-dev`:
  - Ubuntu `6.8.0-138-generic`: **pass**, 66% of CPU 1.
  - Ubuntu `7.0.0-43-generic`: **pass**, 52% of CPU 1.
  - Ubuntu `6.17.0-42-generic`: **fail**, no CPU time in 15 s; moved off
    CPU 1 it finished at once. A `kworker/1` with queued work waited
    there too.
- On the 6.17 node, two snapshots of CPU 1's run queue
  (`/sys/kernel/debug/sched/debug`) 2 s apart: the engine's `vruntime`
  grew by about 2,025 ms, and the root queue's `avg_vruntime` didn't
  grow (it fell 3.4 ms). A waiting `kworker` went from eligible to not
  eligible without running. The kernel tick reached CPU 1 about 1,000
  times a second, and the engine was preempted about 14 times a second.
- **2026-11-28,** the 6.17 node, `pylond` (Pylon's draft #138 build, no
  engine rest) run by hand with `--cores 2-7 --no-scx`, engine on CPU 1,
  probe for 15 s (pylon#137):
  - in a unit under `system.slice`: **fail**, 0.16 s, a `kworker/1` stuck.
  - in `pylon.slice`: **pass**, 7.17 s at 1 min and 7.10 s at 5 min.
  - in the root cgroup: **pass**, 7.26 s and 7.10 s.
- **2026-11-28,** the 6.17 node, glidex main `fe84174` installed with
  Pylon on (P24): `pylond 0.0.9 --cores 2-7 --no-scx` in
  `/pylon.slice/glidex-pylond.service`, engine on CPU 1, about ten VMs
  running on the node. Probe for 15 s: **pass**, 6.59 s at 1 min,
  6.44 s at 5 min and 6.70 s at 6 min. No `kworker/1` was left runnable.
  CPU 1's root `avg_vruntime` grew about 2.5 s every 2 s, and
  `pylon.slice`'s weight on CPU 1 stayed constant.
