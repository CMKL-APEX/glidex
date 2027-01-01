# Migration: starting a stopped VM on another host, then moving a running one

**Status: LM0–LM5 built; LM6's checks passed but M8 (deferred); LM7 built, its M11 refused on the aarch64 hosts as it should be (§14); LM8 built, its M11 passed on the aarch64 hosts (2026-12-23, after hyperstor#738); LM9, Pylon VMs, built; of its checks M13 and M14 passed on nested nodes, and M12 waits for hyperstor#826** (tracked in #573). LM0, the cold move, comes first: it needs only
glidex, and most of it exists. Live migration (LM1–LM6) needs hyperstor
work first, which its issues track (§7). §0 records what was checked
while writing this. Items marked **(verify)** are checked on hosts in
the milestone that uses them.

Builds on:
- [24-storage.md](24-storage.md): §9 re-placing a stopped VM (S4, S10),
  §10 exclusive access, and §11.2 the `hyperstor` driver (S23, S26, S31);
- [14-clustering.md](14-clustering.md): §8 who runs a VM, §11 the
  cluster's OVN, and §18, where live migration was left for its own
  design;
- [12-reconciliation.md](12-reconciliation.md): the VM controller;
- hyperstor's 11-frontends.md §11.4: a migration's destination attaches
  as a delegate (hyperstor D33).

Read those first. This document only describes what changes.

The scope is a VM on **Cloud Hypervisor**, moving to Cloud Hypervisor on
another host of the same cluster. Its disks are on a **shared
datastore**, hyperstor first.

## 0. Checked while writing

| # | Finding | Consequence |
|---|---|---|
| 1 | Moving a stopped VM already works: `POST /vms/{id}/place` (24-storage.md §9) re-places it when every disk is on a shared datastore, and a hyperstor datastore is shared. Its disks' workers move with it. At launch the cloud-init seed is rebuilt. If the old node's `hyperstor-vhost` still holds a volume, the hold is preempted (S26); each node's probe also lets go of holds for VMs placed elsewhere. | LM0 only adds a one-step "start on that node" and a host check (§3). |
| 2 | Cloud Hypervisor v53, which glidex pins, has `vm.send-migration` and `vm.receive-migration`. They work over `unix:<path>`, or `tcp:<host>:<port>` with an optional `tls_dir`, and take `downtime_ms`, `timeout_s` and `timeout_strategy`. v54 adds `vm.cancel-migration` and migration events. It also guarantees that a release accepts migrations from the two releases before it ("n-2"); going back to an older release isn't supported. | Pin v54.1 before live migration (decision 10). |
| 3 | **CPU profiles** exist only on Cloud Hypervisor's main branch: not in v53 or v54.1, and marked experimental. They are x86-64 with KVM only. A profile is a JSON file of CPUID and MSR masks, checked against the host when the VM is created, restored or received. Every host must have the file at the same path with the same contents. Nothing generates one from a set of hosts (upstream #7068 is open). Without a profile, the guest sees the host's CPU (`host`). | No profiles in v1. A VM moves only to a host whose KVM offers its CPUID (decision 4); profiles come later (§13 O1). |
| 4 | Every test host is AMD EPYC, but not all the same model. Two of them (node-a and node-b below) are the same model, with the same microcode. Their `/proc/cpuinfo` flags still differ by one each (`ibpb_exit_to_user`, `xtopology`), which are flags the kernel reports, not CPUID. The others differ in model. | Neither the model nor the flags decide; #7 shows what does (§9). |
| 5 | `hyperstor-vhost` offers the vhost-user protocol features `MQ`, `INFLIGHT_SHMFD`, `REPLY_ACK`, `CONFIG` and `RESET_DEVICE`. It doesn't offer `LOG_SHMFD`, and `set_log_base` is unsupported. Its I161: a ring stopped by `GET_VRING_BASE` doesn't wait for requests in flight. | Disk reads land in guest memory without Cloud Hypervisor seeing the pages change. A live copy would leave the target with stale memory. hyperstor has to add dirty logging and drain in-flight requests first (§7). |
| 6 | glidex passes no CPU model to Cloud Hypervisor (`--cpus` has only `boot`, `max`, `affinity` and `core_scheduling`). Kernels and firmware are at pinned paths, the same on every host. Each VM's runtime directory is `/run/glidex-cp/vms/<id>/` on every host, so the paths match. The volume's vhost-user socket is `/run/hyperstor/vhost/<volume>.sock` on each host. | The configuration Cloud Hypervisor sends along with the VM is valid on the target as it stands (**verify** in LM1). |
| 7 | **The LM1 spike** (2026-11-19, Cloud Hypervisor v53.0, node-a and node-b, by hand outside glidex): a 2 GiB VM booted from the host's kernel and initramfs, no disk or NIC. **node-a → node-b was refused** by Cloud Hypervisor's CPUID check on the target: leaf `0x7` EDX was `0xac000000` on the source and `0xa8000000` on the target (bit 26). The VM kept running on node-a. The two hosts have the same CPU model and microcode but different kernels (6.8 and 6.17), and KVM offers different CPUID on each. **node-b → node-a worked**, both over a unix socket forwarded by SSH (4.9 s) and over direct TCP (18.5 s). The guest carried on: its `rootdelay` ran out on the target, which then showed its shell. | Compatibility is one-way: the target's KVM must offer at least the CPUID the VM booted with. Decision 4 compares that, not models (§9). |
| 8 | In the same spike, both paths ran over 1 Gb/s links. 2 GiB at line rate takes about 17 s, as the TCP run did, so the 4.9 s run sent less (likely pages the guest never touched). | Relay against direct TCP isn't measured yet: it needs a guest that writes its memory (LM6). The cluster's peer network is 1 Gb/s on the test cluster, which bounds every migration's copy (§13 O2). |
| 9 | Also in the spike: the guest rebooted during the copy (a test command line with `panic=-1` and no root). The source's Cloud Hypervisor stopped with a fatal error, `VmReboot(VmMigrating)`, and the target aborted. **The VM was lost.** | **Verify** on v54.1. Until it is fixed upstream, glidex records it: the migration fails, and the VM is `Failed`, not running anywhere (§11). |
| 10 | Cloud Hypervisor v54.0 turns nested virtualization off by default; v53 had it on (`cpus.nested: true` in a v53 VM's config, which also has `cpus.profile: "Host"`). v54.0 also removes disk image autodetection, which glidex never relied on (it passes `image_type` for every file disk), and deprecates `iommu=on`, which glidex doesn't use. | The v54.1 pin passes `nested=on` so no VM loses nested virtualization with the upgrade (decision 10). |
| 11 | **Cloud Hypervisor v55.0** (2026-11-19), read for the move from v54.1: it compares four more CPUID registers on a migration's target, all AMD leaves, and KVM's values are what reach the guest for each (no `required_common_cpuid_updates` patch). 0x8000_0008 EBX and 0x8000_0021 ECX are subsets (the EBX one ignoring the obsolete `EFER_LMSLE_UNSUPPORTED`, bit 20). 0x8000_000a EDX, SVM, is a subset only for a VM with nested virtualization, which every glidex VM has (decision 10). 0x8000_0021 EAX has its own rule: bits 4, 6, 16, 25 and 26 equal; bits 1 and 9 (defeatures) on the target only if the VM had them; bit 14 ignored; the rest a subset. Its release notes say these "may reject migrations that appeared to work before". It also needs host kernel 6.8 or later (was 5.13); fixes live migration hanging on an unresponsive peer; lets `receive-migration` change the serial and console outputs; takes replacement descriptors as `external_fds`; ships CPU profiles from a file (`--cpus profile=path:`), still experimental; and deprecates legacy VFIO, ACPI memory hotplug and `--no-shutdown`, none of which glidex passes but legacy VFIO for passthrough. It removes `--platform serial_number` and `uuid`, `--memory file` and vhost-user `virtio_id`, which glidex doesn't pass. `vm.counters` gains a `device_type` string, which glidex's parser ignores. | Pin v55.0 (decision 12). The fit check takes v55's list. The test cluster's hosts are AMD EPYC on kernels 6.8 and 6.17, so whether their KVMs differ in leaf 0x8000_0021 is checked from the nodes' reports after the rollout. |
| 12 | **Cloud Hypervisor v55.0 on aarch64** (read 2026-12-15): the receiving end's CPU check (`vm_check_cpuid_compatibility`) is built for x86_64 only. On aarch64 a vCPU's state is its core registers and every system register in `KVM_GET_REG_LIST` (`state()` in its `hypervisor` crate), which includes the ID registers; the target sets them back one by one with `KVM_SET_ONE_REG` and fails on the first refused (`set_state()`), after the memory is sent. Its vCPUs start with PSCI 0.2, PMUv3 when KVM has `KVM_CAP_ARM_PMU_V3`, SVE when the host and KVM have it (finalized after init) and EL2 when nested (decision 23). It never asks for `KVM_CAP_ARM_WRITABLE_IMP_ID_REGS`. | On aarch64, glidex's check before a move is the only early one: a target that can't take the VM's ID registers fails at the very end. Decisions 24–26. |
| 13 | **What KVM takes as a vCPU's ID registers** (Linux v7.0, `arch/arm64/kvm/sys_regs.c`, read 2026-12-15). Each register's limit is what a new vCPU of that VM reads (its `reset`). A write to a feature ID register (`set_id_reg`, `arm64_check_features`) passes when each field fully inside the register's writable mask is safe against the limit by the field's type in `arch/arm64/kernel/cpufeature.c` (`FTR_LOWER_SAFE`: not above it; `FTR_HIGHER_SAFE`: not below; `FTR_HIGHER_OR_ZERO_SAFE`: not below, or zero; `FTR_EXACT`: equal, or the field's safe value; signed fields compared as signed; equal to the limit is always safe), and every other bit equals the limit. KVM overrides three types (`kvm_arm64_ftr_safe_value`: ID_AA64DFR0 PMUVer and DebugVer, ID_DFR0 PerfMon, all lower-safe). MIDR_EL1, REVIDR_EL1 and AIDR_EL1 must equal the host's unless the VMM asked for `KVM_CAP_ARM_WRITABLE_IMP_ID_REGS`. `KVM_ARM_GET_REG_WRITABLE_MASKS` gives the masks of the feature ID range (op0 3, op1 0, 1 or 3, CRn 0, CRm 0–7). The SVE vector lengths (`KVM_REG_ARM64_SVE_VLS`) must be ones the host supports. | The fit check of decision 25 is that rule, run before the move. |
| 14 | **The implementation registers on a chip with two kinds of core** (Linux v7.0 `sys_regs.c`, Cloud Hypervisor v55.0 and `main` at `feb2107`, read and checked on the two aarch64 hosts 2026-12-16). KVM keeps one MIDR, REVIDR and AIDR per VM for the VMM (`reset_imp_id_reg`: the host's `boot_cpu_midr_val`), whichever cores the vCPUs run on. A write of another value is refused (`set_imp_id_reg`, `EINVAL`) unless the VMM turned on `KVM_CAP_ARM_WRITABLE_IMP_ID_REGS` before the VM first ran. Without it the guest doesn't read that value: it reads the MIDR of the core it is on at that moment (`access_imp_id_reg`). Cloud Hypervisor never turns the capability on, saves every system register in `KVM_GET_REG_LIST` (MIDR included), and stops a restore at the first refusal; upstream `main` does the same, and no issue or PR is about it. Both test hosts have the same chip, 10 Cortex-X925 (`0x410fd851`) and 10 Cortex-A725 (`0x410fd871`) cores, and sysfs names an A725 as cpu0 on both, but their KVMs give a new vCPU different MIDRs, each the same every time: the A725's on one, the X925's on the other. A scratch vCPU on each host refused the other's value. So no VM can move between them with Cloud Hypervisor v55, in either direction. |

## 1. Goals and non-goals

Goals:
- **LM0:** start a stopped VM on another host in one step, from the API,
  `gxctl` and the UI.
- **LM1–LM6:** move a running Cloud Hypervisor VM to another host with
  its disks on hyperstor and its NICs taps on cluster networks. The guest
  pauses for about `downtime_ms` (300 ms by default) and keeps its
  addresses, disks and console.

Not in v1:
- **Devices that stay on the host:** passthrough PCI devices (GPUs and
  other pool devices), DPU NICs, and vhost-user-net NICs (OVS-DPDK).
  Cloud Hypervisor v54 can move some VFIO devices, but not GPUs.
- **Other VMs:** QEMU VMs; VMs with disks on node-local datastores, since
  disks don't move in v1. Pylon VMs (30-pylon.md) come with LM9
  (decisions 29–35).
- **Between architectures:** a VM moves only between nodes of its
  own architecture. aarch64 nodes compare Arm ID registers (LM7,
  decisions 24–26), not CPUID.
- **Shared-directory datastores:** the shim holds the volume's lock file
  for the VM's whole life (S16), so a second holder needs its own design.
- **Automatic moves:** draining a node by migration, and evacuation;
  migration only moves a VM when someone asks (§13 O4).

## 2. Decisions

| # | Decision | Why |
|---|---|---|
| 1 | **A cold move is `start` with a node.** `POST /vms/{id}/start?node=N` re-places a stopped VM on `N` (24-storage.md §9's rules, unchanged), then starts it. If the VM is already placed on that node, it is a plain start. Naming a node needs `placeVm` as well as `startVm`, even when the VM is already there, so a caller without it learns nothing about the nodes. | The two-step `place`, then `start`, already works. One call is what an operator means, and no one sees the VM placed but not started. Re-placing stays a cluster operation (S10). |
| 2 | **Live migration is explicit, and one at a time per VM.** `POST /vms/{id}/migrate {node?}`, with the Cedar action `migrateVm` in `node.drain` and `host-scoped` (as `placeVm` is). Without a node, the scheduler picks one whose CPU fits (decision 4). | Matches D8 and S10: nothing moves by itself. Moving VMs between hosts is the cluster operator's job, not the tenant's. |
| 3 | **Transport: a relay over the nodes' mTLS** (settled by the person steering, 2026-11-19). On each side, Cloud Hypervisor talks to a unix socket in the VM's runtime directory. The two control planes join those sockets with one stream between the nodes on the peer connection they already have, `/cluster/v1/migrations/{vm}/stream`. | No new port, firewall rule or certificate: the stream carries the node identities the cluster already checks (C11). Cloud Hypervisor's own TLS would need a certificate per destination name and a port open for each migration. If the relay limits throughput, the next step is Cloud Hypervisor's TCP with several `connections` (§13 O2). |
| 4 | **CPU: the target offers what the VM booted with; no profiles in v1.** Each node reports the CPUID its KVM offers (§9). A VM records the CPUID of the node it booted on. It may migrate to a node whose CPUID is a superset of that one in the leaves Cloud Hypervisor checks. Cloud Hypervisor's own check on the target is the last check; if it refuses, the VM stays on the source. | Profiles are unreleased and experimental (§0 #3). The CPU model doesn't decide: two hosts of one model refused each other one way, because their kernels differ (§0 #7). What decides is what KVM offers, and the check is one-way. A VM keeps its boot CPUID wherever it moves, so it can also go back. |
| 5 | **The commit point is one Raft write**: `status.placement.node` set to the target, after the target reports the VM running. Until then the VM belongs to the source, and the migration record (`status.migration`) says how far it got. | One owner at every moment. A new leader, or a restarted node, finishes or rolls back from the record (§11). |
| 6 | **Disks: the target attaches as hyperstor's delegate while the memory is copied, and takes over the lease at the switch** (hyperstor 11-frontends.md §11.4, its D33). `hyperstor-vhost` logs the guest pages it writes (`LOG_SHMFD`), and lets the requests in flight finish when a ring stops. Until hyperstor has both, a hyperstor VM can't migrate live, and the check says so. | Without the log, the target's memory misses disk reads made during the copy, and the guest's data is silently corrupt (§0 #5). Two writers on a volume must never happen. The delegate is hyperstor's own design for this. |
| 7 | **OVN: a port bound to both hosts during the move.** `requested-chassis=<source>,<target>` with `activation-strategy=rarp`, then the target alone after the commit. | OVN moves traffic when the guest announces itself from the target, not before (14-clustering.md §18). The address and MAC stay, because IPAM is the control plane's (D12). |
| 8 | **Which node acts.** The source's VM controller keeps the VM until the commit. The target runs only the receiving instance, which belongs to the migration. Neither node's hyperstor probe lets go of a migrating VM's disks (S26). | Today the target would see a VM placed elsewhere, and the probe would detach the volume being handed over. |
| 9 | **A failure before the commit cancels.** The VM keeps running on the source, and the target's instance, ports and delegate attachments are removed. A failure after the target is running is finished forwards (§11). | Cloud Hypervisor resumes the source when the VM hasn't moved yet (v54's cancel, and its handling of a failed migration). Once the target runs the guest, the source has stopped it. |
| 10 | **Cloud Hypervisor v54.1 before LM4, with nested virtualization kept on.** The installer's pin moves from v53.0, and `--cpus` gets `nested=on`. In a cluster, both ends of a migration must run the same release, or the target a newer one within two releases. | v54 has `cancel-migration`, migration events, and the n-2 guarantee. Going back to an older release isn't supported upstream. v54 turned nested off by default (§0 #10); keeping it on means the upgrade changes nothing a guest sees. On by default was settled on 2026-11-19 (§13 O5); a per-VM or per-project switch to turn it off can come later. |
| 11 | **A root step at boot reads KVM's CPUID** (O6, settled 2026-11-19). `glidex-kvm-cpuid.service`, a oneshot run as root before the control plane (and again by each install), runs `glidex-vm-shim --kvm-cpuid`: it calls `KVM_GET_SUPPORTED_CPUID` and writes `/run/glidex/kvm-cpuid.json`, with the host's CPU and kernel. The control plane reads the file for each node report, and at each launch records the same registers as the VM's `boot_cpuid`. Without the file the node's CPU is unknown, and live migration to it is refused; cold moves don't need it. | The control plane runs as `glidex`, outside the `kvm` group, and `/dev/kvm` would let it create VMs, which only the shim does. What KVM offers changes only with the kernel or microcode, which needs a reboot, so a file written at boot doesn't go stale. Its own unit, not `glidex-vfio-boot.service`, which exists only on hosts with boot devices. The shim already holds the KVM code; netd is for networking. |
| 12 | **Cloud Hypervisor v55.0** (asked by the person steering, 2026-11-22). The installer's pin moves from v54.1, with `nested=on` kept (decision 10). The fit check compares v55's 32 registers (§0 #11, §9). | Before live migration ships, so the first release that migrates runs the release that fixes hangs on an unresponsive peer and checks AMD's leaves. A v55 target receives from v54 and v53 (n-2), so a cluster is upgraded host by host and migrates from a not-yet-upgraded node to an upgraded one, not back. Host kernels must be 6.8 or later. |
| 13 | **Each step is written into the record by the node that did it** (§4). The leader writes the start, the target's reserved placement, the commit, and the cancels and failures it decides. The source writes its delegates, that it sent the guest, and its own release. The target writes that it is ready, that it received the guest, and its own release. A node may write a VM's `status.migration`, and nothing else of the VM, when the record names it as the target. The leader checks that each such write moves the record only as §4 allows. | A node acts on what only it can see: its `hyperstor-vhost`, its netd and its Cloud Hypervisor. The record is all a new leader has (decision 5), so each step's result must be in it. Only the leader writes placement, so only the leader commits. |
| 14 | **The target's guest decides the outcome, not the source's send.** Cloud Hypervisor v55's `send-migration` answers once the copy has started, and reports the result only in its events. The target's `receive-migration` answers when the guest runs there, or fails. So the migration has succeeded when the target reports its instance running (`received`). On the source, Cloud Hypervisor exiting after the send is its own sign that the guest has left. Once either is seen, the migration finishes forwards, even if a cancel was asked for. | glidex already polls every instance's shim, the target's included. Reading Cloud Hypervisor's event monitor on the source would be a second channel for the same answer. |
| 15 | **Release order on each side.** On success, the target promotes each disk before it reports `received`, and the source detaches its disks only after it sees `received`. This is hyperstor's tested order: a promote, then the old holder's detach, fences nothing of the new holder's. On a cancel, the target detaches its standby disks (`detach --force`) before the source drops its delegates (`undelegate`), also as tested. | Two writers on a volume must never happen (decision 6). These are the orders the handover was checked in (the test cluster, 2026-11-20). |
| 16 | **A migrating VM can't be stopped, restarted, re-placed or deleted.** Until the record is gone or `Failed`, the API answers `409` ("migrating; cancel it first"). Settled by the person steering, 2026-11-22. | Each would change what the source or the target is doing mid-step. A refusal changes nothing behind the caller's back, and cancelling is one call. |
| 17 | **In v1, a VM with dedicated CPUs or a NUMA policy doesn't migrate** (settled 2026-11-22). The check gives the reason. A VM on the shared CPU pool migrates; after the commit, the target moves its threads onto the target's pool, as it does when the pool changes (`cpu_drift`). | Cloud Hypervisor's received configuration keeps the source's CPU affinity and memory binding. Those host CPUs and NUMA nodes may not be free, or may not exist, on the target. Pinned VMs need the target's own CPUs and NUMA nodes in the received configuration: `receive-migration`'s `zone_updates` for memory, and an affinity Cloud Hypervisor can't yet replace. That is a later milestone. |
| 18 | **Time limits.** `send-migration` gets `timeout_s` 900 with `timeout_strategy: cancel`, and the request's `downtime_ms` (300 by default). The leader cancels a migration still `Preparing` after 120 s, and fails one still `Cancelling` after 120 s. Before the guest has moved, a target that isn't `Ready` for 30 s cancels the migration, and a source that isn't fails it. | A migration holds the target's CPU and memory, and the VM can't be stopped meanwhile (decision 16), so every phase must end. 900 s copies about 100 GiB at the test cluster's 1 Gb/s. |
| 19 | **Metering at the switch: each node meters its own part, and the switch time divides them.** The source writes `sent_at` (milliseconds) with `sent`: when it saw its hypervisor exit. Before it releases its shim (§4, step 4), the source takes a last reading of the instance and ends the VM's runs at `sent_at`. The target's runs begin at its instance's `launched_at`, which is when the guest started running there. The CPU and I/O the target's hypervisor used while receiving are billed to the VM, but as their own meters, `migration.cpu.used` and `migration.vmio.*` (settled by the person steering, 2026-11-23): when the target writes `received`, it records the instance's counters at that moment in the instance (`received_usage`), and metering counts the run's first reading up to those values to the migration meters and only the rest to `cpu.used` and `vmio.*`. In the hour of the switch both nodes send rows for the VM: its hourly rows are already kept apart by node, and its 5-minute rows are kept apart by node too, and combined when queried. | Today a migration loses up to a sampling period on the source, whose cursors are dropped once the VM isn't placed there, and the switch hour's 5-minute rows of one node overwrite the other's (13-metering.md §7.1). Each node's cgroup counts what that host spent, so nothing is hidden; but the receive is a move's work, not the guest's, so it stays out of the guest's CPU and I/O figures (utilization, p95, peaks) and shows as a line of its own. |
| 20 | **The UI's migration: a Migrate dialog, and the record on the VM's page.** For those with `migrateVm`, a running VM in a cluster has **Migrate…**. The dialog shows `migrate --check`'s answer: the VM's own reasons, then each node with its reasons, or as fitting; the scheduler's choice is the default. It takes the downtime. While a migration is in progress, the page shows its phase, target and time, with **Cancel** for those with `migrateVm`. A `Failed` record shows its reason until the next migration. The events list shows `MigrationStarted`, `Migrated`, `MigrationFailed` and `MigrationCancelled` as it shows every event. | The CLI's `migrate` and `--check` already give this; the dialog is the same calls. Showing the record on the page, not in a separate view, is how the page shows a start or a stop in progress. |
| 21 | **A migration's target must hold a standby volume's requests: `standby_hold` in its `hyperstor-vhost`'s `hello`.** Each node reports it per hyperstor datastore, beside `live_migration`, and the check of §5 refuses a target without it ("no standby_hold; upgrade hyperstor there"). The source needs only `live_migration`. | The guest resumes on the target before glidex promotes its disks there (§4, step 4). A `hyperstor-vhost` from before hyperstor#438 fails the writes in between, and LM6's M4 lost data on one; both it and a later one answer protocol 4 with `live_migration`. hyperstor#444 adds the feature (2026-11-26). A node whose `hyperstor-vhost` predates #444 is refused as a target even if it has #438: the flag is the only way to tell. |
| 22 | **A node lets go of a receiving shim no migration brings there.** Every 10 s each node looks at the VMs placed elsewhere with no migration naming it; one with a receiving instance here (a receiving `launch.json`, this boot) that is still receiving or whose receive ended is released as a target releases: the shim and its unit stopped, a disk standing by detached, the taps and the files removed. One whose guest runs here is only logged. A deleted VM's shim stays an orphan, reported and not stopped (spec/12-reconciliation.md D17). | A target misses its release when the record ends without it, as when its control plane was down then (M6, M3's shim on node-c). Nothing else stopped such a shim until the next receive there. A guest running on a node it isn't placed on may be the only copy; stopping it is for an operator. Decided 2026-11-27: deleted VMs stay under D17. |
| 23 | **Nested virtualization on aarch64 only where KVM offers EL2.** On aarch64, Cloud Hypervisor v55.0 refuses to create a VM with `nested=on` unless KVM has `KVM_CAP_ARM_EL2`, which needs a CPU with FEAT_NV2 and the host booted with `kvm-arm.mode=nested`. So every VM failed to start on an aarch64 host without it (#750). `glidex-kvm-cpuid.service` runs on aarch64 too: there it writes no CPUID entries, only `arm_el2`, what `KVM_CHECK_EXTENSION` answers. At launch, a node passes `nested=on` on aarch64 only when its file says `arm_el2: true`; without the file, nested is off. x86_64 is unchanged (decision 10). A VM on an aarch64 node records no boot CPUID. | Settled 2026-12-12 by the person steering, over turning nested off on aarch64 everywhere or reading the kernel command line. Where KVM offers EL2, guests keep nested virtualization as on x86_64. The cost: Cloud Hypervisor refuses to snapshot a nested aarch64 VM, so such a VM can't be checkpointed or forked (33-agent-sandboxes.md) until a per-VM switch exists. The command line alone can't tell whether the CPU has FEAT_NV2. |
| 24 | **An aarch64 node records the ID registers a VM's vCPU gets there.** `glidex-kvm-cpuid.service` creates a throwaway VM and vCPU with the features Cloud Hypervisor v55.0 gives (§0 #12: PSCI 0.2, PMUv3, SVE, and EL2 where KVM offers it, as glidex then runs every VM nested, decision 23), finalizes SVE, and reads with `KVM_GET_ONE_REG`: every register of the feature ID range KVM lists for the vCPU, CTR_EL0, MIDR_EL1, REVIDR_EL1 and AIDR_EL1 (not MPIDR_EL1, which is per vCPU), with KVM's writable masks (`KVM_ARM_GET_REG_WRITABLE_MASKS`) and the SVE vector lengths. They go in `/run/glidex/kvm-cpuid.json` (`arm`), the node's status (`cpu.arm`), and each VM's record at launch (`status.boot_arm`), as CPUID does on x86_64. | KVM's limit for a register is exactly what a new vCPU reads (§0 #13), so reading one is the record a fit needs, with no table of what each CPU offers. The features must be Cloud Hypervisor's: PMU, SVE and EL2 change what the registers say. |
| 25 | **An aarch64 target fits by KVM's own rule.** For each register in the VM's record: MIDR_EL1, REVIDR_EL1 and AIDR_EL1 equal the target's; every other register passes `arm64_check_features` of Linux v7.0 against the target's value and writable mask (§0 #13: field by field, by the field's type, signed where the kernel's table says, KVM's three overrides included; other bits equal); one the target doesn't record refuses; the VM's SVE vector lengths are among the target's. The field types are generated from Linux v7.0's `cpufeature.c` and `tools/sysreg` (`scripts/dev/gen-arm-ftr.py`), and regenerated when a newer kernel changes them. The refusal names the register and the field (`ID_AA64ISAR0_EL1 bits 7:4: the VM has 2, the node offers 1`). The values the kernel's per-register setters refuse outright (AArch64 off at EL0 or EL1, DebugVer below 6, a reserved L1Ip) are refused too. The fit is stricter than KVM where KVM takes a value and ignores it: AArch32 registers on a host without 32-bit EL0, and the MPAM, MTE_frac, NV and DoubleLock fields; there it wants them equal. The vCPU's features must also fit: EL2 and a PMU where the VM had them, SVE on both or neither (a vCPU with SVE refuses the plain FP registers a VM without it brings) with the VM's vector lengths among the node's. | It refuses what KVM on the target would refuse when Cloud Hypervisor sets the registers, before any memory is sent (§0 #12). Same CPUs fit; a target with more of a lower-safe feature fits; one with less, or another CPU part or revision (the implementation registers), doesn't. KVM on the target stays the last word. |
| 26 | **Live migration on aarch64.** The check (§5) no longer refuses a VM on an aarch64 node; it needs the VM's `boot_arm` ("restart it once" otherwise) and a target of the same architecture, and decision 25's fit. Everything else in §4–§8 is the same on both architectures. | The x86_64-only refusal was there because nothing compared Arm CPUs (#750). Settled 2026-12-15 by the person steering: capture, check and enable, the fit by KVM's field rules. |
| 27 | **On aarch64, Cloud Hypervisor VMs run on Pylon's VMM, which doesn't restore the implementation registers** (O8, settled 2026-12-16). Pylon (`CMKL-APEX/pylon`) is a Cloud Hypervisor fork (v0.0.13's VMM is Cloud Hypervisor 56.0), and without `--pylon` it is Cloud Hypervisor with its fixes. On aarch64 hosts the installer puts Pylon's `cloud-hypervisor-static-aarch64` at the `cloud-hypervisor` path, from the pinned Pylon release (sha256-checked, as P10); x86_64 keeps upstream Cloud Hypervisor. Pylon's restore leaves MIDR, REVIDR and AIDR out (§0 #14; the guest reads the core it runs on, not the saved values). So the fit (decision 25) no longer needs KVM's three values equal when the target's VMM leaves them out: each node records the MIDR and REVIDR of each kind of core it has (sysfs `regs/identification`), each VM records its node's at launch with `boot_arm`, and a target fits when it has every kind of core the VM's boot node had. AIDR isn't compared: the kernel reads no feature from it. A target whose VMM restores them (upstream Cloud Hypervisor) still needs them equal. | Pylon is CMKL's own, so the fix ships with its next release instead of waiting on upstream (whose `main` restores them too). Comparing the kinds of core is what the guest can notice: after a move it runs on the target's cores, and a guest booted on one set of cores may have made per-core choices (errata workarounds) only for those. |
| 28 | **A node's VMM, from the installer's record** (settled 2026-12-22). Decision 27's fit needs to know whether the target's VMM leaves the implementation registers out, and the binary can't say: Pylon v0.0.13's `--version` prints only `cloud-hypervisor v56.0.0`, and its `--pylon` option is in v0.0.12 too, which restores them. So `glidex-install` writes `/usr/local/share/glidex/vmm.json` when it installs the `cloud-hypervisor` binary: its source (`cloud-hypervisor` or `pylon`), its release (`v55.0`, `v0.0.13`) and its sha256. The control plane reads it and reports `versions.vmm` in the node's status only while the installed binary's sha256 matches the record (read again when the file's size or time changes). Pylon from `v0.0.13` leaves the registers out; anything else, a missing or unreadable record, or a binary that doesn't match it, counts as a VMM that restores them, so the fit stays strict. | The installer knows exactly what it put there. Hashing against a list of known builds needs the list kept in the control plane, and a `--version` that names Pylon waits on a Pylon release that v0.0.13 isn't. Checking the sha256 keeps a binary replaced by hand from borrowing the record's leniency. |
| 29 | **Pylon VMs migrate, from Pylon v0.0.13 on both nodes.** A VM with the `pylon` hypervisor goes through §4 like a Cloud Hypervisor VM, on x86_64 (Pylon VMs run nowhere else, 30-pylon.md). The target starts the `pylon` binary to receive, not `cloud-hypervisor`. Everything else the check refuses (§5) stays refused. QEMU VMs still don't migrate. Asked for by the person steering, 2027-01-01. | Pylon v0.0.13 sends and receives a VM with `--pylon` (its spec 13): the source leaves its `pylond` before it sends the last state, and the target registers the VM with its own once the state is restored. If the target can't, the receive fails and the guest carries on at the source, registered again, which is decision 9's cancel. |
| 30 | **Each Pylon VM records what it booted with: `status.boot_pylon`**, written at each launch and kept by a migration, as `boot_cpuid` is: the Pylon release, the park mode (`kvm` or `vmm`) and the host's TSC rate in kHz. Without it the check refuses ("its node recorded no Pylon facts when it booted; restart it once"), and so it does for a release before v0.0.13. | The VM keeps its `--pylon` options and its TSC rate for as long as it runs, whatever node it is on, so the comparison is with the VM's values and not its present node's. A VMM started before the node's Pylon was upgraded is still the old one. |
| 31 | **Each node reports what a Pylon VM needs of it:** `versions.pylon`, what `pylond --version` prints (the two binaries come from one release, P14); `features.scx_pylon`, whether `scx_pylon` is attached (P15's test), read again at each report; and `cpu.tsc_khz`, the rate KVM gives a new vCPU, read by the boot step (decision 11) and written to `/run/glidex/kvm-cpuid.json`. | `pylon --version` prints only Cloud Hypervisor's version (decision 28). `pylond` can be restarted with or without `scx_pylon` at any time, so that is not a boot-time fact. The control plane can't open `/dev/kvm` (decision 11). |
| 32 | **A target fits a Pylon VM when**, besides §9's CPUID and P23's running `pylond`: its Pylon release is the VM's or newer; its `tsc_khz` is within 250 ppm of the VM's; and, for a VM that parks in KVM, `scx_pylon` is attached there. A VM that parks in the VMM fits with or without it. A fact the target doesn't report refuses it. Each refusal says what is missing, with both values. | These are Pylon's own refusals (its spec 13 §3.2 and §3.5, and `pylond`'s for a `park=kvm` VM). Pylon makes them only after the memory is copied. Checking first refuses in a second what would otherwise cancel after minutes, and keeps the scheduler from choosing such a node. Pylon's own check stays the last word. |
| 33 | **After a move, the target applies the VM's CPU policy again.** The received instance keeps `launched_max_vcpus` but not `applied_cpu_policy`, so the VM controller's next round sends `min_vcpus`, `max_vcpus` and `cpu_weight` to the target's `pylond` (30-pylon.md §4.3). | The received VMM registers with the policy it booted with. A policy changed since was given only to the source's `pylond`, and a record that says it is applied would keep the controller from sending it. |
| 34 | **The target's seed follows the VM's park mode, not the host's.** A Pylon VM's seed holds Pylon's guest agent only when the VM parks in KVM (P19). On a target, that is `boot_pylon`'s mode. | The seed is a disk the guest has open. Made for the host's mode, a `park=vmm` guest on a host with `scx_pylon` would find a disk with other contents and, perhaps, another size. |
| 35 | **A VM that parks in KVM doesn't migrate until M15 has passed** (O10, settled 2027-01-01). The check refuses a VM whose `boot_pylon` says `kvm`, with that reason. Decision 32's rule for it is built with the rest and takes over when M15 passes and this refusal is lifted. | Moves of `park=kvm` guests between hosts have run on aarch64 only, where glidex has no Pylon VMs. No node of the test cluster attaches `scx_pylon`, so nothing that runs there today is refused by this. |

## 3. LM0: the cold move

What is built (24-storage.md §9, S4):
- `place` checks the VM:
  - it is stopped, or Lost;
  - every disk is on a shared datastore;
  - no host-path root, no `vfio_devices`, no `scope: node` network.
- It clears the placement and pins the target.
- It runs a placement pass, which picks the target's pool devices and
  NUMA layout as it would for a new VM, and moves the disks' workers.

The launch on the target:
- rebuilds the cloud-init seed (`controller/vm.rs`, "regenerated on
  every launch");
- creates the NICs' taps through netd;
- preempts a stale `hyperstor-vhost` hold left on the old node (S26).

LM0 adds (**built**):
- **API:** `StartVmRequest.node` (optional; a node id or name), and
  `POST /vms/{id}/start?node=N` over REST.
  - With a node, `start_vm` checks `placeVm` on the VM. Then
    `VmManager::start_on` checks `If-Match` and, unless the VM is
    already placed on `N`, calls `place_vm(N)`. Last, it sets the power
    to running.
  - Nothing changes if any check fails: `403` without `placeVm`, `400`
    with `place`'s reason, `409` when the VM isn't stopped, `412` on a
    stale `If-Match`.
  - If the scheduler finds no room on the node, the VM is placed nowhere
    and waits, as `place` leaves it today. Its power is still set to
    running, so it starts once room is there; the answer shows it
    waiting.
  - If a quota refuses the start, the VM stays placed on `N`, stopped.
- **gxctl:** `start <vm> --node N`.
- **UI:** the "Place on another node" dialog gets **Place and start**,
  enabled once a node is chosen. It is shown, as the dialog is, to those
  with `placeVm`.
- **Docs:** `operator-guide/datastores.md` (placing and starting in one
  step), `clusters.md`, and the REST reference.
- **Tests:**
  - `cluster_tests.rs::a_vm_on_shared_disks_is_placed_again_when_stopped_or_lost`:
    - a stopped VM on shared disks started with a node is placed there,
      its power set to running, and its disk's worker moved with it;
    - one with a node-local disk is refused with `400` and stays stopped
      where it was;
  - `security_tests.rs::starting_on_a_node_takes_place_vm`: a project
    owner, who may start the VM, gets `403` for a start naming any node,
    and the VM stays stopped.
- **Host check (the test cluster, when the person steering agrees):**
  - a VM with a hyperstor root disk and a cluster-network NIC, stopped
    on node-a and started with `--node node-b`;
  - it boots, a file written before the move is intact, and the MAC and
    address are the same;
  - the volume's hold is `vhost:node-b`, and node-a's `hyperstor-vhost`
    has let go of it.

## 4. Live migration, step by step

The migration record `status.migration` holds:
- `target`, `phase`, `started_at`, `updated_at`;
- `downtime_ms`, from the request;
- `placement`: the target's placement, reserved by the leader. The
  scheduler counts it on the target while the migration is in progress;
- `delegates`: each hyperstor disk's delegate id, from the source;
- `received`: the target's instance, once the guest runs there;
- `sent`: the source's Cloud Hypervisor has exited after the send;
- `source_released` and `target_released`: each side has let go of its
  part;
- progress, from the source while it sends (34-operations.md OP2
  task 3): `bytes`, what its relay has carried to the target so far
  (the guest's memory, each pass over the pages dirtied again, and the
  configuration and device state around them), and `iteration`, the pass
  under way from 1, from Cloud Hypervisor's event monitor
  (`--event-monitor path=<vm_dir>/ch-events.json`: v55 writes
  `migration-started`, then `migration-memory-iteration` with the pass's
  number after each pass is sent, and nothing else of a send's progress;
  it has no API call for it). `dirty_rate` stays 0: v55 reports neither
  the dirty rate nor the bytes of a pass outside its debug log;
- `reason`, when it fails or is cancelled.

Phases: `Checking` → `Preparing` → `Copying` → `Switching` →
`Committed`, or `Cancelling` → `Failed`. `Checking` and `Committed` are
never stored: the check runs inside the request, and the commit clears
the record. A migration is **in progress** while its phase is
`Preparing`, `Copying`, `Switching` or `Cancelling`. A `Failed` record
stays, with its reason, until the next migration replaces it.

Who writes what (decision 13):

| Step | Node | Writes |
|---|---|---|
| Start | Leader | the record: `Preparing`, `target`, `placement`; event `MigrationStarted` |
| Delegates | Source | `delegates` |
| Ready | Target | `Copying` |
| Progress | Source | `bytes` and `iteration` while it sends (`Copying`, or `Cancelling` before the guest moved), only forwards, at most every 2 s, and once more when the guest has left |
| Sent | Source | `sent`, and `Switching` |
| Received | Target | `received` |
| Source released | Source | `source_released` |
| Commit | Leader | the VM's placement and instance; the record cleared; event `Migrated` |
| Cancel | Leader, source or target | `Cancelling` and `reason` |
| Target released | Target | `target_released` |
| Failed | Source, or leader | `Failed`; event `MigrationFailed` or `MigrationCancelled` |

1. **Checking (leader).** The checks of §5. The leader picks the
   target's placement as the scheduler does for a new VM, and writes the
   record in `Preparing`.
2. **Preparing.**
   - The source makes each hyperstor disk's delegate (`delegate`) and
     writes their ids.
   - Then the target:
     - attaches each disk as a delegate, standing by (decision 6);
     - creates the taps (§8);
     - writes the cloud-init seed;
     - starts the shim in **receive mode**: `cloud-hypervisor
       --api-socket` with no VM, then `vm.receive-migration
       unix:<vm_dir>/migration.sock`.

     It then writes `Copying`. A step that fails writes `Cancelling`
     with its reason.
   - Meanwhile, the leader binds each port to both hosts (§8).
3. **Copying (source).** The source's control plane binds
   `<vm_dir>/migration.sock` and relays it to the target (§6). It calls
   `vm.send-migration unix:<vm_dir>/migration.sock` with `downtime_ms`,
   `timeout_s` and `timeout_strategy` (decision 18). Then it waits for
   one of these:
   - its Cloud Hypervisor exits: the guest has left, so it writes `sent`
     and `Switching`;
   - the relay ends and Cloud Hypervisor still runs the guest: the send
     failed, so it writes `Cancelling` with the reason.
4. **Switching.** Cloud Hypervisor pauses the guest, sends the last
   dirty pages and the device state, and resumes the guest on the
   target. The target's receive answers, and its shim reports the
   instance running. The target then promotes each disk (decision 15)
   and writes `received`. When the source sees `received`, it:
   - detaches its disks;
   - removes its taps;
   - releases its shim's instance;
   - writes `source_released`.
5. **Committed (leader).** When the record has `received` and
   `source_released`, one write:
   - sets `placement` to the record's (the target's);
   - sets the instance to the target's;
   - binds the disks to the target, as a placement does;
   - pins the VM to the target, if it was pinned (`spec.node`), as
     `place` does (LM0);
   - clears `status.migration`;
   - records an event `Migrated`.

   The target's VM controller then owns the VM. It finds its own
   instance running, and puts the threads on its CPU pool (decision 17).
   The leader binds the ports to the target alone (§8).

If the source is down for 30 s after `received`, the leader commits
without `source_released`. Its hyperstor hold is let go by S26 when the
source comes back.

**Cancelling.** Any node may write `Cancelling` while the guest hasn't
moved: the leader on `POST /vms/{id}/migrate/cancel` or a time limit,
the target when preparing fails, the source when the send fails. Then:
- the source asks its Cloud Hypervisor to cancel the send
  (`vm.cancel-migration`), if one is running;
- the target stops its receiving shim, detaches its standby disks
  (`detach --force`), removes its taps and seed, and writes
  `target_released`;
- the source then drops each delegate (`undelegate`), and writes
  `Failed` with the reason (decision 15). It doesn't wait for the
  target's release when the target hasn't been `Ready` for 30 s, and it
  drops any delegates left when it finds the record `Failed`.

If the source's Cloud Hypervisor has exited (`sent`), or the target
has `received`, the migration doesn't cancel: it finishes forwards
(decision 14).

**The leader's loop** runs every 2 s over the VMs with a migration in
progress:
- it commits a record with `received` and `source_released`, as in step 5;
- it cancels a migration still `Preparing` after 120 s (decision 18);
- before the guest has moved, it cancels a migration whose target hasn't
  been `Ready` for 30 s, and fails one whose source hasn't, since no
  one else can then cancel the send;
- it fails a migration still `Cancelling` after 120 s;
- it fails a migration whose guest the source sent (`sent`) but the
  target hasn't reported running (`received`) within 120 s of the last
  write: nothing runs the guest then (§11).

A new leader runs the same loop from the records, so nothing is kept
only in a leader's memory.

**Both nodes' controllers.**
- The source's VM controller treats the VM as usual while it is
  `Preparing` or `Copying`. From `Switching` on, it doesn't restart it
  or record its exit as a crash: the guest runs elsewhere.
- The target runs the receiving instance outside its VM controller
  (decision 8), from the record, which an agent receives (§6).
- Each node's netd keeps a migrating VM's taps after a netd restart, on
  both nodes.
- Neither node's hyperstor probe lets go of the disks of a VM with a
  migration in progress (S26).

## 5. What can migrate

`gxctl vm migrate <vm> --check [--node N]` and the UI show these checks
without moving anything. The VM:
- runs on x86_64, or on aarch64 (decision 26), on Cloud Hypervisor or Pylon (decision 29; not QEMU), and is `Running`, not
  paused, with no migration in progress;
- has every disk on a hyperstor datastore whose cluster supports the
  delegate and the dirty log (§7). It has no host-path root and no
  cloud-init seed on a host path;
- has no PCI devices (`vfio_devices` or pool devices), no DPU NICs and no
  vhost-user-net NICs, and no `scope: node` network;
- has no dedicated CPUs and no NUMA policy (decision 17);
- has a target that is `Ready`, whose CPU fits the VM (§9), with a
  Cloud Hypervisor release the source can send to (decision 10), and
  room for the VM's CPU and memory (hugepages too, when the VM uses them);
- if it has a vsock device, has a target at feature level 7 or above,
  whose release runs the vsock relay: on an older node the move would
  work but the guest would get no metadata or tokens (#930, `controller/migration.rs`
  `vsock_target_refusal`, test `a_vsock_guest_is_refused_a_node_without_the_relay`).

## 6. The relay

- On the target, Cloud Hypervisor listens on `<vm_dir>/migration.sock`
  (`receive-migration`). On the source, the control plane listens on
  `<vm_dir>/migration-send.sock`, and Cloud Hypervisor connects to it
  (`send-migration`). The two names differ so that the two ends' files
  never meet, as they would in a test running both nodes in one process.
- The source's control plane accepts that connection. It opens a stream
  to the target, `GET /cluster/v1/migrations/{vm}/stream` upgraded to a
  raw byte stream (`Upgrade: glidex-stream`, as the console relay is),
  through `PeerClient` with the target's node id (C11). It then copies
  bytes both ways.
- The target's control plane accepts the stream only from the VM's node,
  for a VM whose migration record names it as the target, in phase
  `Copying` (`409 not_migrating` otherwise). It connects to its own
  `migration.sock` before answering, so a target where nothing receives
  answers `503 not_receiving`.
- An agent receives a VM's record while the VM is placed on it or its
  migration names it as the target (with the credential the VM names),
  so a target agent has the record to prepare from and to check the
  stream against. A failed migration's last write the target sees says
  `Failed`; its copy goes at its next list.
- The relay never parses Cloud Hypervisor's protocol. It ends when
  either side closes. A broken relay fails the migration, and Cloud
  Hypervisor's own timeouts (120 s on a dead peer) back it up.
- Throughput is measured in LM1 (**verify**): pages of a guest under
  load over the relay, against Cloud Hypervisor's direct TCP between the
  same hosts.

## 7. Disks on hyperstor

The prerequisites are on the hyperstor side, and each has its own issue
in the hyperstor repository:

1. **Dirty logging and draining in `hyperstor-vhost`** (CMKL-APEX/hyperstor#397).
   - Offer `LOG_SHMFD` and implement `set_log_base`.
   - Mark every guest page a request writes, and the used rings, while
     logging is on.
   - When a ring stops with logging on, finish the requests in flight
     before answering `GET_VRING_BASE`, so the target doesn't lose
     them (I161).
2. **The delegate and the handover** (11-frontends.md §11.4, D33; CMKL-APEX/hyperstor#398).
   - The target's `hyperstor-vhost` attaches the volume as the source
     holder's delegate: the socket is open, and it writes nothing.
   - At the switch, the lease passes to it with no blocklist round.
   - If the migration is cancelled, the delegate is dropped, and the
     source keeps the lease.
   - glidex needs this through the vhost control socket (`attach` with a
     delegate-of argument, `promote`, `drop`) and in `list`, so S26's
     probe can tell a delegate from a stale hold.

Both are merged in hyperstor (CMKL-APEX/hyperstor#399 and #400, its
D349–D352), in `hyperstor-vhost`'s control-socket protocol 3. Verified:
there is no cluster-wide feature flag. `hello` answers `"features":
["live_migration"]` for the node's `hyperstor-vhost`, and whether the
storage nodes can hand a lease over is checked by the target's standby
`attach`, which an older cluster refuses (`invalid`) before any memory
is copied.

glidex's side (LM3):
- the driver's `delegate` (source), `attach_delegate` (target, standing
  by), `promote` (target, at the switch; answers the leases being
  fenced), `release_delegate` (source, on cancel) and `detach_forced`
  (target, on cancel, its receiving hypervisor connected);
- the S26 probe lets go only of holds: a disk `list`ed with `"role":
  "delegate"` (a target standing by) is left alone. From the promotion
  until the commit the target holds a disk whose VM is still placed on
  the source, so the probe also skips the disks of a VM with a
  migration in progress (§4);
- the guest resumes on the target before glidex sees the receive end
  and promotes the disks (§4, step 4), so for that moment its disk
  requests reach a volume still standing by. hyperstor holds them until
  the promotion (CMKL-APEX/hyperstor#438, its D381, `--hold-standby`
  30 s by default); an older `hyperstor-vhost` failed them, and LM6's M4
  failed on it before #438. Both answer protocol 4 with
  `live_migration`; since CMKL-APEX/hyperstor#444, `hello` also lists
  `standby_hold` (decision 21);
- each node reports, per hyperstor datastore, `live_migration` and
  `standby_hold` from its `hyperstor-vhost`'s `hello` (the datastore's
  node rows); the check of §5 wants `live_migration` on the source and
  both on the target.

## 8. Networking

- **Before the copy.** The target's netd creates the taps (with the same
  names; they are on another host) and plugs them into `br-int` with the
  same `iface-id`. While a migration is in progress, the leader sets each
  port's `requested-chassis` to `<source>,<target>` and
  `options:activation-strategy=rarp`.
- **After the guest moves.** The source's netd removes its taps
  (`detach_vm_port`) when the source releases (§4, step 4). At the
  commit, the leader sets `requested-chassis` to the target alone and
  clears the strategy. After a cancel, it goes back to the source alone.
- **The guest's announcement.** Cloud Hypervisor's virtio-net announces
  the guest after resume only when the guest negotiated
  `VIRTIO_NET_F_GUEST_ANNOUNCE`. Without it, OVN's `rarp` activation
  waits for the guest's first packet from the target (**verify** with
  the Ubuntu and Debian images, and an idle guest).
- Port security, address sets and DHCP options are on the logical port,
  so they move with it unchanged.

## 9. CPU compatibility and versions

- **Each node reports** in its status (`cpu`):
  - the 32 CPUID registers Cloud Hypervisor v55.0 compares on a migration's target (`check_cpuid_compatibility`: its `checked_feature_entry_list` and AMD's leaf 0x8000_0021 EAX), from what its KVM offers (`KVM_GET_SUPPORTED_CPUID`);
  - vendor, family, model, stepping, microcode and the host kernel, to show people.
- **Each VM records** the same registers from its node at each launch (`status.boot_cpuid`). A migration keeps it, since the guest keeps it.
- **A target fits** when, register by register, it passes Cloud Hypervisor's comparison against the VM's boot CPUID: most are a bitwise subset, the highest subleaves are compared as numbers, KVM's signature must be equal, and AMD's leaf 0x8000_0021 EAX has its own rule (§0 #11). A register the VM's record lacks, recorded at a launch before glidex knew v55's list, isn't compared: Cloud Hypervisor's own check, which sees the VM's CPUID, decides it. Its release must also receive from the source's (decision 10). This compares what each KVM offers, not the CPUID Cloud Hypervisor then gives the guest; Cloud Hypervisor adjusts both the same way from the same configuration, and its own check on the target stays the last word. The exception is the bits Cloud Hypervisor sets in every guest whatever KVM offers: leaf `0x1` ECX HYPERVISOR and TSC_DEADLINE_TIMER, and EDX MTRR. Those count as set on both sides. Kernel 6.8's KVM doesn't list the two ECX bits and 6.17's does, so comparing them would refuse a 6.17-booted VM a 6.8 target that takes it (#585).
- The scheduler's choice for `migrate` without a node, and the check, keep to targets that fit. `gxctl node <id>` and the host page show the CPU and kernel, and the check names the first register that doesn't fit, and the bits the target lacks.
- KVM's CPUID is read as root at boot into `/run/glidex/kvm-cpuid.json` (decision 11). A kernel upgrade, which changes what KVM offers, needs a reboot, which writes the file again.
- **On aarch64** (LM7): each node reports its vCPU's ID registers, their writable masks and its SVE vector lengths (decision 24); each VM records its node's at each launch (`status.boot_arm`); a target fits by decision 25. `gxctl node <id>` shows the MIDR's part and revision with the CPU.
- When CPU profiles are released and lose "experimental", a later milestone can let a cluster pick a profile, so every host offers the same CPUID (§13 O1).

## 10. API, clients and permissions

- **REST:**
  - `POST /vms/{id}/start?node=N` (LM0);
  - `POST /vms/{id}/migrate {node?, downtime_ms?, check?}`;
  - `POST /vms/{id}/migrate/cancel`.
- **RPC:** `VmService.MigrateVm` and `CancelMigration`, and
  `StartVmRequest.node`.
- **gxctl:** `start <vm> --node N`, `migrate <vm> [--node N] [--check]
  [--downtime-ms MS]`, `migrate <vm> --cancel`. It follows progress, as
  `start --wait` does: through the migration's operation
  (`WatchOperation`) when the start answers one, printing the phase, the
  pass and the memory sent, and exiting non-zero when it fails or is
  cancelled (34-operations.md OP2 task 3); the VM's record otherwise.
- **The record** is `status.migration` in the VM (REST and RPC
  `Vm.status.migration`): the target, the phase, its times and the
  reason. The node-to-node fields of §4 (delegates, the reserved
  placement, the instances) aren't in the API.
- **While a migration is in progress**, `stop`, `restart`, `place`,
  `start --node` and `delete` answer `409 migrating` (decision 16), and a
  second `migrate` answers `409` too. `migrate/cancel` on a VM with no
  migration in progress answers `409 not_migrating`.
- **UI:** "Migrate…" on a running VM's page, for those with
  `migrateVm`: a node list with each node's reason when it can't take
  the VM, the downtime, then progress and a Cancel button (decision 20).
  With an operation, the progress is the operation's (its phase, a bar
  of `done` of `total`, its message) and Cancel is `CancelOperation`.
- **Cedar:** `migrateVm` in `node.drain` and `host-scoped`.
- **Events:** `MigrationStarted`, `Migrated` (with the downtime Cloud
  Hypervisor reports), `MigrationFailed` (with the reason) and
  `MigrationCancelled`.
- **Metering:** the VM's usage moves at the switch (decision 19). Source
  and target each record their part, divided at `sent_at`.

**Long operations (34-operations.md OP2).** A migration becomes an operation of kind `migrate`, which follows `status.migration` and doesn't replace it (34-operations.md D19–D23): it gets an id, `gxctl op`, a uniform cancel, and the summary and audit of operations. The routes above stay. Built (OP2 task 1): the start writes the record and its operation together, `status.migration.operation` and `Vm.operation` name it, and `MigrateVmResponse.operation` answers it. Built (OP2 task 2): `migrate/cancel` and `CancelMigration` cancel through the operation when the migration has one (answering it too, and as before otherwise), and every `409 migrating` above carries the operation in `details.operation`. Built (OP2 task 3): the source fills `bytes` and `iteration` (§4, §14), `gxctl migrate` follows the operation, and the VM page shows the operation's progress and cancels through it.

## 11. Failures

| When | What happens |
|---|---|
| A check fails | Nothing starts. The answer names the reason. |
| Preparing fails (delegate, taps, shim) | `Cancelling` with the reason. The target cleans up, the source drops the delegates, and the record goes `Failed`. The VM never stopped. |
| Preparing takes over 120 s | The leader writes `Cancelling`, and the same follows. |
| The copy doesn't converge in `timeout_s`, the relay breaks, or someone cancels | `vm.cancel-migration` on the source (decision 10). The guest keeps running there. The target cleans up, and the delegate is dropped. `Failed`, with event `MigrationCancelled` for a cancel asked for, `MigrationFailed` otherwise. |
| A cancel after the guest has moved | Ignored: the migration finishes forwards (decision 14). |
| The target's Cloud Hypervisor refuses (CPUID, version) | Cloud Hypervisor resumes the source. `Failed` with its reason. |
| The source node dies while Copying | The target's receive fails. The VM is the source's, which is down: it is `Lost` as today, and recovering it needs a fenced forget (S10, S23). After 30 s the leader writes `Failed`, and the target cleans up. |
| The source node dies after the target has `received` | After 30 s the leader commits without `source_released` (§4). |
| The target dies while Copying | The send fails, and the source resumes the guest. After 30 s the leader writes `Cancelling`; the source drops its delegates and writes `Failed`. The target cleans up when it comes back and reads the record. |
| The guest left the source, but the target doesn't run it | The source's Cloud Hypervisor exited after the send, so the source writes `sent`; the target's receive failed, so it never writes `received`. After 120 s the leader writes `Failed` with the reason. The VM's instance on the source has exited, so its controller records the exit and the VM is stopped (D12); the target lets go of what it prepared. |
| The guest reboots during the copy | On v53 the source's Cloud Hypervisor stops with a fatal error, and the target aborts (§0 #9): the VM is `Failed` on the source, and glidex says why. **Verify** on v55: if the source's hypervisor exits, the row above applies. |
| The leader changes | The new leader runs the same loop from the records (§4). A target running the guest has written `received`, so the leader commits; otherwise each time limit still holds. |
| The target runs the VM, but the commit write fails | The target keeps it, and the leader retries the commit on its next round. The source's controller sees a migration in `Switching` and doesn't restart the VM. |
| A node restarts mid-way | It reads the record and carries on from its phase: each step checks what is already done (a delegate made, a disk attached, a shim running) before doing it. |

## 12. Milestones

| Milestone | What | Tests and checks |
|---|---|---|
| **LM0** Cold move | §3: `StartVmRequest.node`; `start --node`; the UI's **Place and start**; docs | Cluster tests of §3. Host check: a hyperstor VM from node-a to node-b, stopped (the test cluster). |
| **LM1** Spike and versions | Cloud Hypervisor v54.1 in the installer, with `nested=on` (decision 10). By hand on node-a and node-b: a migration of a VM booted from a kernel and initramfs with no disk, over a unix socket bridged between the hosts and over TCP. | Findings in §0 #7–#10 (spike run 2026-11-19 on v53.0). The functional tests on v54.1. Not yet: the relay against TCP with a guest that writes its memory, a tap NIC, and the spike on v54.1. |
| **LM2** CPU compatibility | `cpu` in node status (KVM's CPUID and the host's CPU and kernel), `boot_cpuid` on VMs, the fit check; the host page and `node show` | Unit tests: the superset check on recorded CPUID. Host: node-b's CPUID fits node-a, and node-a's doesn't fit node-b, as §0 #7 found (on v53; on v55 neither fits the other, §14). |
| **LM3** hyperstor | The driver's delegate calls; S26's probe leaves a target standing by alone; the feature check (§7) | Unit tests with a fake vhost control socket. hyperstor's issues are done (#399, #400). |
| **LM4** The migration | `status.migration`, the leader's steps, receive mode in the shim, the relay, OVN two-chassis binding, the commit, cancel and recovery; the API, RPC and gxctl | Cluster tests: the record's steps and who may write them, cancel, each time limit, a leader change mid-way; each end with a stand-in Cloud Hypervisor run by the real shim, the test playing the other end. |
| **LM5** UI, metering, docs | The tasks below | UI e2e of the dialog and the progress. Unit tests of the source's last reading and the 5-minute rows kept by node. |
| **LM6** Host checks | The checks M1–M10 below, on the test cluster | Results in this spec's status, with the date, the build and pass/fail; the full logs in glidex-apex. |
| **LM7** aarch64 | Decisions 24–26, the tasks below | Unit tests of the capture's parsing and of the fit, field by field, against the kernel's rule. Host check M11 on two aarch64 hosts. |
| **LM8** aarch64 hosts of one chip | Decision 27, the tasks below | Pylon's restore test against KVM; unit tests of the core-kind fit; M11 again. |
| **LM9** Pylon VMs | Decisions 29–35, the tasks below | Unit tests of each refusal; a cluster test of the receive with the `pylon` binary. Host checks M12–M15 (O9). |

LM4's tasks, one PR each:
1. **The checks**: `MigrateVm` with `check` (§5), the Cedar action `migrateVm`, `gxctl migrate --check`. Without `check` the API answers `501` until task 6.
2. **Receive mode**: the shim starts Cloud Hypervisor with no VM and calls `vm.receive-migration` (`launch.json` `receive`, phase `receiving`, exit cause `migration_failed`; 12-reconciliation.md §8.1). Also the Cloud Hypervisor client's call, the receiving command line and the VM's `migration.sock`. The target's preparing and starting that instance, which belongs to the migration and not the VM's controller (decision 8), is task 5.
3. **The relay** (§6): the stream endpoint and both ends.
4. **The record and the leader** (§4): the record's fields, `status.migration` in the API, and the target's writes to it, checked by the leader (decision 13). The leader's start (the reserved target placement, counted by the scheduler), its loop (the commit, the time limits, the dead nodes), and `migrate/cancel` (REST, RPC `CancelMigration`, `gxctl migrate --cancel`). OVN's two-chassis binding (§8). The `409` while migrating (decision 16), the check for dedicated CPUs and NUMA (decision 17), and S26 and netd keeping a migrating VM's disks and taps. `migrate` without `check` still answers `501`, because no node acts on the record yet.
5. **The target's steps**: preparing (delegate attachments, taps, seed, the receiving shim), `Copying`, the promotion and `received`, and its cleanup on a cancel or failure (`target_released`).
6. **The source's steps and the whole migration**: the delegates, the relay and `send-migration` (the Cloud Hypervisor client's `send_migration` and `cancel_migration`), `sent` and `Switching`, the source's release; its VM controller leaving a sent VM alone; the leader's limit on a sent guest that doesn't start on the target; `migrate` without `check` and `gxctl migrate`. Tested in a cluster test of the source with the target played by the test, as task 5's plays the source: one test process shares each VM's runtime directory among its nodes, so the two ends can't both run there. The whole migration on two hosts is LM6's.

### LM5's tasks, one PR each

1. **The UI** (decision 20): `migrateVm` and `cancelMigration` in the
   UI's API, `migration` in its VM type, the **Migrate…** dialog with the
   check's answer and the downtime, the progress and **Cancel** on the
   VM's page, a migrating VM not settled (the page keeps refreshing), and
   a UI e2e with the calls answered by stand-ins (each phase, a refused
   node with its reasons, a cancel). Also the stale proto comment on
   `MigrateVm` ("only `check` is served yet").
2. **Metering's split** (decision 19): `sent_at` in the record; the
   source's last reading and its runs ended at `sent_at` before it
   releases; `received_usage` in the target's instance and the
   `migration.cpu.used` and `migration.vmio.*` meters (13-metering.md's
   meter table and the usage UI's lines); 5-minute rows kept apart by node and combined when queried;
   what a disk's metering does when the commit binds it to the target
   (checked, and fixed the same way if it loses or overwrites). Unit tests
   of each, and a check in LM6 (M10).
3. **Docs:** the operator guide's migration section gets the UI; the
   stale "no live migration" line in `datastores.md`'s limits goes; the
   gxctl reference gets `migrate`; the user guide's usage page says how a
   migrated VM's usage is split; troubleshooting gets the migration
   errors and what to do about each.

### LM6: the host checks

The first migrations with both ends running. Each check is run on the
test cluster when the person steering agrees, one at a time, and its
result row goes in §14 with the date, the build and pass/fail. The full
log, with host names, goes to glidex-apex (`clusters/apex/glidex-records/`,
spec 32's file).

**Before any check:**
- Every host runs glidex at or after LM4 (`b744036`), with Cloud
  Hypervisor v55.0, and hyperstor with `live_migration` on every node
  (`GET /datastores/<id>` node rows), and `standby_hold` since
  decision 21.
- The VMs are scratch VMs in a test project: a hyperstor root disk, one
  NIC on a cluster network, on the shared CPU pool, no PCI devices.
  Each is started after the hosts' upgrade, so it runs v55 and has a
  `boot_cpuid` from v55's list.
- `gxctl migrate <vm> --check` is read first for every pair used. Pairs
  it refuses are recorded with its reasons, not forced.
- The cluster is noted: which hosts have `scx_pylon` attached, and each
  host's kernel. KVM's CPUID differs between kernels (§0 #7), and a
  received guest keeps the source's `core_scheduling` (§14).

**The checks.** node-a and node-b are two hosts whose CPUs fit both
ways (the same kernel); node-c is one that fits only one way, where
there is one.

| # | Check | Pass |
|---|---|---|
| M1 | **An idle guest**, node-a → node-b, then back. | Each `gxctl migrate` ends `Migrated`; the guest's uptime and its processes carry on; `migration` is gone from the VM, placed on the other node. On the source: no shim, no taps, no `hyperstor-vhost` attachment of the volume. On the target: the volume held there (`list`, not `delegate`). The port's `requested-chassis` names the target alone, with no `activation-strategy`. |
| M2 | **A ping across the move.** From another VM on the same network, `ping -i 0.1` the guest through M1's move. Also with an idle guest that sends nothing itself. | The loss is recorded, as packets and as time. Pass if traffic resumes on its own within a few seconds; whether the guest announced itself (`VIRTIO_NET_F_GUEST_ANNOUNCE`) or waited for its first packet is noted (§8 verify). |
| M3 | **Memory under load.** A 4 GiB guest running `stress-ng --vm 2 --vm-bytes 75%` while it moves. | It converges within `timeout_s`, or is cancelled cleanly and keeps running on the source; either way the guest is intact. The copy time, the downtime Cloud Hypervisor reports and the bytes sent are recorded; with the copy time against the 1 Gb/s line rate, this is the relay's throughput (§6 verify). |
| M4 | **Disks under load.** `fio --verify=crc32c` writing to the root disk throughout a move, then a verify pass. | No I/O error in the guest or in fio, and the verify passes. hyperstor's logs show no refused write at the switch (§7: the guest resumes a moment before the promotion; verify whether hyperstor holds those requests). |
| M5 | **Cancel.** M3's guest, `gxctl migrate --cancel` while it copies. | `Failed` with `MigrationCancelled`; the guest runs on the source throughout. On the target: no shim, no taps, no attachment. On the source: the volume held, its delegate gone. A second migration of the same VM then works. |
| M6 | **The target's control plane stopped mid-copy** (`systemctl kill` of the control plane on the target, M3's guest). | The guest keeps running on the source. The record goes `Cancelling`, then `Failed` (decision 18). After the control plane starts again, the target holds nothing of the VM. |
| M7 | **The refused direction.** node-b's guest to node-c, where `--check` refuses it. | `migrate` is refused with the check's reason and nothing moves. If the check let a pair through that Cloud Hypervisor then refuses, the receive fails, the guest stays, and the record says why. |
| M8 | **sched_ext across the move.** A guest from a host without `scx_pylon` attached to one with it, and back. | Both work; or the receive is refused and the guest stays on the source, and the reason is recorded for a decision (§14). |
| M9 | **A guest rebooting during the copy** (`reboot` in M3's guest as the copy starts). | The guest ends running on one node, or the VM ends stopped with the reason in its events (§11); never running nowhere with the record left behind. |
| M10 | **Metering across the move** (after LM5 task 2). M1's guest, its usage for the hour of the switch. | The hour's VM rows from both nodes sum to the hour, with no gap at the switch beyond a sampling period's rounding and no overlap; the 5-minute rates show both nodes' parts. |

### LM7's tasks, one PR each

1. **The record** (decision 24): the aarch64 capture in `glidex-hv-client`'s `cpuid`, `arm` in the boot file, `cpu.arm` in node status (REST, RPC `NodeCpu.arm`), `gxctl node` showing the CPU part.
2. **The fit and the move** (decisions 25, 26): the generated field table and its script, the fit, `status.boot_arm` at launch, the check's use of both, and the x86_64-only refusal lifted. Docs.
3. **M11 on two aarch64 hosts** (below).

### LM8's tasks

1. **Pylon** (`CMKL-APEX/pylon`, its own rules): the aarch64 restore leaves the three implementation registers out, with a test against KVM; then a Pylon release with it.
2. **The record and the fit** (decisions 27, 28): each node's kinds of core (`cpu.arm.cores`: MIDR and REVIDR, from sysfs, written by the boot step); the installer's `vmm.json` and the node's `versions.vmm`; `boot_arm` keeps the cores; where the target's VMM leaves the registers out, the fit skips MIDR, REVIDR and AIDR and needs every kind of core the VM's boot node had (a VM that booted before cores were recorded is refused until it restarts). REST, RPC and `gxctl node`. Docs.
3. **The installer** (decision 27): on aarch64, Pylon's `cloud-hypervisor-static-aarch64` from the pinned Pylon release at the `cloud-hypervisor` path, with its sha256. Its `--version` says only `cloud-hypervisor v56.0.0`, so which VMM a node runs comes from the installer's record (decision 28), in task 2.
4. **M11 again**, on the same two hosts.

| # | Check | Pass |
|---|---|---|
| M11 | **aarch64.** On two aarch64 hosts with the same CPU: each node's `cpu.arm` is filled; M1 and M2 across them. `migrate --check` of a VM to a node whose record is edited to offer less refuses it, naming the register. | Each move ends `Migrated` with the guest carrying on, as in M1. The check's reason names the register and field. |

### LM9's tasks, one PR each

1. **The facts** (decisions 30, 31): `tsc_khz` in the boot step's file and
   the node's `cpu`; `versions.pylon` and `features.scx_pylon`;
   `status.boot_pylon` at launch. REST, RPC, `gxctl node <id>` and the
   host page.
2. **The check** (decisions 32, 35): each refusal, for the VM and for each
   target, and the same rule in the scheduler's choice. A Pylon VM is
   still refused as such until task 3.
3. **The move** (decisions 29, 33, 34): the target receives with `pylon`,
   its seed follows the VM's park mode, the received instance drops the
   applied policy; the refusal of Pylon VMs lifted. Docs: the operator
   and user guides, and the comparison's list of gaps.
4. **The host checks** below, on nested nodes first and then on two hosts
   (O9).

| # | Check | Pass |
|---|---|---|
| M12 | **A Pylon guest there and back**, with a counter synced to its disk and a ping from another VM (M1, M2). | M1's criteria. On each target `PylonManaged` is `True` within a minute and the source's `pylond` no longer lists the VM. The guest logs no soft lockup or RCU stall for 10 minutes after each move, compared with a second Pylon VM that never moved. |
| M13 | **A policy changed while running**, then a move. | The target's `pylond` lists the new minimum, maximum and weight. |
| M14 | **A target whose `pylond` stops mid-copy.** | `Failed`; the guest carries on at the source, and `PylonManaged` is `True` there again. |
| M15 | **A `park=kvm` guest** between two hosts with `scx_pylon` attached, and `--check` to one without it. | M12's criteria; the check refuses the host without it, and nothing moves. |

**Not in LM6:** QEMU and Pylon VMs, PCI devices and DPU NICs, dedicated
CPUs and NUMA policies (none migrate in v1, §1 and decision 17), and a
leader change mid-way (LM4's cluster tests cover it).

Dependencies: LM0 needs nothing. LM1 → LM2 → LM4. LM3 needs hyperstor's
issues. LM4 needs LM2 and LM3. LM5 and LM6 need LM4. LM7 needs LM2 and LM4; M11 needs hyperstor running on aarch64 (O7) and two hosts whose KVMs give the same MIDR, or LM8.

## 13. Open questions

- **O1 CPU profiles.** When they ship in a release and lose
  "experimental", should glidex generate a profile for a chosen set
  of hosts (for example, all of a cluster's EPYCs) and place it on every host?
  Decision 4 doesn't use them until then.
- **O2 Direct transport.** If LM1 shows the relay too slow for large
  guests, should Cloud Hypervisor's own TCP with `tls_dir` and several
  `connections` come next?
- **O3 Shared-directory datastores.** Moving the shim's lock file (S16)
  to the target at the switch, and NFS's own behaviour during a move.
- **O4 Drain and evacuation.** Should `node drain` migrate running VMs
  that can migrate, and stop the rest? Settled 2026-12-05 by
  34-operations.md O15: no; `node drain` stays a mark, and
  `gxctl node evacuate` migrates what can move and leaves the rest
  running (the `evacuate` operation, D33–D35).
- **O5 Nested virtualization.** Settled 2026-11-19: on by default
  (decision 10).
- **O6 Who reads KVM's CPUID (LM2).** Settled 2026-11-19: a root step
  at boot (decision 11).

- **O8 Implementation registers across hosts (§0 #14).** Settled
  2026-12-16: (a), in Pylon's VMM, used for Cloud Hypervisor VMs on
  aarch64 (decision 27). Cloud
  Hypervisor restores MIDR, REVIDR and AIDR, and a host whose KVM gives
  another MIDR refuses them, so two hosts with the same chip but a
  different boot core can't exchange VMs. The choices: (a) Cloud
  Hypervisor doesn't restore the three when the capability is off,
  since the guest reads the core it is on, not the saved value; the fit
  then compares the cores the hosts have rather than KVM's one value,
  which needs each node to record its cores' MIDRs; (b) Cloud Hypervisor
  turns the capability on, so the three are the VM's and travel with it,
  but the guest then sees one MIDR on every core, a change for guests on
  a chip with two kinds of core; (c) neither: aarch64 VMs move only
  between hosts whose KVMs give the same MIDR. (a) is the smallest
  change to what a guest sees. Upstream has neither (a) nor
  (b) (2026-12-16).

- **O7 Shared storage on aarch64 for M11.** A glidex move needs the
  VM's disks on hyperstor (§1), and hyperstor isn't built or tested on
  aarch64. Settled 2026-12-15: build hyperstor for aarch64 and run M11
  in full on both hosts; what hyperstor needs for that is hyperstor's
  work.

- **O9 Where LM9's host checks run.** Settled 2027-01-01: (c), nested
  nodes first, then the 6.8 node's kernel upgrade, whose reboot is asked
  for when it is due. Two x86_64 hosts must have the same
  TSC rate and fit each other's CPUID. Read on 2027-01-01, no pair of the
  test cluster's four x86_64 nodes does. Two have the same CPU model and
  TSC rates 1 kHz apart (2,245,780 and 2,245,781), but run kernels 6.8 and
  7.0, and each refuses the other's CPUID. A third takes one of those
  two's guests by CPUID, but its TSC runs at 2,800 MHz. The fourth is
  another CPU generation. And `pylond` runs with `--no-scx` on all four,
  so every Pylon VM there parks in the VMM. The choices:
  (a) upgrade the 6.8 node's kernel to 7.0, which needs a reboot, and
  check that the pair then fits both ways **(verify)**; M12–M14 run there
  with real hosts and hyperstor;
  (b) two nested nodes as VMs on one host, with one TSC rate and one
  CPUID, and no change to a host; whether Pylon and hyperstor run well
  enough nested isn't known **(verify)**;
  (c) both, (b) first. M15 needs `scx_pylon` attached on two nodes as
  well, which waits for the same decision as M8.
- **O10 Is `park=vmm` enough to release on?** Settled 2027-01-01: yes,
  with `park=kvm` moves refused until M15 has passed (decision 35). In Pylon's own x86_64 run a
  `park=vmm` guest stalled before and after its move, and so did one that
  never moved (Pylon's spec 13 §9.2). That run started the guests on one
  active vCPU; glidex starts a `park=vmm` guest with all of them active
  and without the guest agent, because of that stall (P18, P19). Whether
  glidex's guests stay healthy after a move is what M12 shows. If M12
  passes and M15 can't run yet, should LM9 ship with `park=kvm` moves
  refused until M15 has passed, or allowed on Pylon's aarch64 results?

## 14. Status

| | |
|---|---|
| **Spec \| Code** | LM9 (Pylon VMs) task 3 built (decisions 29, 33, 34): the check refuses only QEMU VMs for their hypervisor; a target receives a Pylon VM with the `pylon` binary (`receive_args`); its seed is made for `boot_pylon`'s park mode; the received instance keeps no applied CPU policy (`take_over`), so the next round sends it; Pylon is launched with `--event-monitor` too, so a send's passes are reported. LM9 task 2 built (decisions 32, 35): `migrate --check` and `migrate` refuse a Pylon VM with no `boot_pylon`, one from before v0.0.13 and one that parks in KVM (`pylon::migration_refusal`), and a target by its Pylon release, TSC rate and `scx_pylon` (`pylon::target_refusals`); `migrate` without a node chooses among the targets left. LM9 task 1 built (decisions 30, 31): `glidex-vm-shim --kvm-cpuid` reads a new vCPU's TSC rate (`KVM_GET_TSC_KHZ`) into the boot file's `tsc_khz`; a node reports `cpu.tsc_khz`, `versions.pylon` (from `pylond --version`) and `features.scx_pylon` (REST, RPC, `gxctl node <id>`, the host page); each launch of a Pylon VM records `status.boot_pylon`, its park mode read from the command line launched. A fork's restore records none, as its VMM keeps its parent's options, so it has to restart once to migrate. LM8 task 1: Pylon v0.0.13 has the restore fix (pylon#166). LM8 task 3: on aarch64 the installer puts Pylon v0.0.13's `cloud-hypervisor-static-aarch64` at the `cloud-hypervisor` path, checked by sha256 (GitHub's digest), with or without `--with-pylon`. LM8 task 2 (decisions 27, 28): `cpu.arm.cores`, each kind of core's MIDR and REVIDR from sysfs, written by the boot step and kept in `boot_arm`; the installer's `/usr/local/share/glidex/vmm.json` (source, release, sha256) on every architecture, and the node's `versions.vmm` while the binary's sha256 matches it; `arm_id::fits_with`, which on a target whose VMM is Pylon from v0.0.13 skips MIDR, REVIDR and AIDR and needs every kind of core the VM booted on (a VM without recorded cores is refused until it restarts); REST, RPC (`ArmCpu.cores`, `Versions.vmm`) and `gxctl node <id>`; the operator guide. A target's CPU refusal names the node once (`cpu_fits` no longer adds it; the check puts it before each reason). LM7 task 2 built (decisions 25, 26): `glidex_hv_client::arm_id::fits`, KVM's `arm64_check_features` with its three overrides and the setters' outright refusals, field types from the generated table; `status.boot_arm` on VMs at each launch; `node::cpu_fits` takes it on aarch64; the migration check needs `boot_arm` on an aarch64 node and no longer refuses aarch64; the operator guide says what an aarch64 target needs. LM7 task 1 built (decision 24): on aarch64 `glidex-vm-shim --kvm-cpuid` makes a throwaway VM and vCPU with Cloud Hypervisor v55.0's features and writes `arm` (`glidex_hv_client::arm_id::ArmCpu`: the registers KVM keeps per VM with their values and writable masks, the SVE vector lengths, and whether PMU, SVE and EL2 were used); `cpu.arm` in node status (REST, RPC `NodeCpu.arm`, `gxctl node <id>`); register names and field types generated from Linux v7.0 by `scripts/dev/gen-arm-ftr.py` (`arm_id/ftr.rs`). Progress built (34-operations.md OP2 task 3; §4): Cloud Hypervisor is started with `--event-monitor path=<vm_dir>/ch-events.json` (`EVENTS_FILE`), also in receive mode; the source's relay counts what it carries to the target (`relay_migration`'s `sent`), and `send_guest` writes `bytes` and the pass (`glidex_hv_client::events::migration_pass`, from the events since its send began) into the record when they change, at most every 2 s (`ProgressWrites`) and once more when the guest has left, never back, and only while `Copying` or `Cancelling` before the guest moved; the leader's check of the source's writes (`source_may_write`) refuses progress outside those phases or going back, and the target's (`target_may_write`) refuses any. `dirty_rate` stays 0. Decision 22 built: each node's sweep of receiving shims no migration brings there (`leftover_receivers_round`, every 10 s), released as a target releases; a running guest there only logged. Decision 21 built: `standby_hold` in a hyperstor datastore's node rows (REST, RPC `DatastoreNode.standby_hold`), from `hello`, and the check of §5 refuses a target without it. LM2's and LM0's host checks are in §14 Tests. LM5 task 3 built: the operator guide's migration section gets the web UI, the events and a table of failure reasons with what to do; the stale "no live migration" limit in `datastores.md` goes; the gxctl reference gets `migrate`; the user guide's usage page gets the migration meters and how a migrated VM's usage is split. LM5 task 2 built (decision 19): `sent_at` in the record, written with `sent`; the source's metering ends the VM's runs at `sent_at` and takes a last reading before it releases (`Meter::sample_vm_now`); the target records `received_usage` in the instance it reports, and metering counts the receive as `migration.cpu.used` and `migration.vmio.*`, once, and the guest's `cpu.used` and `vmio.*` from there (`Origin::ValueAt`); a cluster's 5-minute rows are kept by node (`<key>@<node>`), so the switch hour's rows add up instead of one replacing the other; the usage page lists `migration.cpu.used`. Disks: a disk's metering doesn't follow its VM's node, so the commit's rebinding changes nothing in it, as after a cold move; the source's per-disk I/O since its last sample (at most one period) is lost with its hypervisor. LM5 task 1 built (decision 20): the VM page's **Migrate…** (for `migrateVm`, on a running VM in a cluster) with the check's answer per node, the scheduler's choice by default and the downtime; the migration's phase, target and start on the page with **Cancel migration**, and a failed one's reason; a migrating VM is in progress, so the page keeps refreshing (`components/MigrateVm.tsx`). LM4 task 6 built (§4): the source's steps, each node's loop over its own migrating VMs (`controller/migration_source.rs`): it names each hyperstor disk's delegate; once the target is ready it binds `migration-send.sock`, relays it (§6) and calls `send-migration` (`ChClient::send_migration`, `timeout_s` 900, cancel on timeout); its hypervisor exiting is `sent` and `Switching`, a relay that ends with the guest still there is `Cancelling`; once the target has the guest it detaches its disks, removes its taps, releases its shim and writes `source_released`; on a cancel it asks Cloud Hypervisor to cancel the send (`ChClient::cancel_migration`), waits for the target's release (or a dead target), drops the delegates and writes `Failed`. Its VM controller leaves a VM whose migration copies or has sent alone. The leader fails a sent guest not received within 120 s. `POST /vms/{id}/migrate` without `check` starts a migration (`409 migrating` for a second one, `400` with the check's reasons), and `gxctl migrate <vm> [--node N] [--downtime-ms MS]` follows it to its end. LM0 built: `start` with a node (API, RPC, gxctl, the UI's **Place and start**, docs). LM1: the spike run (§0 #7–#10); Cloud Hypervisor pinned at v54.1 with `nested=on`. LM2 built: `glidex-kvm-cpuid.service` and `glidex-vm-shim --kvm-cpuid` (decision 11); `cpu` in node status (REST, RPC `NodeCpu`, `gxctl node <id>`, the host page's CPU and Kernel rows); `boot_cpuid` on VMs at each launch; the fit check (`node::cpu_fits`), which LM4 will call. LM4 task 1 built: `POST /vms/{id}/migrate {check: true}` (RPC `MigrateVm`, Cedar `migrateVm` in `node.drain` and `host-scoped`, `gxctl migrate --check`), with every check of §5 but the Cloud Hypervisor release; without `check` it answers `501`. Cloud Hypervisor v55.0 pinned (decision 12), and the fit check on v55's list. LM4 task 5 built (§4): the target's steps, each node's loop over the records naming it (`controller/migration_target.rs`): it waits for the source's delegates, attaches each disk standing by, plugs the taps, writes the seed and starts a shim in receive mode, then writes `Copying`; when the guest runs there it promotes the disks and writes `received` (also during a cancel, decision 14); a failed preparation or receive before the guest moved writes `Cancelling`; after a cancel or failure it stops the receiving shim, detaches the standby disks, removes the taps and its files, and writes `target_released`. LM4 task 4 built (§4): the record's fields, `migration` in the API (REST and RPC `Vm.migration`, `gxctl get`), the leader's start (`VmManager::start_migration`, with the target's placement reserved and counted by the scheduler; not yet served: `migrate` without `check` still answers `501`), its loop (commit, time limits, dead nodes), `migrate/cancel` (RPC `CancelMigration`, `gxctl migrate --cancel`), each node's writes checked by the leader (decision 13), OVN's two-chassis binding with `activation-strategy=rarp` (§8), the `409 migrating` (decision 16), the check's dedicated-CPU and NUMA reasons (decision 17), and S26 and netd keeping a migrating VM's disks and taps. LM4 task 3 built (§6): `status.migration`, the relay endpoint on the target and `VmManager::relay_migration` on the source, and agents receiving the VMs migrating to them. LM4 task 2 built: the shim's receive mode (`launch.json` `receive`; instance phase `receiving`; exit cause `migration_failed`, RPC `EXIT_CAUSE_MIGRATION_FAILED`), `ChClient::receive_migration`, `CloudHypervisorDriver::receive_args` and the VM's `migration.sock`. LM3 built (§7): the hyperstor driver's `delegate`, `attach_delegate`, `promote`, `release_delegate` and `detach_forced`; `held_volumes` for S26, which leaves a delegate alone; `live_migration` in a hyperstor datastore's node rows (REST, RPC `DatastoreNode.live_migration`), from `hello`, which the migration check wants on both ends. LM6 is in progress: M1–M7, M9 and M10 passed, M4 after hyperstor#438; M8 deferred (§14 Tests). Decision 23 built: on aarch64 `glidex-vm-shim --kvm-cpuid` writes `arm_el2` from `KVM_CHECK_EXTENSION` and no CPUID entries, and a launch there drops `nested=on` unless the file says `arm_el2: true`; such a node's VMs record no boot CPUID. |
| **Tests** | LM9's checks on two nested x86_64 nodes (O9; 2027-01-01, glidex from LM9 task 3, Pylon v0.0.13 with `--no-scx`, hyperstor v0.0.9): **M12 not passed**, M13 **pass**, M14 **pass**, M15 not run. M12: the first move of a running Pylon VM took 11 s; the guest kept its boot id, its two synced loops lost nothing and paused for 1.24 s at most, all pings were answered, the target's `pylond` registered it, the source held nothing, and it ran 8 minutes without a stall. After the move back its disk hung: about 100 requests in flight that the target's `hyperstor-vhost` never took, while the guest, its network and `pylond` went on; one write to the ring's kick eventfd resumed it. It hung again after the next move. It isn't Pylon's: a Cloud Hypervisor VM on the same nodes hung after its 4th move, and a kick didn't resume that one (hyperstor#826; hyperstor#739's fix is in v0.0.9). M13: a VM changed from 1–2 vCPUs at weight 100 to 2–2 at 300 registered on each target with the first and got the second about 3 s later. M14: with the target's `pylond` stopped mid-copy the migration ended `Failed` with Pylon's reason, the guest carried on at the source, registered again with its present policy, and the target kept no tap, disk or shim. LM9 task 3: `a_migrations_target_receives_the_guest_or_lets_go` also has a Pylon VM, whose target receives with a stand-in `pylon` and lets go on a cancel; `a_received_instance_has_no_cpu_policy_applied`; `nothing_receives_a_qemu_vm`. LM9 task 2: `releases_are_ordered_with_their_builds_before_them`, `a_pylon_vm_migrates_only_with_its_boot_recorded_and_parked_in_the_vmm`, `a_target_offers_what_the_pylon_vm_booted_with` (each rule, and the 250 ppm limit from both sides). LM9 task 1: `a_node_reports_what_a_pylon_vm_needs`, `the_boot_record_is_from_the_launched_command_line`, the boot file's round trip with and without `tsc_khz`; UI e2e (`host.spec.ts`): the host page's Pylon and TSC rate. LM8 task 2's unit tests: `a_vmm_that_skips_midr_compares_kinds_of_core`, `without_recorded_cores_a_skipping_vmm_doesnt_fit`, `kinds_of_core_from_sysfs` and the record's round trip in `glidex-hv-client`; `only_pylon_from_v0_0_13_skips_the_registers`; `the_installed_vmm_is_the_record_while_the_binary_matches`, `an_aarch64_vm_fits_by_kinds_of_core_where_the_vmm_skips_midr` and the API's `versions.vmm` and `cores` in the control plane; the installer's record on both architectures. LM8 task 4, M11 again on the two aarch64 hosts (2026-12-23, glidex v0.0.10-rc1 on both, Pylon v0.0.13's Cloud Hypervisor v56.0.0): **pass** with hyperstor `e55f2ea6`. Each node's `cpu.arm` was filled, with the same two kinds of core. A 2-vCPU, 2 GiB VM with its root on hyperstor and a NIC on an isolated project network wrote and synced a counter and pinged a peer VM, printing both to its serial console. `migrate --check` said the other node fits. It moved there, back and there again, each move ending `Migrated` in about 9 s with two passes. The counter went on without a reset (the same boot), 603 of 603 pings were answered, and the longest pause in the workload was 9.5 s, at a switch. After the last move the source had no unit, tap or attachment of the VM, and the target held the volume (`holder`). With one node's record edited by hand to offer less (`ID_AA64ISAR0_EL1`'s AES field 2 → 1), `migrate --check` and `migrate` refused that node with `ID_AA64ISAR0_EL1 bits 7:4: the VM has 2, the node offers 1`, and nothing moved. The first run that day, on hyperstor `58ad82d`, was **not passed**: every move ended `Migrated`, but after each move onto one of the hosts the guest's disk hung. Its network and interrupts kept working, and that host's `hyperstor-vhost` showed the volume promoted with nothing held; one write to the vhost's kick eventfd resumed the guest. The target's rings are set up during the memory copy, and requests queued just before the switch were never taken, as the guest's notification for them went to the source (hyperstor#738). hyperstor#739 kicks each ring at `promote`, which glidex sends only once the guest runs on the target. M11 on the two aarch64 hosts (2026-12-16, glidex `4f1a052` on both, hyperstor `58ad82d`, Cloud Hypervisor v55.0): **not passed, the move can't run there** (§0 #14, O8). Each node's `cpu.arm` was filled. A VM booted on one node with a NIC on an isolated cluster network and its disk on hyperstor ran a workload writing and syncing a counter and pinging a peer VM; `migrate --check` to the other node refused it, naming `MIDR_EL1: the VM has 0x410fd871, the node 0x410fd851 (another CPU part or revision)`, and `migrate` refused it before anything moved. The refusal is right: a scratch vCPU on each host refused the other's MIDR (`EINVAL`), so Cloud Hypervisor's restore would have failed after the copy. The reason named the node twice, fixed here. LM7 task 2: unit tests of the fit (the same CPU; a lower-safe field more and less; fixed bits; another MIDR; a missing register; EL2, PMU and SVE; KVM's PMUVer override; each field type, signed fields, partly writable fields; outright refusals), of `cpu_fits` on aarch64, and the cluster test's aarch64 reason; on the aarch64 host (an ignored test, `against_kvm::check_features_agrees_with_kvm`, 2026-12-15) the port against KVM itself: each writable field of each register one up and one down and a fixed bit flipped, 458 values written to a fresh vCPU, none the fit takes that KVM refuses, 157 the fit refuses that KVM takes and ignores (AArch32 registers, MPAM, NV). LM7 task 1: unit tests of register names and encodings, KVM's register ids and mask indexes, the SVE bitmap, the hex values, the boot file and the node's status and RPC message with `arm`; the capture on the aarch64 host (an ignored test, `arm_id::tests::this_hosts_kvm`, 2026-12-15): 60 registers with their writable masks, PMU and SVE (one 128-bit length), no EL2. Progress: unit tests of the events' passes (`glidex-hv-client` `events`: a send's start and each pass, a later send starting again, a read inside an event, other sources and bad ids), of the source's reading from where its send began (`pass_since`), of the 2 s throttle and the end's write (`ProgressWrites`), of the leader's checks (the source's progress forwards while copying, cancelling and with `sent`; refused going back, while preparing and after the guest moved; refused from the target in every case), of the command lines with the event monitor; the relay's cluster test counts what it carried. Decision 22: a unit test of what a node does with each kind of receiver, and the target's cluster test with a third VM whose record goes while the target receives: its shim stops and its launch file goes. Decision 21: unit tests of `hello`'s `standby_hold` (only a hello that lists it), the probe's row with it, and the target's refusal (both features, `live_migration` alone, neither, unreported, unreachable). On the hosts: **pass** (the test cluster, 2026-11-27, glidex `31a0ec4`, hyperstor `f1972f6` on every node, each `hello` listing `standby_hold`). `migrate --check` of a VM booted on node-b refused node-a and the Zen 4 host on CPUID only, and node-c fits: no target was refused for `standby_hold`. LM0's host check: **pass** (the test cluster, 2026-11-26, glidex `56743de`). A 2-vCPU, 2 GiB VM with a hyperstor root disk and a NIC on a cluster network, booted on node-a; 256 MiB of random data written to its disk and synced. Stopped, then `start --node node-b`: running there in 6.4 s, placed on node-b. After the move the file's SHA-256 was the same, and so were the MAC and the address; the guest had a new boot, as a cold move gives, and its kernel logged no error. node-b's `hyperstor-vhost` held the volume (role `holder`); node-a's had let go of it when the VM stopped, and node-a had no unit or tap of the VM left. LM2's host check (the same run, from the nodes' reports and `migrate --check`): node-a's CPUID doesn't fit node-b, as §0 #7 found: a VM booted on node-a is refused for node-b and node-c on leaf 0x7 EDX bit 26 (`0xac000000` against `0xa8000000`). **The reverse no longer holds on Cloud Hypervisor v55:** a VM booted on node-b is refused for node-a on leaf 0x8000_0008 EBX bit 19, which node-b's KVM (kernel 6.17) offers and node-a's (6.8) doesn't; v55 compares that register and v53, which the spike ran, didn't (§0 #11). So node-a and node-b don't fit each other either way now; a VM booted on node-b fits node-c. §0 #11's question, from the reports: node-a, node-b and node-c offer the same leaf 0x8000_0021; the cluster's Zen 4 host differs in its ECX (`0x6` against `0`), so a VM booted on node-a or node-b is refused there. LM6 M4 again, after hyperstor#438: **pass** (the test cluster, 2026-11-26, glidex `56743de`, hyperstor `c109e46` on both nodes, `--hold-standby` at its default 30 s). The same check as the failed run: a 4 GiB guest running `fio --verify=crc32c` (4 KiB random writes, `--direct=1`, iodepth 16, 12 × 1 GiB) on its hyperstor root disk through a move, once each way. node-c → node-b: `Migrated` in 19.8 s, 335 of 336 pings answered, the longest gap 0.21 s. node-b → node-c, the failed run's direction: `Migrated` in 18.2 s (about 1.4 GiB sent), 318 of 321 pings answered, the longest gap 0.42 s. Both times fio finished with no error (`err= 0`), a verify-only pass found none, the guest's kernel logged no I/O or ext4 error, and its boot was the same throughout. (An earlier try that day moved the guest node-b → node-c with fio not running, a slip in the script; it counts for nothing.) LM6 M1's host-level criteria and M6 (the test cluster, 2026-11-26, glidex `1c3eb30`; a 4 GiB guest, read as root on the hosts). **M1, on the hosts: pass.** An idle guest node-b → node-c and back (19.2 s each, `Migrated`); after each move the source had no `glidex-vm@` unit, no tap and no `hyperstor-vhost` attachment of the volume, the target held the volume (role `holder`, not `delegate`), and the port's `requested-chassis` named the target alone, with no `activation-strategy`. The guest's boot and a process started before the first move were the same after both. **M6, the target's control plane stopped mid-copy: pass.** The guest under `stress-ng --vm`, node-b → node-c; `systemctl kill` of the control plane on node-c 15 s into the copy (it stayed down: SIGTERM is a clean exit for `Restart=on-failure`). The record went `Cancelling` 7 s later and `Failed` 56 s after that (`MigrationFailed`), and the guest kept running on node-b: the same boot and process, the volume still held there, the port back on node-b alone. While node-c's control plane was down it kept what it had prepared: the receiving shim's unit, the tap and the volume's `delegate` attachment (`lost`). Within 15 s of its start again it held nothing of the VM: no unit, tap, attachment or file. The reason recorded is the relay's ("relaying the migration: peer closed connection without sending TLS close_notify"), not that the target's control plane stopped. LM6 M10, metering across the move: **pass** (the test cluster, 2026-11-26, glidex `1c3eb30`). A quiet 2-vCPU, 2 GiB guest (a fresh one; M1's was deleted), running from 00:27 UTC, moved node-b → node-c at 01:20 and back at 01:40, both ending `Migrated`. Its usage for 01:00–02:00: `cpu.alloc` 2.0006 vCPU-hours (7,202 vCPU-seconds), `mem.alloc` 2,048.8 MiB-hours and `vm.running` 3,601 s: the hour's parts from both nodes add up to the hour with no gap, and their overlap across two switches is about a second each, well within a sampling period. The receives show in `migration.cpu.used` (0.000864 core-hours, about 3 s) and `migration.vmio.*` (one read), apart from `cpu.used`. `gxctl compute`'s 5-minute series has every point from 00:25 to 01:55, node-c's 01:20–01:40 among them, with no gap or doubled value at either switch. LM6 M5, M7 and M9 (the test cluster, 2026-11-26, glidex `1c3eb30`; a 4 GiB guest under `stress-ng --vm`, its disk quiet). **M7, the refused direction: pass.** `migrate` to node-a and to the Zen 4 host was refused at once with the check's reasons (node-a also draining) and nothing moved. **M5, cancel: pass** for what the API and the hosts show without root. `migrate --cancel` 20 s into the copy: `Failed` with `MigrationCancelled`, the guest running on node-b throughout (the same boot, stress-ng still running, no kernel error); on node-c no `glidex-vm@` unit and no tap of the VM (its volume's attachment not checked: it needs root). The next migration of the same VM, quiet, ended `Migrated` in 38.4 s. **M9, a reboot during the copy: pass**, as the criterion reads, with a finding. `systemctl reboot` in the guest 10 s into the copy (node-c → node-b): the source's Cloud Hypervisor exited (`InstanceExited … crashed`), the migration failed, and the source started the VM again (a new instance, a fresh boot); it ended running on node-c with no tap or unit left on node-b. The guest's own reboot became a cold start, and the reason recorded is the target's ("sender likely failed"), as in M3. LM6 M3, memory under load (the test cluster, 2026-11-25, glidex `4c6bf2d`): **pass**, by the cancel. A 4 GiB, 2-vCPU guest running `stress-ng --vm 2 --vm-bytes 75%`, node-b → node-c: no convergence; Cloud Hypervisor's send gave up at `timeout_s` (900 s; `gxctl migrate` ended after 931 s) and the migration ended `Failed`. The guest kept running on node-b throughout: the same boot, stress-ng still running, no error in its kernel log, and 9,102 of 9,102 pings from another guest answered (the longest gap 0.11 s). node-b's link toward node-c sent about 105 GiB in that time, about 115 MiB/s: the relay keeps the 1 Gb/s line busy (§6 verify). The downtime Cloud Hypervisor reports and the bytes it sent aren't in the record (progress isn't filled, §4); these come from the host's interface counters, other traffic included. The failure's reason is the target's ("sender likely failed … failed to fill whole buffer"), not that the copy didn't converge. LM6 M4, disks under load: **fail** (the test cluster, 2026-11-25, glidex `1c3eb30`). The 4 GiB guest running `fio --verify=crc32c` (4 KiB random writes, `--direct=1`, iodepth 16) on its root disk, a hyperstor volume, node-b → node-c: the move itself ended `Migrated` in 20.2 s (about 1.6 GiB sent; 338 of 340 pings answered, the longest gap 0.31 s), but at the switch the guest's writes failed: `I/O error, dev vda … WRITE` in its kernel log, fio stopped with `Input/output error` on three writes, and ext4 logged "failed to convert unwritten extents … potential data loss" and buffer I/O errors, one on an inode not fio's. fio's own file then verified (`--verify_only`, no error). This is §7's open point: the guest resumes on the target before the target sees the receive end and promotes the disks, and hyperstor fails the requests that reach the standby volume meanwhile instead of holding them until the promotion. Cloud Hypervisor v55's receive resumes the guest on the source's `Complete` and has no option to stay paused, so glidex can only narrow that window, not close it. Until hyperstor holds them, a live migration of a VM writing to a hyperstor disk can damage its filesystem. The operator guide (clusters.md) says so as a known issue, and that a `gxctl connect` session ends at the switch (M4: the source's console closes; the guest's console log carries on). Earlier, before the fix below: both tries, after M3, failed while preparing with "the receiving shim didn't answer in time". M3's receiving shim was still running on node-c: after a failed receive its VMM exits and the shim waits to be released, and the target released only a shim still receiving, so the VM's unit stayed active and the next receive's start was a no-op. Fixed: the target releases a shim whose receive ended, and stops the VM's unit if it is still active, both on release and before it starts receiving (no test: the cluster tests use the detached runner, which has no unit). fio's write and verify (12 × 1 GiB, `--verify=crc32c`) and a verify-only pass, run on node-b meanwhile, passed. LM6 M2, a ping across the move: **pass** (the test cluster, 2026-11-25, glidex `4c6bf2d`, with both fixes below). Pass 1, `ping -i 0.1` from a guest on the same network through node-b → node-c and back (10.2 s and 11.2 s by `gxctl migrate`): 545 sent, 545 answered, the longest gap between replies 0.11 s. Pass 2, no traffic during node-b → node-c again and back (11.2 s and 9.1 s), both moves onto a node the VM had left: the first ping 3 s after each move was answered at once (4.4 ms and 3.7 ms), so the guest was reachable on its new node before anything was sent to it; whether it announced itself (§8) isn't told apart by this. Four `Migrated` events and one boot in the guest's console log. Earlier runs, which found the two fixes (2026-11-24, glidex `a2eebfa`): pass 1 **pass**: from a guest on the same network, `ping -i 0.1` through node-b → node-c and back: 535 sent, 534 answered, the longest gap between replies 0.21 s. Pass 2 (no traffic during the move, then the time to the first reply) **not run**: its first move, node-b → node-c again, failed in 3 s with "on the target: its shim is gone". node-c still had the receiving instance's files from the earlier move there, and took that dead instance for this migration's; the guest kept running on node-b and the record said why. Fixed: the target ignores a receiving instance older than the migration, and the source removes its instance's files when it releases (unit test of the age check). Run again with that fix (2026-11-25, glidex `9a69b42`): pass 1 again **pass** (533 sent, 532 answered, the longest gap 0.58 s); the third move, node-b → node-c again, now failed on the target's receive: Cloud Hypervisor binds `migration.sock` and never removes it, so the file left from the first receive there made the bind fail (`Address in use`; v55 reports it as "Failed to receive migratable component snapshot"). The guest kept running on node-b and answered pings at once. Fixed: the target removes a stale `migration.sock` before it starts receiving, once the guest is received, and when it releases, as the source already does with `migration-send.sock` (run again above: pass). LM6 M1, an idle guest (the test cluster, 2026-11-23, glidex `a2eebfa`, Cloud Hypervisor v55.0): **pass** for what the API shows. node-b → node-c and back (node-c is a host of another Zen 2 model, on kernel 7.0), each ending `Migrated`, in 9.2 s and 12.2 s by `gxctl migrate`; the record gone, the guest running on the target (idle CPU, its working set unchanged), no new boot in its console log. `migrate --check` refused node-a (kernel 6.8: leaf 0x8000_0008 EBX bit 19) and the cluster's Zen 4 host (leaf 0x8000_0021 ECX): both registers v55 newly compares (§0 #11). Receiving on node-b, Cloud Hypervisor logged `Detected faulty MSR` for 0x1db–0x1de (AMD's last-branch-record MSRs) and the guest carried on. LM5 task 2: unit tests of a migrated VM on each node (the source's runs ended when the guest left, its last CPU reading counted, no run started again; the target's receive in `migration.cpu.used` once and only the rest in `cpu.used`), of a counter from a known value, and of two nodes' 5-minute rows kept apart on the leader (a node's later row replacing its own, a row from before going). LM5 task 1: UI e2e `vm-migrate` (stand-ins for the cluster's nodes, the VM's running state and the migration calls): a refused node listed with its reason and not choosable, the chosen node and downtime sent, the phase and target shown, Cancel sent, a failed migration's reason; a VM with reasons of its own keeps Migrate off. Both passed on a dev host (2026-11-23); the harness then hung in its teardown and was stopped. LM4 task 6: a cluster test (a server, the source agent with a running guest under the real shim and a stand-in sending Cloud Hypervisor, and a target agent whose controllers don't run, played by the test): the guest's bytes reach the target's socket through the relay; the hypervisor's exit gives `sent`; the target's `received` gives the source's release and the commit, with `Migrated`; a cancel mid-copy reaches the stand-in, the guest keeps running on the source, and after the target's release the source fails the migration with the cancel's reason. Unit tests of the source's step, the client's send and cancel requests, and the leader's limit on a sent guest. `migrate` without `check` refused with the check's reasons (the cluster test of task 1). LM0: a cluster test (start on the other node; a node-local disk refused) and a security test (`placeVm` needed). LM1: on node-b with v54.1 (2026-11-19), the Cloud Hypervisor functional boot tests passed: firmware and cloud-init, catalog image with root growth, extracted kernel, guest kernel updates, NAT network, mixed hypervisors on one network, and a VM surviving a control-plane restart. LM4 task 5: a cluster test (a server, the target agent, and a source agent whose controllers don't run; a stand-in receiving Cloud Hypervisor run by the real shim): the target starts receiving and writes `Copying`; the guest arriving gives `received` with the shim's instance, the commit, and the target's controller keeping that instance; a cancel stops the receiving shim, removes its launch file and gives `target_released`. A unit test of the target's step for each phase and receiver. LM4 task 4: a cluster test (a server and an agent: the record in the API, `409 migrating` for stop, place and delete, the target's steps written through the leader and its others refused, the commit once the target has the guest and the source has let go, with the VM placed and pinned on the target and `Migrated`; a cancel to `Failed`, with `MigrationCancelled`, after which the VM stops); unit tests of the leader's steps (each time limit and dead node, the commit's two conditions, nothing after the guest moved), of what the source and the target may write, of a migrating port's two chassis and of `lsp-set-options` with `rarp`. LM2: unit tests of each comparison, of one-way compatibility with the spike's registers, of the bits Cloud Hypervisor sets itself not being compared (#585, with node-a's and node-b's leaf 0x1), of the file and of `cpu_fits`. `glidex-vm-shim --kvm-cpuid` run by hand on node-b: 59 entries, leaf 0x7 EDX `0xa8000000`, as the spike found. LM4 task 1: a cluster test (a stopped VM on a shared-directory disk: its reasons, each node's, one node by name, `501` without `check`, nothing moved) and a security test (a project owner is refused `migrate`, check or not). Cloud Hypervisor v55.0: on node-b (2026-11-22) the same functional boot tests as v54.1's passed (seven; `numa_placement_e2e` needs two GPUs and didn't run); unit tests of the four new registers' comparisons, with Cloud Hypervisor's own Zen 4 and Zen 5 values of leaf 0x8000_0021 EAX (Zen 4 fits Zen 5, not back), and of a VM recorded under the older list. LM4 task 3: a cluster test (a server and an agent: bytes relayed both ways between a stand-in sender and receiver, counted; refused when the VM isn't migrating or isn't copying; `503` when nothing receives) and unit tests of who may relay and of an agent receiving a VM migrating to it. LM4 task 2: the shim against a fake Cloud Hypervisor (`receiving`, then `running` when the receive succeeds; a refused receive stops the VMM with `migration_failed` and Cloud Hypervisor's error; a stop while receiving ends it at once); unit tests of the client's request, the launch file's `receive` and the receiving command line. LM3: unit tests against a fake `hyperstor-vhost` control socket (each call's request, the standby not a hold, the probe's `live_migration`) and of `hello`'s feature. On hosts (2026-12-01, build `6a2dd4f`, node-a → node-b; 34-operations.md §8 "OP2's host check"): migrations followed through their operations with the memory sent and the pass from a real Cloud Hypervisor v55 send, a repeated start, a refused stop, and cancels through the operation and the old route: all pass. Decision 23: unit tests of the `--cpus` argument by arch and file, of the file with and without `arm_el2`, and of an Arm host from `/proc/cpuinfo`. On an aarch64 host whose KVM has no EL2, the boot step wrote `arm_el2: false` (2026-12-12). |
| **Not yet** | LM9: M12 again once hyperstor#826 is fixed, then on two hosts (O9), and M15. The seed's park mode on a target (decision 34) has no test of its own. That a launch writes `boot_pylon` has no test of its own (no test starts a Pylon VM). LM8: a VM that booted before its node recorded its kinds of core needs a restart before it can move. LM6: a migration that doesn't converge, whose source exits (M3, M9) or whose target's control plane stops (M6) says a transport error, its own or the target's, rather than why; why Cloud Hypervisor exits on a guest reboot during a send (M9; its log needs root); a deleted VM's receiving shim left on a node stays an orphan (decision 22, D17); decision 22 on the hosts (not run yet); whether the guest announces itself after a move (§8 verify: M2 shows it reachable at once, not why); M8 (not run, deferred 2026-11-26: every node of the test cluster runs pylond without sched_ext, `--no-scx`, since `scx_pylon` crashed a host there, and it stays so until sched_ext is turned back on for its own sake). LM4: a migration's hyperstor and netd calls on either node aren't exercised by a test (the tests' VMs have no disks or NICs), and neither is a migration with both ends running at once (one test process can't hold both, task 6); both are LM6's host checks. `migrate` itself has no successful run in a test: its checks need hyperstor disks and a recorded CPUID. Progress: `dirty_rate` isn't filled (Cloud Hypervisor v55 doesn't report it); `iteration` is 0 for a guest whose Cloud Hypervisor was started before the event monitor (until its next start or migration); no migration in a test sends through a real Cloud Hypervisor, so the event names are checked against v55's source, not a run (OP2 task 4's host check). LM4 task 4: the scheduler's reservation and the S26 and netd changes have no test of their own yet. Cloud Hypervisor v55.0: `numa_placement_e2e` and the vhost-user, LVM and hyperstor functional tests (not run: they need GPUs, OVS-DPDK, a volume group or a hyperstor token), and the nested e2e (not run). LM1: the spike on v54.1, a guest that writes its memory, a tap NIC; `numa_placement_e2e` and the QEMU, vhost-user, LVM and hyperstor functional tests on v54.1 (not run: they need GPUs, OVS-DPDK, a volume group or a hyperstor token). The nested e2e on v54.1 (not run). LM2: the Cloud Hypervisor release in node status. LM4's check of the Cloud Hypervisor release; LM3: the handover against a real `hyperstor-vhost` (needs a hyperstor release with #399 and #400 on the test cluster; LM6). LM4 task 2 against a real Cloud Hypervisor (it needs a source, task 3's relay or a socket by hand); what a received VM's configuration carries from the source: its paths are the same on every node, and its CPU affinity is the source's, which decision 17 handles; its `core_scheduling` is the source's too, so a target whose `sched_ext` state differs may refuse the guest, which cancels the migration (verify in LM6). The relay's throughput against Cloud Hypervisor's direct TCP (§6, LM6). LM4 task 4, LM5, LM6. Decision 23 on an aarch64 host without EL2: **passed** (2026-12-14, build `55e67930`, the aarch64 host): `glidex-install` (`--no-qemu --no-ovn`) installed and started every service, `glidex-kvm-cpuid` recorded `arm_el2: false`, and an Ubuntu 24.04 arm64 catalog VM booted through `CLOUDHV_EFI.fd` and one through its extracted kernel, each with a NAT NIC that got its address and answered ping from the host (Cloud Hypervisor refuses `nested=on` there, so it was dropped). With EL2: not run yet (no such host). |
