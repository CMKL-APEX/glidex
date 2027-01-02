# Agent sandboxes: forking a running VM to try several paths

**Status: design; decisions settled by the owner on 2026-11-28 (SB1's
D14–D17 and D19–D24 too, D25 on 2026-12-15, SB2's D26–D31 on 2026-12-23; D18 follows from §0's
finding 9). SB1 is built and passed its host check, for Cloud Hypervisor VMs
(run 2) and Pylon VMs (run 3, K8; two parts not shown); §13.**
Tracked in #694. §3's decisions are settled; §12 keeps the
questions still open. SB0's measurements are in §0.1 (2026-11-28).
Items still marked **(verify)** are checked in the milestone that uses
them.

An AI agent working in a VM often reaches a point where it could go
several ways: try two fixes, run three experiments, compare two
installers. A **fork** lets it take the VM as it is now, memory and
disks, and continue in several copies at once, keeping the one that
worked. This spec describes forks in glidex: what a fork is, how it is
made on one host and across hosts, how the copies get identities of
their own, and how the control plane keeps up with agents that make and
drop sandboxes all the time.

Builds on:
- [32-live-migration.md](32-live-migration.md): the shim's receive
  mode, the relay between nodes, and the CPUID fit check (LM2);
- [24-storage.md](24-storage.md): the `hyperstor` driver, and linked
  disks as clones of an image's golden snapshot (S28, S33);
- [30-pylon.md](30-pylon.md): parking, scale-to-zero and the guest agent
  (P19);
- [29-workload-identity.md](29-workload-identity.md): tokens for a VM,
  served by `glidex-metad` (W6, W8);
- [13-metering.md](13-metering.md): the node-local ledger;
- [14-clustering.md](14-clustering.md) §4.1: the scale envelope.

Read those first. This document only describes what changes.

**Positioning.** Hosted sandbox services built on Firecracker already
fork in well under a second. Glidex doesn't try to beat them on latency.
What it can offer that they can't:
- sandboxes on the operator's own hosts, where the agent's code and data
  stay;
- cost per sandbox, attributed to the agent's identity, so it can be
  joined with what the agent spent on inference;
- each sandbox under a tenant, project and quota, with Cedar policy and
  audit like any other glidex resource.

## 0. Checked while writing

| # | Finding | Consequence |
|---|---|---|
| 1 | Cloud Hypervisor v55.0, glidex's pin and Pylon's base, restores a snapshot (`vm.restore`, `memory_restore_mode=`) in one of four ways: `copy` (the default: guest RAM filled from the snapshot before resuming), `ondemand` (pages faulted in through userfaultfd; upstream since v52), `ondemand_no_background_fetch_pages`, and `copyonwrite` (upstream since v54). `copyonwrite` maps the snapshot's memory file copy-on-write over guest RAM, so VMs restored from the same snapshot share its pages in the page cache. It falls back to `copy` when guest RAM isn't suitable, and the memory file must stay on disk for the VM's lifetime. | Forking memory on one host needs no VMM change: snapshot once, restore N times with `copyonwrite` (§5.2). Lazy restore on another host exists too (`ondemand`, §5.3). |
| 2 | Cloud Hypervisor has a VM Generation ID device (upstream since v54). A restore changes the ID and notifies the guest. | A Linux guest with the vmgenid driver reseeds its RNG when the ID changes; Ubuntu's kernels have it (D31). |
| 3 | hyperstor has snapshots of a volume, snapshot groups (every volume in a list at one point), copy-on-write clones from a snapshot's epoch, and a trash. glidex already makes every linked disk on a hyperstor datastore as a clone of its image's golden snapshot (24-storage.md S28). | Forking disks across hosts works today: a snapshot group at the pause, then one clone per volume per fork (§6). Snapshots and clones take tens of milliseconds (§0.1). |
| 4 | Live migration (32-live-migration.md, LM0–LM5) built a shim that receives a VM, a relay over the nodes' mTLS, and a one-way CPUID fit. On v55, the two test nodes fit neither way. | A fork restored on another node reuses the relay and the fit check (§5.3). On unlike hosts, a remote fork often won't fit: same-host forks come first. |
| 5 | The cluster's single write lane sustains about 150–300 writes a second; normal load is 5–20 a second at 2,000 VMs (14-clustering.md §4.1). A VM's create and start take several writes today (the create commit with its disks, then disk and VM phases and conditions); SB0 counted 21 for a whole lifecycle (§0.1). In the week of 2026-11-23, one disk retrying in a loop wrote about 25 entries a second, and it was noticed cluster-wide (#643). | Recording every fork in the cluster can't keep up with agents. Forks need a host-local lifecycle, with the cluster holding summaries (D5, §7). |
| 6 | `glidex-metad` tells VMs apart by their port, and serves tokens of 15 minutes (at most 1 h). Issued tokens live until they expire (29-workload-identity.md W8). | A fork has its parent's tokens in memory, valid until they expire. Its own requests get its own tokens, as a new VM id with its own port. The leftover window is the TTL (D4, §8). |
| 7 | A VM with VFIO devices can't be snapshotted or restored as a fork: its device state lives in the hardware (verify how Cloud Hypervisor refuses it). | Sandboxes are CPU-only. An agent that needs a GPU calls an inference service over the network (D10). |
| 8 | Pylon parks idle vCPUs and scales a VM down to zero; its guest agent is in every Pylon VM's seed (30-pylon.md P19). `scx_pylon` doesn't attach on kernels before 6.19 without the BPF LSM (pylon#133). | Parked forks cost little while an agent compares them. The post-fork hook runs in glidex's own agent, not Pylon's (D3, D26). Core management stays limited until hosts run 6.19 or later. |
| 9 | A Cloud Hypervisor snapshot is three files in one directory: `config.json` (the VM's devices), `state.json` (each device's state, found by its id) and the memory ranges. At restore, `vm.restore` lets a caller change only the serial and console outputs, memory zones, and tap NICs and VFIO devices through passed file descriptors (`external_fds`). A disk's path, a vhost-user socket (disk or NIC) and the seed's path exist only in `config.json`. A NIC's MAC is in `state.json` (the virtio-net config space), and the guest has cached it. Cloud Hypervisor doesn't check that every saved device id is in `config.json`: a device whose id is missing is created fresh rather than restored, without an error. glidex's live migration needs none of this, because its target uses the same VM id and so the same paths. | Each fork needs a directory of its own, with `config.json` rewritten to its devices and `state.json` to its MACs, and glidex must check the ids itself (D18). |
| 10 | glidex's VM units run with a private `/tmp` and `ProtectSystem=strict`: Cloud Hypervisor can write only `/var/lib/glidex-control-plane` and the VM's own run directory. A snapshot into `/tmp` fails ("Destination is not a directory"). Checked on a test node, 2026-11-28. | Checkpoints live under `/var/lib/glidex-control-plane/checkpoints/<id>`, and each fork's restore directory beside them on the same filesystem, so the memory file is linked, not copied (`/run` is another filesystem). |
| 11 | glidex VMs have `memory.shared: true` (seen in a real snapshot's `config.json`): vhost-user devices, hyperstor's disks among them, map guest memory from the backend's process. Cloud Hypervisor's `copyonwrite` restore takes only guest memory regions with no backing file (`is_restore_cow_compatible`), and falls back to `copy` otherwise. SB0's guests had no devices, so their memory was private. | Every VM D1 lets fork has shared memory, so **a warm fork as §5.2 describes it falls back to `copy`** (verify on a host before SB3). SB1 restores with `copy` anyway. How SB3 forks quickly with vhost-user devices is O9. |
| 12 | **A cold fork restored by hand works** (a test node, 2026-11-28). A glidex VM (2 vCPUs, 2 GiB, a hyperstor root disk, a NIC, a workload writing and reading 4 MiB with direct I/O every second) was checkpointed: the parent stalled 0.43 s (pause 23 ms, snapshot 0.35 s, hyperstor snapshot 26 ms, resume 23 ms); the 2 GiB memory file held only the ~590 MiB the guest had touched. A clone of its volume at that snapshot was attached to the node's hyperstor-vhost, and a directory rewritten as D18 says (the clone's socket, a copied seed, a new tap and MAC, the memory linked; no trace of the parent left) was restored by a bare `cloud-hypervisor` (`copy`) in 0.52 s. The fork went on from the checkpoint (same heartbeat counter and guest uptime, not rebooted), read the parent's files, and did direct I/O on its clone without an error, next to its still-running parent: hyperstor-vhost accepted the parent disk's saved `backend_state` on another volume. Cloud Hypervisor brought the fork's tap link up itself. | The cold fork's two unknowns (a restore from a rewritten directory, and a vhost-user disk's saved state on a clone) hold. A fork's network is held down by not wiring its port (no OVS port, or an OVN port down), not by the tap's link state (D14). |

### 0.1 SB0: measurements (2026-11-28)

On a test node (256 CPUs, 1 TiB of memory, kernel 6.17, Cloud
Hypervisor v55.0, the snapshot on a local disk), with the cluster
otherwise quiet. The guests were direct-boot kernels with 2 vCPUs, no
disk and no NIC, whose init filled about 78% of guest memory with
non-zero data and then printed a heartbeat every 200 ms. A fork is
**ready** when its first heartbeat after the restore appears. The
scripts are kept with the issue (#694).

**The parent's pause for a checkpoint** (`vm.pause`, `vm.snapshot` to a
local directory, `vm.resume`):

| Guest | Pause | Snapshot | Resume | Parent stalled | Memory file |
|---|---|---|---|---|---|
| 2 GiB | 12 ms | 1.61 s | 9 ms | 1.63 s | 2.1 GiB |
| 4 GiB | 11 ms | 2.11 s | 11 ms | 2.13 s | 4.1 GiB |
| 8 GiB | 11 ms | 4.36 s | 11 ms | 4.38 s | 8.1 GiB |

**One fork, by restore mode** (the memory file in the page cache, as it
is right after the checkpoint on the same node):

| Guest | `copy` | `copyonwrite` | `ondemand` | `ondemand_no_background_fetch_pages` |
|---|---|---|---|---|
| 2 GiB | 0.60 s, 2,054 MiB | **0.062 s, 25 MiB** | — | — |
| 4 GiB | 1.03 s, 4,102 MiB | **0.062 s, 25 MiB** | 0.38 s; 3,237 MiB at 3 s, 4,102 at 10 s | 0.12 s, 11 MiB |
| 8 GiB | 2.10 s, 8,198 MiB | **0.062 s, 47 MiB** | 0.37 s; 3,185 MiB at 3 s, 8,199 at 10 s | 0.12 s, 11 MiB |

(Time to ready, then the fork's resident memory 3 s later. The `ondemand`
modes were run as root: see finding 3 below.)

**Ten forks at once** of the 4 GiB guest:

| Mode | All ready | Resident memory, all ten | Host memory used |
|---|---|---|---|
| `copyonwrite` | **0.077 s** | 270 MiB | +2 MiB |
| `copy` | 9.7 s | 41,020 MiB | +40,511 MiB |

**hyperstor** (empty 20 GiB test volumes in an NVMe pool, through the
node's `hyperstorctl`):

| Operation | Time |
|---|---|
| Snapshot of one volume | 23 ms |
| Snapshot group of two volumes | 21–23 ms (three runs) |
| One clone | 35 ms |
| Ten clones, one after another | 0.20 s |
| Fifty clones at once | 0.27 s |
| Deleting 61 clones, one after another | 0.92 s |

**Cluster writes for a VM's lifecycle** (a 1-vCPU VM with a hyperstor
root disk; the revision counted after each step, once it stayed still for
10 s): create, until its disk was ready, **6**; start **6**; stop **5**;
delete **4**. 21 in all.

What follows:

1. **Warm forks are cheap and fast.** With `copyonwrite`, a fork is ready
   in about 60 ms whatever the guest's size, and ten take under 0.1 s and
   almost no memory until they write. That is SB3's design, measured, but on guests with private memory: glidex VMs share theirs with vhost-user backends, where `copyonwrite` falls back to `copy` (§0, finding 11; O9). The
   guest here writes almost nothing after the restore; a real workload
   copies the pages it changes.
2. **The checkpoint is the slow part.** The parent stalls while its whole
   memory is written, about 0.5 s per GiB on this disk. Writing the
   memory file in the background after the pause (dirty-page tracking,
   as migration does) would cut the stall; until then a checkpoint of a
   big VM pauses it for seconds.
3. **`ondemand` needs userfaultfd.** Run as an ordinary user it fails
   ("Failed to create userfaultfd: Operation not permitted"): the node
   has `vm.unprivileged_userfaultfd = 0`, as Ubuntu does by default, and
   glidex runs Cloud Hypervisor as the `glidex` user. As root, a remote
   fork is ready in 0.12–0.38 s and pages in the rest (O8).
4. **hyperstor isn't the bottleneck.** Fifty clones take a quarter of a
   second, and a snapshot group about 20 ms inside the parent's pause.
   These were empty volumes; clones share their origin's data, so a full
   one should be no slower (verify in SB1).
5. **D5 holds.** A fork made as an ordinary VM costs about 16 writes
   (create, start, delete). At 150–300 writes a second, that is 10–20
   forks a second for the whole cluster, before any other work.

## 1. Goals and non-goals

Goals:
- An agent, or a person, makes N forks of a running VM. Each continues
  from the same memory and disk state, independently.
- A fork can be kept (it becomes an ordinary VM) or dropped (everything
  it made goes).
- Each fork has its own identity: network, hostname, RNG, keys and
  tokens.
- Each fork is metered and audited, counted against its project's
  quota, and attributed to the identity that made it.
- Agents can make and drop forks often without loading the cluster's
  write lane.

Non-goals (for now):
- latency on par with hosted Firecracker services;
- forks of VMs with VFIO devices (GPUs, VFs);
- QEMU VMs (Cloud Hypervisor and Pylon only);
- forks into another cluster;
- application-consistent checkpoints of every workload (the guest agent
  may quiesce what it knows, D2).

## 2. Words

- **Checkpoint:** a frozen point of a running VM. It holds the VM's
  memory file and device state (a Cloud Hypervisor snapshot), and a
  hyperstor snapshot group of its volumes, both taken during one pause.
  The VM resumes after it.
- **Fork:** a VM restored from a checkpoint, with a new identity. The
  VM the checkpoint was taken from (the **parent**) keeps running.
- **Family:** the forks of one checkpoint. Quota, metering and lifetime
  are reserved and reported for the family as a whole.
- **Cold fork:** restored with `memory_restore_mode=copy`, on any node
  that fits.
- **Warm fork:** restored on the checkpoint's node with `copyonwrite`,
  sharing memory pages with its siblings.
- **Remote fork:** restored on another node with `ondemand`, its memory
  pulled through the relay as it faults.

## 3. Decisions (settled by the owner on 2026-11-28)

| # | Decision | Why |
|---|---|---|
| D1 | **Forks are Cloud Hypervisor (and Pylon) VMs whose disks are all on hyperstor.** A VM with a disk elsewhere can't be checkpointed. There is no single-node option on `lvm` thin snapshots (was O2). | hyperstor gives copy-on-write clones that every node sees (§0.3), so a fork may run on any node that fits. |
| D2 | **A checkpoint is taken during one pause:** pause the VM, take the Cloud Hypervisor snapshot and the hyperstor snapshot group, resume. It is crash-consistent. If the guest agent is present, it is asked first to flush and freeze filesystems (`fsfreeze`) and thaws them after the resume, which makes the checkpoint consistent for the filesystems (how: D29). | Memory and disks must describe the same instant, or the fork's page cache disagrees with its disks. One pause keeps the parent's interruption to the time of the two snapshots (verify). |
| D3 | **A fork starts with its network down, and comes up as itself.** It gets a new VM id, so new MACs (glidex derives them from the VM id), new OVN ports and addresses, and a new hostname and cloud-init instance id. The VM Generation ID changes at restore (§0.2). The guest agent runs a **post-fork hook**: reseed the RNG if the kernel didn't, new SSH host keys and `machine-id`, drop cached tokens, step the clock, then bring the network up. Until the hook reports done, the fork's NICs stay down. | Two VMs with the same RNG state, keys or addresses are a security bug, not a cosmetic one. Keeping the network down until the hook finishes means the fork never talks as its parent. |
| D4 | **Tokens:** the fork gets its own tokens from `glidex-metad`, as any VM does. The tokens copied from the parent's memory stay valid until they expire. The post-fork hook drops them, and a family may ask for a shorter TTL (5 min) for its VMs' tokens. Tokens are not bound to the VM's generation (was O5): relying parties outside glidex wouldn't check it, and the TTL already bounds the window. | Short lifetimes are glidex's revocation (29-workload-identity.md W8). The window is bounded, and named here rather than hidden. |
| D5 | **The cluster records the family, not each fork.** Making a family is one write: the checkpoint's record, the family with its count, quota reservation, owner and lifetime. Each fork is a **node-local record** on the node that runs it, with its events and audit, reported to the cluster in batches like the metering ledger. Keeping a fork turns it into an ordinary VM, with one write. | A fork costs several writes as a full VM (§0.5); agents may make tens of forks a second. One write per family, plus one per kept fork, keeps sandboxes inside the write budget. |
| D6 | **A fork runs where its checkpoint is unless asked otherwise.** A remote fork may go only to a node that passes the CPUID fit for the parent's boot CPUID (32-live-migration.md LM2). | A warm fork is the fastest and cheapest (§5.2). The fit check is what keeps a restored guest from losing CPU features. |
| D7 | **Forks are metered like VMs**, into the node-local ledger, and attributed to the family's owner: a person or a service account. Usage is reported per family, with each fork's share. | The owner's identity is what joins a sandbox's cost to its inference spend (§9). |
| D8 | **Quotas:** a family reserves its forks' vCPUs, memory and disk from the project's quota when it is made. A project also has a limit on forks per family and per node. | A family must not be able to fill a node or a project before anyone sees it. |
| D9 | **Lifetimes:** a family has a lifetime (default 1 h). When it ends, or a fork is dropped, the fork's clone volumes and node-local record are deleted. A checkpoint's memory file stays while any fork restored from it with `copyonwrite` runs (§0.1); then it goes. | Agents forget to clean up. Dropping must be cheap and certain. |
| D10 | **CPU-only.** A VM with VFIO devices can't be checkpointed. An agent that needs a GPU calls an inference service. | VFIO device state can't be copied (§0.7). It is also the better design: the GPU serves many sandboxes rather than one. |
| D11 | **Who forks (was O1):** both the VM's own service account (an agent forking its own sandbox) and anyone holding `forkCheckpoint` on the VM's project. | Agents need to fork themselves without a person; people and orchestrators need to fork VMs they manage. Cedar decides both from the same action. |
| D12 | **Keeping a warm fork (was O4) is instant:** the kept VM goes on mapping its checkpoint's memory file, which stays until the kept VM's next restart (or migration), then goes. | Keeping is the moment an agent has found its answer; it shouldn't wait for a memory copy. The cost is the file's space for a while. |
| D13 | **Default limits (was O7):** 16 forks per family and 64 forks per node, which an operator may change per project. Within them, the project's vCPU, memory and disk quotas apply (D8). | Enough for an agent comparing a handful of paths; low enough that a runaway agent can't fill a node. |
| D14 | **SB1's NICs (settled 2026-11-28):** a fork's NIC gets the fork's own derived MAC, written into its saved NIC state, and its own OVN port, **held down** until someone brings it up. Until SB2's hook reprograms the guest, the guest still sends with its parent's MAC; the held-down port carries nothing either way. Cloud Hypervisor sets the tap's link up when it opens it, so "down" means the port isn't wired into OVS (or its OVN logical port is down), not the link (§0, finding 12). **How (settled 2026-11-28, amended the same day):** a NIC flag `down`. Its port is plugged in as any NIC's, then its OpenFlow port set administratively down and to receive and forward nothing (`ovs-ofctl mod-port … down`, `no-receive`, `no-forward`), so nothing flows either way, on node bridges and `br-int` alike. The admin state alone doesn't hold a tap, whose link Cloud Hypervisor sets up when it opens it (host check run 1, #839); the two bits are OVS's own. They live in ovs-vswitchd, not its database, so the controller asks netd to hold the port again on each pass while the NIC is held; a vhost-user NIC, whose Cloud Hypervisor waits for OVS to connect before the device is up, still connects. (Leaving the port unplugged, as first settled, would leave a vhost-user NIC's fork never starting.) `POST /vms/{id}/nics/{index}/up` (Cedar `updateVm`) brings it up; SB2's hook will call the same. | The fork never talks as its parent, and each fork's port is its own from the start, so SB2 only has to bring it up. |
| D15 | **SB1's forks run on the checkpoint's node (settled 2026-11-28).** | The memory file is there; moving it is SB4's (with O3 and the CPUID fit). Checkpoints and forks' directories live under `/var/lib/glidex-control-plane` (§0, finding 10). |
| D16 | **SB1 covers Cloud Hypervisor and Pylon VMs (settled 2026-11-28).** A Pylon fork's `vm_id` in its saved config is rewritten to the fork's id, and it registers with `pylond` under that id (verify in SB1; the parking part of O6 stays open). Pylon saves `--pylon` in the snapshot's config, and pauses and snapshots a Pylon VM, from pylon spec 12 (pylon main after v0.0.11). | Pylon VMs are where agent sandboxes are meant to run; leaving them out would make SB1 a demo of the wrong thing. |
| D17 | **SB1's API is §4's without families (settled 2026-11-28):** `POST /vms/{id}/checkpoints`, then `POST /checkpoints/{id}/forks {count}`, which makes N ordinary VMs in the parent's project. SB3 adds families, quotas and lifetimes behind the same calls. | The calls agents use don't change between milestones. |
| D18 | **Each fork restores from a directory of its own.** glidex copies the checkpoint's `config.json` and `state.json` into it, links the memory files (same filesystem), and rewrites: every disk's vhost-user socket to the fork's clone (matched by the parent's volume id in the path, not by position), the seed disk's path to the fork's seed, each NIC's tap name or vhost-user socket to the fork's, each NIC's MAC in `state.json` to the fork's, and Pylon's `vm_id`; and in `state.json`, the seed's saved `disk_path`, which Cloud Hypervisor ignores at restore but which names the parent. Then it checks that every disk and NIC in `config.json` has a saved state, and that neither file still names the parent (its id, its taps, its volumes), and refuses the fork otherwise. | Cloud Hypervisor has no other way to point a restore at other devices, and wouldn't notice a device left behind (§0, finding 9). Matching paths by the parent's ids, not by order, keeps a renumbered device from being restored onto the wrong disk. |
| D19 | **`checkpointVm` and `forkCheckpoint` are VM operators' (settled 2026-11-28):** both in the tenant-scoped `vm.operate` group, with starting, stopping and pausing. | Taking a checkpoint pauses a VM briefly, and a fork is a new VM from it: running VMs, which is what an operator does. A VM's service account forks itself wherever its role grants `vm.operate` (D11). |
| D20 | **A checkpoint is authorized on its VM (settled 2026-11-28):** no Cedar entity of its own; reading one needs `readVm` on its VM, deleting it `checkpointVm` on its VM. One whose VM the caller can't see answers `404`. | As live migration: a checkpoint is a state of its VM, and can't outlive it (D21). |
| D21 | **Deleting is refused while something depends on it (settled 2026-11-28):** a VM with checkpoints can't be deleted, nor a checkpoint while forks made from it exist (`409`, naming them), nor can a node holding checkpoints leave the cluster. | A fork's disks are clones of the checkpoint's snapshots, which are of the VM's volumes, and the memory file is on the node: hyperstor refuses to delete a snapshot its clones use, and the files would be lost with the node. Explicit, and safe. |
| D22 | **SB1's task 5 is four PRs (settled 2026-11-28):** 5a, a disk made as a clone of a checkpoint's snapshot; 5b, a VM whose first launch restores from its fork directory; 5c, NICs held down and brought up (D14); 5d, the forks API and D21's refusal for checkpoints with forks. | Each changes a different layer (storage, launch, networking, API) and is reviewed and checked on its own. |
| D23 | **Forks are named flat under the root VM, and may be forked again (settled 2026-11-28):** every descendant of `sandbox`, at any depth, is `sandbox-fork-<n>` with the next free number. Each fork records its lineage (the checkpoint, its VM, and the root VM), which the API and `gxctl` show. A fork is an ordinary VM, so it may be checkpointed and forked in turn: its forks' disks are clones of clones (verify how deep hyperstor allows), and D21 cascades. | Names stay short at any depth; the lineage is data, not a name to parse. |
| D24 | **A deleted fork's clones are purged when its checkpoint goes (settled 2026-12-13).** A fork's clones go to hyperstor's trash with the fork, where they can be restored, and hold the checkpoint's snapshots. The checkpoint records them (`fork_disks`, written with the forks), and deleting it purges those whose disks are gone, then its snapshot group. | Host check run 1 (#841): otherwise the checkpoint waits for the trash's grace period (7 days on the test pool), and its VM with it (D21). Purging at the checkpoint's delete keeps a deleted fork restorable until then. |
| D25 | **A Pylon VM is checkpointed only when its own VMM can be paused safely (settled 2026-12-15).** Before pausing, the checkpoint asks the VM's running VMM for its configuration (`vm.info`); it goes on only when the configuration has a `pylon` object, which Pylon keeps from pylon spec 12 on. Otherwise the checkpoint fails, saying to restart the VM on a newer Pylon. | Before pylon spec 12, pausing a Pylon VM with vCPUs parked in the VMM (`park=vmm`, every glidex host without `scx_pylon`) stops it. A VM keeps the VMM it started with after Pylon is upgraded, so the installed version doesn't tell; and the VMM's version strings are Cloud Hypervisor's and `git describe`'s, not Pylon's. |
| D26 | **SB2's guest agent is `glidex-agent`, separate from `glidex-meta` and started only by the guest (settled 2026-12-23).** A small static binary (x86_64 and aarch64, musl) run as root by `glidex-agent.service`, put in the seed by glidex as `glidex-meta` is (29-workload-identity.md W16), in every VM with a vsock device unless the VM asks for none (`guest_agent: false`). It connects to the host (CID 2) on `glidex-metad`'s vsock port 8775 and asks; it never listens, and the host never connects to it. It does what the host's answers say it may: the post-fork hook (D3, D27), the freeze around a checkpoint (D2, D29), and later growing a partition (10-images.md). | `glidex-meta` stays the byte-for-byte relay W15 describes. The host gets no command channel into guests, so 29-workload-identity.md's *Out* (a guest agent the host drives) still holds: the guest acts on its own requests' answers. The agent is a seed file, like `glidex-meta`, since glidex's images are upstream cloud images: a VM booted before SB2 has none (D28). |
| D27 | **The post-fork hook (settled 2026-12-23).** The agent keeps one long request open (`GET /v1/agent/wait`), answered by `glidex-metad` when there is something for this VM. A restore breaks that connection (the host's end was the parent's); the agent's next request comes from the fork's vsock device, and the answer names another VM id than the one the agent last saw. The answer says `fork` (amended 2026-12-31, task 3: the control plane says so from the VM's record, a fork whose hook is still to run, so an agent restarted in the fork runs it too, and the changed id is only logged) with what the hook needs: the fork's hostname, each NIC's MAC in the parent and its own, 64 random bytes and the host's time. It then, in order: thaws the filesystems if it froze them (D29); reseeds the RNG with the 64 bytes, on top of the kernel's own reseed on the VM Generation ID change; sets each NIC's MAC to the fork's (the guest cached its parent's, §0 finding 9), drops the parent's addresses from it, and changes netplan's MAC matches to follow (the seed matches NICs by MAC); writes a new `machine-id` and SSH host keys; sets the hostname (not cloud-init's instance id, amended 2026-12-31: the fork's seed has its own, so cloud-init runs its per-instance steps at the fork's next boot as for any new instance); steps the clock to the host's; drops the guest's leases and neighbour entries; writes the new generation (the fork's VM id) to `/run/glidex/generation` for programs that rotate their own secrets (§8); and reports done (`POST /v1/agent/forked`). If a NIC can't be given its MAC, it doesn't report, and the fork's NICs stay held. `glidex-metad` then brings the fork's NICs up through the same path as `nic-up`, in one write recorded as the VM's own (`vm:<id>`; through the leader in a cluster). The fork's `post_fork` status is `none` (D28), `pending`, `done`, or `timed_out` after 60 s with its NICs still held; a report after that is refused, and its owner uses `nic-up`. Which forks wait: those whose checkpoint's VM had its agent asking within the last 60 s as it was taken (the checkpoint's `guest_agent`). | The fork itself says when it has become itself, and only it can (`glidex-metad` knows the VM by its vsock device, and a fork's network is down). Noticing the fork by the broken connection and the changed id needs nothing from the guest kernel; the VM Generation ID is a second signal for the RNG, not the one the hook waits for. |
| D28 | **A fork of a VM without the agent keeps its NICs held (settled 2026-12-23).** It runs as in SB1; its `post_fork` is `none`, the API and `gxctl get` say it has no post-fork hook, and its NICs come up with `nic-up` once its owner has made it its own (the user guide's steps). | Forking VMs booted before SB2 keeps working; nothing comes up on the network as its parent unless someone asks. |
| D29 | **Checkpoints freeze the guest's filesystems when it has the agent (settled 2026-12-23; amends D2's "asked first").** Taking a checkpoint answers the VM's agent's open `wait` with a freeze request. The agent flushes and freezes each mounted, writable local filesystem (`FIFREEZE`, the root last), holding nothing open on them, and reports frozen (`POST /v1/agent/frozen`); the checkpoint pauses, snapshots and resumes, then answers a thaw; the agent thaws and reports. Without an answer within 5 s, the checkpoint goes on crash-consistent; the agent thaws by itself 30 s after freezing whatever happens. The checkpoint records `consistency: filesystem` or `crash`. A fork resumes frozen, and its hook thaws first (D27). Amended 2027-01-01 (task 4): the control plane holds the agent's `wait` (metad passes on `since` and how long to hold), so an order reaches the agent at once; the order names its checkpoint (`action: freeze` or `thaw`, `checkpoint`), and so does the report (`POST /v1/agent/frozen?checkpoint=<id>`); the freeze is asked for only when the VM's agent asked within the last 60 s (as for `guest_agent`); an order the agent hasn't taken within the 5 s is withdrawn, and one it took is followed by a thaw even without its report; the thaw isn't reported, only logged in the guest, as nothing waits for it; the filesystems frozen are the mounted, writable ext2/3/4, XFS, Btrfs and F2FS ones, one path per device, and if one of them won't freeze the agent thaws the rest and doesn't report, so the checkpoint is `crash`. | The guest's page cache and its disks then describe the same instant, which crash consistency only approximates. Every step is the guest asking, as D26 requires; the timeouts keep a stuck or absent agent from holding a checkpoint or a guest's disks. |
| D30 | **Forks may have 5-minute tokens (settled 2026-12-23; D4's TTL).** A checkpoint may set `token_ttl` (300–3600 s); its forks, and their forks, get identity and glidex tokens of at most that life from `glidex-metad`. Other VMs keep the 600 s floor (29-workload-identity.md W8). | Tokens copied into a fork's memory are the parent's, bounded by the parent's TTL, and the hook's notice is how programs drop them; a short TTL bounds the tokens forks get afterwards, which an agent's many short-lived forks want. Keeping the floor elsewhere keeps metad's token traffic as it is. |
| D31 | **SB2's VMs get Cloud Hypervisor's VM Generation ID device (settled 2026-12-23; checked 2026-12-31).** Cloud Hypervisor v55 adds it to every VM, with nothing to configure (ACPI `VMGENCTR`, device `__vmgenid`), and changes the ID on every restore before the guest's vCPUs run (`vm.rs`, "any restore may be a fork"); a fork's restore directory keeps its saved state, as any device's. Pylon's VMM is v55's. A Linux guest built with `CONFIG_VMGENID` then reseeds its RNG (`add_vmfork_randomness`): Ubuntu builds it as a module in `linux-modules`, which its cloud images have, loaded by the ACPI id. glidex launches nothing for it. | The RNG is reseeded at the instant of the restore, not only when the hook runs (D27). That the bytes differ is R3's to show on a host. |

## 4. API, clients and permissions (sketch)

- `POST /vms/{id}/checkpoints {quiesce?}` → a checkpoint (Cedar
  `checkpointVm`). `GET /vms/{id}/checkpoints`; `GET`, `DELETE
  /checkpoints/{id}` (D20). SB1 has no `quiesce` yet (SB2).
- `POST /checkpoints/{id}/forks {count, kind: warm|remote|cold, node?, ttl?, token_ttl?}`
  → a family with its forks (Cedar `forkCheckpoint`, on the parent's
  project). `GET /families/{id}` lists the forks, read from the nodes
  that run them.
- `POST /forks/{id}/keep` → the fork becomes a VM in the project (Cedar
  `keepFork`). `DELETE /forks/{id}`, `DELETE /families/{id}`.
- RPC twins and `gxctl checkpoint|fork|family`, as for every other
  resource (18-grpc.md).

An agent inside a VM calls these with its service account's glidex token
(29-workload-identity.md W6). That is how an agent forks its own
sandbox.

## 5. How a fork runs

### 5.1 The checkpoint

1. If the VM has the agent, the parent's node answers its open request
   with a freeze and waits up to 5 s for it (D2, D29).
2. It pauses the VM, takes the Cloud Hypervisor snapshot to a node-local
   directory (memory file and device state), and takes the hyperstor
   snapshot group of the VM's volumes.
3. It resumes the VM and thaws the filesystems.
4. It writes the checkpoint's record (one write; with D5 this is the same
   write as the family's when a fork request names a running VM).

### 5.2 Warm forks (same node)

For each fork: clone each volume from the snapshot group (hyperstor), make
the fork's node-local record, and start a shim that restores the
checkpoint with `memory_restore_mode=copyonwrite`, the fork's new NICs
attached but down. On resume the guest sees a new VM Generation ID. The
guest agent runs the post-fork hook (D3) and reports done. The node then
brings the NICs up and the fork is `running`.

The forks share the checkpoint's memory pages until they write to them.
Memory used is the pages each fork has changed, plus the shared file in
the page cache.

### 5.3 Remote forks (another node)

The target node must pass the CPUID fit (D6). It starts a shim restoring
with `memory_restore_mode=ondemand`, with the checkpoint's memory served
from the checkpoint's node through the relay (32-live-migration.md §6),
page by page as the fork faults. How the relay serves a memory file to
userfaultfd is to be designed in SB4 (O3). Disks are clones as in §5.2;
hyperstor serves them on any node.

### 5.4 Cold forks

As a remote fork, with `memory_restore_mode=copy`: the whole memory file
is copied to the target before the fork resumes. Slower, but it needs
nothing beyond what exists, which is why SB1 builds it first.

### 5.5 Keep and drop

Keeping a fork writes it to the cluster as an ordinary VM (one write) and
takes it out of its family's lifetime. Its memory still maps the
checkpoint's file if it was a warm fork. It stays so until its next
restart, which boots it from its disks (D12).

Dropping a fork stops its shim, deletes its clone volumes (they go to
hyperstor's trash, purged when their checkpoint goes, D24) and its
node-local record, and returns its share of the family's reservation.

## 6. Storage

- Volumes: a hyperstor snapshot group at the checkpoint, then one clone
  per volume per fork, in the parent's project (24-storage.md S33). A
  dropped fork's clones go to the trash; the snapshot group goes when its
  family does and no kept fork's clone still depends on it.
- Memory files: on the checkpoint's node, in a directory beside the
  VMs' runtime state. They are as large as the VM's memory, so a node
  limits the space for them, and a checkpoint is refused when it would
  go over. Where memory files live for remote forks, on the node or as
  hyperstor volumes, is open (O3).

## 7. The control plane

- The cluster holds checkpoints, families and kept forks (D5). A family's
  record says its count, owner, reservation, lifetime and the nodes its
  forks run on.
- Each node holds its forks' records, events and audit lines in its own
  store, beside its metering ledger. It reports them in batches: counts
  and states on each heartbeat; audit and metering with the ledger's
  shipping.
- Reading a family's forks asks each of its nodes (as host-local reads
  do today). A node that is gone takes its forks with it: the family
  shows them lost, and their reservation is returned when the node is
  forgotten.
- The scheduler counts a node's forks against its capacity from the
  heartbeat counts, not from per-fork records.

## 8. Identity and security

- New VM id, MACs, OVN ports, addresses, hostname and instance id for
  each fork (D3).
- RNG: the VM Generation ID change, then the post-fork hook as a second
  step if the guest's kernel didn't reseed.
- SSH host keys and `machine-id`: regenerated by the hook.
- Tokens: new ones from `glidex-metad`; the parent's copies dropped by
  the hook and bounded by their TTL (D4).
- Other secrets in memory (keys the guest's programs hold) are the
  workload's to handle: the guest agent passes the generation change on
  to programs that listen for it (a socket or a file under `/run`), so an
  agent framework can rotate its own keys.
- Audit: making a checkpoint, a family, keeping and dropping forks, each
  with the identity that asked.

## 9. Metering and chargeback

Each fork's CPU, memory and disk go to the node-local ledger, under its
family. Usage is reported per family and per fork, attributed to the
family's owner (D7). When the owner is an agent's service account, the
same identity appears in the inference service's token billing, so the
two can be joined into the cost of one agent's run. Warm forks' shared
memory is counted once, to the family, not to each fork (verify how
the meters see shared pages).

## 10. Forking the model's context too (speculative)

If an agent's inference runs with a prefix (KV) cache that can be
pinned and shared, a family could carry the parent's cache handle with
it. Each fork would continue its conversation with the model from the
same cached prefix, not re-sending it. This needs the inference
service to expose cache handles bound to an identity; it is listed here
so the API leaves room for it (a family may carry opaque handles), not
as something to build now.

## 11. Milestones

| Milestone | What | Acceptance |
|---|---|---|
| **SB0: measurements** (done 2026-11-28, §0.1) | On a test node: Cloud Hypervisor snapshot and restore of a 2, 4 and 8 GiB guest in each restore mode; a hyperstor snapshot group and N clones (N = 1, 10, 50); the parent's pause for a checkpoint; the cluster writes a VM's create, start and delete cost today. | Numbers recorded here (§0), with the build and date. They decide whether D5 is needed before SB3 or only after. |
| **SB1: cold fork** | Checkpoint a running VM (D2) and restore it as N ordinary VMs (`copy`), each recorded in the cluster as a VM. Identity as far as glidex controls it (new VM id, MACs, ports, hostname, instance id); network down until started by hand. | A fork resumes with its parent's processes and files, and runs next to its parent without clashing. |
| **SB2: re-identity** | `glidex-agent` (D26) and its post-fork hook (D3, D27), the VM Generation ID device (D31), NICs up only after the hook (D28), the freeze around a checkpoint (D29), forks' token TTL (D4, D30); tasks below. | A fork's RNG output, host keys and `machine-id` differ from its parent's; it never sends a packet with the parent's addresses. |
| **SB3: warm forks** (blocked on O9: §0, finding 11) | `copyonwrite` restore on the checkpoint's node; families and node-local fork records (D5); quotas, lifetimes and limits (D8, D9, D13); `keep` and drop (D12). | N warm forks start in about the time of one restore (verify against SB0). Making and dropping a family of N writes once or twice to the cluster, whatever N is. |
| **SB4: remote forks** | `ondemand` restore on another node through the relay; the CPUID fit (D6). | A remote fork runs on a node that fits, its memory paged in as it faults; one that doesn't fit is refused before anything starts. |
| **SB5: chargeback and UI** | Usage per family and fork (D7); the family view in the web UI; `gxctl` commands; docs for users and operators. | A family's cost appears under its owner, and matches its forks' sum. |
| **SB6 (speculative)** | Carrying a prefix-cache handle with a family (§10). | Decided after SB5. |

SB1 needs no VMM change; its storage work is calls hyperstor already
has (snapshot groups and clones). SB3 is where glidex's control plane
changes most.

### SB1's tasks, one PR each

SB1 adds a cluster table for checkpoints. It is written only once every
voter supports it (14-clustering.md §6.6, the feature level).

1. **Snapshot and restore in the VMM client and the shim.**
   `glidex-hv-client` gains `vm.snapshot` and `vm.restore` (source,
   `memory_restore_mode`, `resume`, serial and console); the Cloud
   Hypervisor and Pylon drivers expose them; the shim's launch file gains
   a restore mode, which starts a bare VMM with its API socket and calls
   `vm.restore`, as receive mode calls `vm.receive-migration`.
2. **hyperstor calls.** The driver gains a snapshot group of a list of
   volumes, a clone of a volume at an epoch into a project, and deleting
   a group. Other drivers refuse them (D1).
3. **The fork's restore directory (D18).** A module that takes a
   checkpoint's directory and a fork's mapping (volumes, seed, NIC names
   or sockets, MACs, Pylon's `vm_id`) and writes the fork's directory,
   with the checks. Unit tests on a real v55 `config.json` and
   `state.json`, for tap and vhost-user NICs and a Pylon VM.
4. **Checkpoints.** The table, `POST /vms/{id}/checkpoints`, `GET` and
   `DELETE /checkpoints/{id}` with their RPC twins and Cedar
   `checkpointVm`. On the VM's node: pause, `vm.snapshot` into
   `<state dir>/checkpoints/<id>`, the hyperstor snapshot group, resume
   (D2, crash-consistent; the guest agent's freeze comes with SB2, D29).
   Deleting removes the directory and the group.
5. **Forks**, in four PRs (D22):
   - **5a, fork disks.** A disk whose origin is a checkpoint's snapshot
     (`DiskOrigin::Fork`: the checkpoint, the origin disk, its volume and
     epoch), made by the disk controller as a hyperstor clone of that
     snapshot (`VolumeSource::Snapshot`); other datastores refuse it. The
     API shows it (`ForkOrigin`).
   - **5b, restore on first launch.** A VM recording that it is a fork
     (its lineage, D23) and not yet restored launches through the shim's
     restore mode (`copy`) from its own directory (task 3), mapping the
     parent's disks, seed and NICs onto its own bindings; once it runs,
     it boots from its disks like any VM (D12).
   - **5c, held-down NICs.** The NIC flag `down` (its port plugged in,
     administratively down) and `POST /vms/{id}/nics/{index}/up` (D14).
   - **5d, forks.** `POST /checkpoints/{id}/forks {count}` (Cedar
     `forkCheckpoint`, D11, D19) makes N VMs in the parent's project
     through the usual create path (quotas, addresses): named as D23 says,
     placed on the checkpoint's node (D15), each with clones of the
     checkpoint's disks (5a), its NICs down (5c), and a seed of its own;
     each launches by restore (5b). A checkpoint with forks can't be
     deleted (D21).
6. **Pylon (D16, D25).** Pylon forks: `vm_id` rewritten to the fork's
   number, registration with `pylond` under it, a Pylon VM whose VMM
   predates pylon spec 12 refused, and what parking does across the
   restore recorded for O6.
7. **gxctl, docs and the host check.** `gxctl checkpoint` and
   `gxctl fork`, the user and operator docs, and SB1's host check: a
   running VM forked three times, the forks running next to it with
   their processes and files, their ports held down, and no clash of
   disks, MACs or addresses.

### SB1's host check

On a cluster node with a `hyperstor` datastore, running a build with
SB1. The VM: `sandbox` (runs 1 and 2 named it `labkit`), Cloud Hypervisor, 2 vCPUs, 2 GiB, its root and
one data disk on hyperstor, one NIC on a project network; in the guest,
a process left running (`sleep 100000 &`) and a file written on each
disk. Pylon forks are task 6's (#831).

| # | Step | Passes when |
|---|---|---|
| K1 | `gxctl checkpoint take sandbox` | It is `ready` and says how long the VM paused; the VM runs on; `.glidex/checkpoints/<id>` holds the memory file; hyperstor shows the snapshot group with both volumes. |
| K2 | `gxctl fork <checkpoint> --count 3` | Three VMs, `sandbox-fork-1` to `-3`, on the checkpoint's node, running; `Restore: pending` clears on each; their restore directories go. |
| K3 | In each fork, from its console | The process still runs and both files are there; a file written in one fork is in no other fork, nor in `sandbox`. |
| K4 | `gxctl get` on each fork, hyperstor's volumes, OVN's ports | Each fork has its own clones, MACs and OVN ports: none shared with `sandbox` or with another fork. Its NIC says `down`; from the guest, nothing reaches the network, and `sandbox` still does. |
| K5 | In one fork, set the guest's MAC to the fork's and renew its address, then `gxctl nic-up sandbox-fork-2 0` | It reaches the network with an address of its own, without a restart; `sandbox` and the other forks are unaffected. |
| K6 | Stop and start `sandbox-fork-2` | It boots from its disks, not by restore, and the file it wrote is there. |
| K7 | `gxctl checkpoint rm <checkpoint>`; then delete the forks and remove it again | The first is refused, naming the forks. Then the forks' clones go, and the checkpoint's directory and snapshot group go with it. |
| K8 | K1–K7 again with `sandbox` a Pylon VM (4 vCPUs, so some park), on a node whose Pylon has pylon spec 12 | As above; and `pylond`'s stats list the parent and each fork under its own `vm_id`, none refused, each fork's extra vCPUs parked; the parent's assignment unchanged. A Pylon VM started before the upgrade, if one runs, is refused a checkpoint and keeps running. |

| Run | Date | Build | Result |
|---|---|---|---|
| 1 | 2026-12-13 | 335fd8c7, on a hyperstor-backed node of the test cluster | **Failed** (K4, K5); K7 passed only with a manual step. Ubuntu 24.04 guest, 2 vCPUs, 2 GiB, root and data disk on hyperstor; checks run in the guests over the serial console. See below. |
| 2 | 2026-12-14 | 58ba07a1 (run 1's fixes, #845, #846), same node and guest as run 1 | **Passed**, K1–K7. See below. |
| 3 | 2026-12-16 | 70920016 (#881) with Pylon v0.0.12, same node and guest as run 2, the VM a Pylon VM with 4 vCPUs (elastic 1–4) | **Passed**, K8: K1–K7 and the forks' own `pylond` ids. Two parts not shown: vCPUs parking (`pylond` assigned no cores to any of them), and an older `pylon`'s refusal (no Pylon VM ran from before the upgrade). See below. |

Run 1, step by step:

- **K1 passed.** Checkpoint `ready`, the VM paused 385 ms and ran on. The memory file was 2 GiB with 636 MiB written. Both volumes had a snapshot at epoch 1 in one hyperstor group named after the checkpoint.
- **K2 passed.** Three forks were running, restored, about 7 s after `fork --count 3`, and their restore directories were gone.
- **K3 passed.** In each fork, the heartbeat process went on from the checkpoint's count (not restarted, uptime past the checkpoint's), and both files were there. A file each fork wrote, on either disk, was in no other fork nor in the parent.
- **K4 failed.** The forks had their own clones, MACs, addresses and OVS/OVN ports, and reached nothing while their guests sent with the parent's MAC. But the ports weren't held down (`admin_state: up`): Cloud Hypervisor sets a tap's link up when it opens it, undoing `mod-port down`. Port security alone kept them off the network (#839).
- **K5 failed.** With the guest's MAC set to the fork's own, a fork got its own address and reached the network **before** `nic-up` (#839). `nic-up` then cleared `down` in the API without a restart, but its port was never re-attached: the down mark stayed (#840).
- **K6 passed.** Restarted, the fork booted from its disks (uptime 15 s), with its own and the parent's files.
- **K7 passed with a manual step.** `checkpoint rm` was refused while forks existed, naming them, and the VM's delete was refused while it had the checkpoint. After the forks went, the checkpoint stayed `deleting`: their clones in hyperstor's trash (7 days on that pool) still depended on its snapshot group (#841). Once those six clones were purged by hand, the checkpoint, its directory and its group went at once.

Run 2, step by step:

- **K1 passed.** `ready` in about a second; the VM paused 511 ms and ran on. The memory file was 2 GiB with 638 MiB written; both volumes had a snapshot at epoch 1 in the checkpoint's group.
- **K2 passed.** `fork --count 3` returned with three forks named `labkit-fork-1` to `-3` on the checkpoint's node; all three were running with `Restore: pending` cleared 10 s after the call, and the restore directories were gone.
- **K3 passed.** In each fork the heartbeat went on from its count at the checkpoint, and both files were there; a file each fork wrote, on either disk, was in no other fork nor in the parent.
- **K4 passed.** Each fork had its own clones, MACs, addresses and OVN ports, and its NIC showed `down`. Each fork's port was held with the tap's link up in the guest: `PORT_DOWN NO_RECV NO_FWD`, `admin_state: down`. A fork reached nothing; the parent did.
- **K5 passed.** With the guest's MAC set to the fork's own, the fork got no address and reached nothing **before** `nic-up` (run 1 failed here). After `nic-up`, without a restart (the heartbeat kept counting), the port's hold and mark were gone, the guest took its own address and reached the network. The parent was unaffected, and the other two forks stayed held over the following passes. (Its first ping to one neighbour was lost to a neighbour entry kept from the checkpoint; it answered on the next try.)
- **K6 passed.** Restarted, the fork booted from its disks (uptime 16 s), with its own and the parent's files, and its NIC stayed up.
- **K7 passed.** `checkpoint rm` was refused while forks existed, naming them, and the VM's delete was refused while it had the checkpoint. After the forks went, their six clones were in hyperstor's trash; `checkpoint rm` purged them, and the checkpoint, its directory and its snapshot group were gone 11 s later, with no manual step.

Run 3 (K8), step by step. The VM was `sandbox`, a Pylon VM (`park: vmm`, 4 vCPUs, elastic 1 to 4):

- **K1 passed.** `ready` in about a second; the VM paused 448 ms and ran on. The memory file was 2 GiB with 649 MiB written; both volumes had a snapshot at epoch 1. The checkpoint's `config.json` kept the VM's `pylon` settings, its `vm_id` the number its id gives.
- **K2 passed.** Three forks, `sandbox-fork-1` to `-3`, Pylon VMs, were running with `Restore: pending` cleared 11 s after the call. `pylond`'s stats listed four VMs, none refused, each under the `vm_id` its own id gives, which is also what each fork's VMM reported (`vm.info`); the parent's limits and weight were unchanged.
- **K3 passed.** In each fork, with 4 vCPUs, the heartbeat went on from its count at the checkpoint and both files were there; a file each fork wrote was in no other fork nor in the parent.
- **K4 passed.** Own clones, MACs, addresses and ports; each fork's port held (`PORT_DOWN NO_RECV NO_FWD`, `admin_state: down`); a fork reached nothing, the parent did.
- **K5 passed.** With its own MAC, the fork got no address before `nic-up`; after it, without a restart, it took its own address and reached the network and the parent. The other two forks stayed held.
- **K6 passed.** Restarted, the fork booted from its disks (uptime 16 s) with its own and the parent's files, and registered with `pylond` again under the same `vm_id`.
- **K7 passed.** Both refusals as in run 2; after the forks went (and left `pylond`'s stats), `checkpoint rm` purged their clones, and the checkpoint, its directory and its snapshot group were gone 11 s later.
- **Not shown.** `pylond` on that node (`--no-scx`) reported no cores assigned and no runnable threads for any of the four, so its stats didn't show vCPUs parking. No Pylon VM ran from before the upgrade, so an older `pylon`'s refusal (D25) wasn't run; its unit test covers it.

### SB2's tasks, one PR each

1. **`glidex-agent` and its channel (D26).** The crate (static, musl,
   x86_64 and aarch64, built and shipped as `glidex-meta` is), its unit,
   and the seed's files for it; `guest_agent` on a VM (on by default
   with a vsock device). In `glidex-metad`: `GET /v1/agent/wait`, the
   long request the agent keeps open, answered only over vsock (never the
   network endpoint), with the VM id it came from and nothing to do yet;
   `GET /v1/agent` for a VM's agent state. The agent waits, reconnects
   with a backoff, and logs to the journal.
2. **VM Generation ID (D31).** Checked, nothing to build: Cloud
   Hypervisor v55 has the device in every VM and changes it at each
   restore, and Ubuntu's kernels load its driver (D31). Its reseed is in
   R3.
3. **The post-fork hook (D27, D28).** Built (#1017): `glidex-metad`
   answers a fork's `wait` with what it needs (its VM id, hostname, each
   NIC's MAC, 64 random bytes, the host's time); the hook's steps in the
   guest; `POST /v1/agent/forked` bringing the fork's NICs up; the
   fork's `post_fork` status (`none`, `pending`, `done`, `timed_out`) in
   the API, its 60 s timeout, and an event for each.
4. **The freeze (D29).** Built (#1022). The checkpoint controller asks for a freeze
   through `glidex-metad` and waits up to 5 s; the agent's freeze and
   thaw, its own 30 s thaw; the checkpoint's `consistency`; the hook's
   thaw in a fork.
5. **Forks' token TTL (D30).** Built (#1043). `token_ttl` on a checkpoint (300–3600 s),
   kept by its forks and theirs; `glidex-metad`'s identity and glidex
   tokens capped by it, with the 600 s floor lifted for those VMs only.
6. **gxctl and docs.** Built (#1046). `checkpoint take --token-ttl`, `get` showing a
   fork's `post_fork` and a checkpoint's `consistency`; the user guide's
   *Checkpoints and forks* (what the hook does, what a VM without the
   agent needs by hand), the agent in the guest-side docs, and the
   operator notes.

### SB2's host check

On the node and with the guest of SB1's check (§11's VM, `sandbox`), its
VM created after SB2 so its seed has the agent, and one created before.

| # | Step | Passes when |
|---|---|---|
| R1 | `gxctl checkpoint take sandbox`, with a program writing to both disks | The checkpoint says `consistency: filesystem`; the guest's journal shows the freeze and the thaw; the VM ran on. |
| R2 | `gxctl fork <checkpoint> --count 2` | Each fork's `post_fork` is `done` within a few seconds and its NICs come up without `nic-up`; its filesystems are writable. |
| R3 | In the parent and each fork | `machine-id`, SSH host keys, hostname, MAC and address differ; 32 bytes from `/dev/urandom` read in each right after the fork differ; the clock is the host's. No packet with the parent's MAC or address leaves a fork's port (`ovs-ofctl` counters on the parent's port stay flat while only the forks send). |
| R4 | A checkpoint with `--token-ttl 5m`, then a fork asks `glidex-metad` for an identity token | The token's life is 300 s; the parent's tokens keep their usual life. |
| R5 | The same with the VM created before SB2 | The checkpoint is `crash` after waiting at most 5 s; its fork's `post_fork` is `none` and its NICs stay held until `nic-up`. |
| R6 | Stop the agent in a parent, then fork | The fork's `post_fork` is `timed_out` after 60 s, its NICs held. |

## 12. Open questions

Settled on 2026-11-28: O1 (D11), O2 (D1), O4 (D12), O5 (D4) and O7
(D13). Still open:

- **O3.** Where do memory files live for remote forks: served from the
  checkpoint's node through the relay, or written to a hyperstor volume
  that any node reads? The second survives the checkpoint's node going
  away, at the cost of writing the whole memory once. If hyperstor writes a full memory image fast enough, a hyperstor volume; otherwise the checkpoint's node. SB0 measured the local write (about 0.5 s per GiB, §0.1) but not hyperstor's; that is measured at the start of SB4, which nothing before it waits on.
- **O9.** How does a warm fork share memory when the VM has vhost-user
  devices (§0, finding 11)? Cloud Hypervisor's `copyonwrite` needs
  private guest memory, and hyperstor's disks need it shared. Options:
  `ondemand` restore, if userfaultfd works on shared memory (lazy, but no
  pages shared between forks; needs O8); a copy-on-write that keeps
  memory shared, which is VMM work in Pylon; or forks whose disks aren't
  vhost-user, which D1 rules out. Settled before SB3.
- **O6.** Pylon VMs: does parking and scale-to-zero survive a
  `copyonwrite` restore unchanged (verify in Pylon)? Are parked forks
  cheap enough to keep many alive while an agent compares them?
  *Partly answered by pylon spec 12 §9 (2026-12-15), with `copy`
  restores: a fork starts with no cores, registers as a new VM, and its
  extra vCPUs park soon after; parked idle forks used 0.05 CPU each, as
  an idle VM does. `copyonwrite` and scale-to-zero stay open.*
- **O8.** How does a remote fork's shim get userfaultfd (§0.1, finding
  3)? `vm.unprivileged_userfaultfd = 1` on the nodes (simple, but open
  to every user), `CAP_SYS_PTRACE` for the shim (too broad), or access
  to `/dev/userfaultfd` (Linux 6.1+, by file permission) for the
  `glidex` user, which needs Cloud Hypervisor to open that device
  rather than call the syscall. Settled before SB4.

## 13. Status

| | |
|---|---|
| Spec | Design (#694); SB1 tasks 1–7 merged (#698–#711; task 6, #881; task 7, #834); D1–D17 settled by the owner on 2026-11-28, D18 from §0's finding 9, D25 on 2026-12-15, D26–D31 (SB2) on 2026-12-23, D31 checked against Cloud Hypervisor v55 and Ubuntu's kernels on 2026-12-31 (SB2's task 2 needs no code); SB2's tasks and host check in §11. Open: O3, O6 (in Pylon), O8 (before SB4), O9 (before SB3). |
| Code | SB1 task 1: `vm.snapshot` and `vm.restore` in `glidex-hv-client` (`MemoryRestoreMode`), `snapshot` and `restore_args` on the Cloud Hypervisor and Pylon drivers (QEMU refuses), and the shim's restore mode (`LaunchFile::restore`: the fork's directory, the memory mode, a wait). Task 2: the storage driver's `snapshot_group`, `clone_volume_at` and `delete_snapshot_group` (`GroupSnapshot`), on hyperstor through `CreateGroupSnapshot`, `CloneVolume` and `DeleteGroupSnapshot`; the other drivers refuse them. Task 3: `sandbox::fork_dir`, a fork's restore directory (D18): the checkpoint's `config.json` and `state.json` rewritten for the fork's clones, seed, tap or vhost-user NICs and MACs, and Pylon's `vm_id`, checked for saved states and traces of the parent; the memory linked. Task 4: checkpoints: table 68 behind feature level 7 (`CHECKPOINT_FEATURE_LEVEL`), `sandbox::checkpoint` (the record, written by the API and by its node's progress), the checkpoint controller on the VM's node (`Key::Checkpoint`: pause, snapshot into `<data dir>/checkpoints/<id>`, the hyperstor group, resume, `ready` or `failed`; a round finding one `taking` resumes the VM and fails it; deletion removes the directory, the group, the record), replication to its node only and the node's writes limited to progress (`cluster::sync`), the node id rewritten on join and departure refused (D21), `CreateCheckpoint`, `ListCheckpoints`, `GetCheckpoint`, `DeleteCheckpoint` with their REST twins, Cedar `checkpointVm` and `forkCheckpoint` (D19, D20), and a VM with checkpoints refused deletion. Task 5a: fork disks, `DiskOrigin::Fork` made by the disk controller as a hyperstor clone at its snapshot (`VolumeSource::Snapshot`; other datastores refuse), shown as `ForkOrigin`. Task 5b: a VM's lineage (`spec.fork_of`: checkpoint, VM, root) and `status.restore_pending`; a fork's launch while it is pending writes its restore directory under `<data dir>/checkpoints/forks/<vm>` from its checkpoint and its bindings (`fork_mapping`: the parent's volumes onto its clones, the parent's seed onto its own, each NIC onto its own tap or socket and MAC) and starts the bare VMM in the shim's restore mode (`copy`); once its guest runs, the flag clears and the directory goes, so later launches boot from its disks (D12). Task 5c: `NetworkAttachment::down` (a fork's NICs; never one asked for through the API), passed to netd as `VmPortSpec::down` (hold down, bring up, or leave), which marks the interface (`glidex-down`) and sets its OpenFlow port down or up; the NIC's status records what was last applied, and a change re-attaches its port on the running VM, not a restart; `BringNicUp` (`POST /vms/{id}/nics/{index}/up`, `updateVm`); the API shows `down` on each NIC. Task 5d: `CreateForks` (`POST /checkpoints/{id}/forks {count}`, `forkCheckpoint`): `count` (1 to 16) VMs through the usual create path, all or none, in the parent's project, named `<root>-fork-<n>` with the next free numbers (D23), on the checkpoint's node (pinned there in a cluster, D15), each with a clone of each of the checkpoint's disks on its datastore (`VmOptions::fork`; the root first, owned by the fork and deleted with it, data disks too), its NICs held down with MACs of its own, and `restore_pending`; refused while the checkpoint isn't ready or holds no disks, while its VM's disks differ from the checkpoint's (the fork takes the VM's configuration as it is now), or past D13's limits (16 per family, counted by root, 64 per node); the API shows `fork_of` and `restore_pending`; deleting a checkpoint with forks is refused, naming them (D21). Task 6, Pylon forks: a fork's `pylon.vm_id` is set to the number the fork's id gives at boot (`pylon_vm_id_from_uuid`), as Pylon saves it, not the parent's id as a string; and `checkpointable` on the hypervisor driver, asked before the pause: Pylon's asks the VM's VMM for its configuration (`ChClient::vm_config`) and refuses one without `pylon` (D25). Task 7, gxctl and docs: `checkpoint take|list|show|rm`, `fork <checkpoint> [--count N]` and `nic-up <vm> <index>`; `get` shows a fork's lineage, `Restore: pending` and NICs held down, and `disk list` a fork's disks; the user guide's *Checkpoints and forks*, the gxctl reference, and operator notes (where checkpoints live, a node holding them can't detach). Host check run 1's fixes: a held-down port also receives and forwards nothing (`no-receive`, `no-forward`), which a tap's link coming up doesn't undo (#839); the controller holds it again on each pass, and applies a hold or a bring-up on OVN's `br-int` too, which has no bridge record (#840). A checkpoint records its forks' clone disks (`fork_disks`), and its delete purges those whose disks are gone from hyperstor's trash (`purge_from_trash`, `PurgeFromTrash`) before its group, waiting quietly while the purge runs (D24, #841). SB2 task 1: `glidex-agent`, a static guest program (`crates/glidex-agent`) and its unit, put on the seed beside `glidex-meta` unless the VM asks for none (`guest_agent: false`, `gxctl vm create --no-guest-agent`), built and installed with it (`scripts/build-guest-helper.sh`, the installer, CI and releases); it keeps `GET /v1/agent/wait` open over vsock and logs the VM each answer names, a new one as a fork. `glidex-metad` answers `wait` over vsock only, with the VM it came from, at once when the agent last saw another VM, else after 20 s with nothing to do. SB2 task 3, the post-fork hook: the control plane's `metad.sock` answers `/v1/agent/wait` (the VM, its hostname, and for a fork whose hook is still to run each NIC's parent and own MAC, from the checkpoint's `config.json` and the fork's status, `fork_nic_macs`) and `/v1/agent/forked` (the fork's held NICs up in one write as `vm:<id>`, `bring_held_nics_up`, through the leader's metadata path in a cluster, `Kind::Forked`), both refused from a peer address; the node keeps when each VM's agent last asked and forks' reports in memory (`sandbox::post_fork::Agents`); a checkpoint records whether its VM's agent was live (`guest_agent`); the VM controller sets a fork's `status.post_fork` as its guest first runs (`none` or `pending`), then `done` on the report or `timed_out` 60 s on, with an event each (`PostForkNone`, `PostForkPending`, `PostForkDone`, `PostForkTimedOut`); the API shows `post_fork`. metad answers such a fork's `wait` at once with `fork`, 64 bytes from the host's `/dev/urandom` and its time, and relays `POST /v1/agent/forked`. The agent runs the hook once per fork (`hook`: RNG, MACs and addresses and netplan, `machine-id`, SSH host keys, hostname and `/etc/hosts`, clock, leases and neighbours, `/run/glidex/generation`), reports it, retrying, and then reapplies the network (`netplan apply`); a NIC it can't change stops the report. SB2 task 4, the freeze: the control plane's `metad.sock` holds the agent's `wait` for the VM it knows (`since`, `hold_ms`) until the VM has an order (`sandbox::post_fork::Agents::order`, `next_order`), and takes the report (`/v1/agent/frozen`, `Agents::frozen`); the checkpoint controller, when the VM's agent is live, asks for a freeze and waits up to 5 s for it (`Agents::freeze`, `FREEZE_WAIT`) before the pause, sends a thaw once the VM runs again unless the order was never taken, and records `consistency` (`filesystem` or `crash`), shown by the API. metad passes the hold on instead of sleeping, and relays `POST /v1/agent/frozen?checkpoint=<id>`. The agent freezes each mounted, writable local filesystem from `/proc/self/mountinfo` (`freeze::mounts`; `FIFREEZE`, the root last), reports it, thaws on the host's `thaw` or by itself 30 s on, and in a fork before its hook. SB2 task 5, forks' token TTL: `token_ttl` on a checkpoint (`CreateCheckpoint`, the REST body `{token_ttl}`, 300 to 3600 s; a request field its node can't change), copied to each fork's `fork_of.token_ttl`, the shorter of its checkpoint's and its parent's, so a fork's forks keep it; `glidex-metad`'s identity and glidex tokens for such a VM are capped by it, and its identity tokens may be asked for from 300 s (`workload::vm_ttl`, `FORK_MIN_TTL_SECS`, `ResolvedVm::token_ttl`); the API shows both. SB2 task 6: `gxctl checkpoint take --token-ttl` (`5m` to `1h`, or seconds), the checkpoint's line saying `filesystem-consistent` or `crash-consistent` and its forks' token cap, and `get` showing a fork's `Post-fork:` and its token cap on `Fork of:`; the user guide's *Checkpoints and forks* (the freeze, the hook, a VM without the agent, tokens in a fork), the gxctl reference, and the operator notes on which VMs have the agent. |
| Tests | SB0's measurements (§0.1, 2026-11-28). Task 1: the client's snapshot and restore requests (`ch.rs`), the launch file's restore rules (`launch.rs`), QEMU's refusal (`hypervisor/mod.rs`), and a restore through the shim against a fake VMM, both restored and refused (`shim_tests.rs::a_restored_vm_runs_once_its_vmm_has_restored_it`). Task 2: a group must cover every disk, and other datastores refuse (`hyperstor.rs` unit tests); the calls themselves run against a cluster in task 4's host check. Task 3: `fork_dir` unit tests on a real v55 snapshot of a glidex VM (`sandbox/testdata`, ids replaced): a fork's own devices, devices left behind refused, vhost-user NICs and Pylon's `vm_id`, and the directory with its linked memory. Task 4: the record's progress keeps a deletion asked for meanwhile (`sandbox::checkpoint`); replication and node writes (`sync.rs::checkpoints_are_their_nodes_and_it_writes_only_their_progress`); authorization on the VM and D21's refusal (`security_tests.rs::checkpoints_are_their_vms_operators`); the controller's failures, cleanup and node (`storage_tests.rs::the_checkpoint_controller_fails_cleans_up_and_keeps_to_its_node`). Taking one on a real VM is SB1's host check. Task 5a: a fork origin's stored form and its clone request (`hyperstor.rs::a_fork_disk_is_a_clone_of_its_origins_snapshot`); a fork disk off hyperstor fails, saying why (`storage_tests.rs::a_fork_disk_off_hyperstor_fails_saying_why`). Task 5b: a fork's mapping from a real snapshot covers every device, and its directory names the parent nowhere (`storage_tests.rs::a_forks_mapping_covers_its_checkpoints_devices`); clearing the flag once the guest runs is SB1's host check. Task 5c: a held-down port's commands, its bring-up, and an ordinary NIC left alone (`vm_port.rs::a_held_down_port_is_plugged_in_and_down_until_brought_up`); no restart for it (`vm.rs::a_nic_held_down_or_up_needs_no_restart`); bringing one up takes `updateVm` (`security_tests.rs::bringing_a_nic_up_takes_update_vm`). A port brought up on a running VM is SB1's host check. Task 5d: forks named under their root, a fork's forks in the same family, the family limit, a checkpoint not ready or out of date refused, and a fork's clones deleted with it (`storage_tests.rs::forks_are_named_under_their_root_and_own_their_clones`); forking takes `forkCheckpoint`, a count out of range is invalid, and a checkpoint with forks stays (`security_tests.rs::forking_takes_fork_checkpoint_and_holds_the_checkpoint`). Forks running next to their parent is SB1's host check. Task 6: a fork's numeric Pylon id, other `pylon` fields kept (`fork_dir.rs::vhost_user_nics_and_pylon_vms_are_rewritten`); a VMM without `pylon` in its configuration refused (`pylon.rs::a_pylon_vmm_before_snapshots_is_not_checkpointed`). Run 3 (§11, 2026-12-16, K8) showed forks registering with `pylond` under their own ids. Task 7: gxctl's checkpoint line and a fork's lineage (`vm.rs` unit tests). Run 1's fixes: a held port's three `mod-port` calls and their undoing (`vm_port.rs::a_held_down_port_is_plugged_in_and_down_until_brought_up`); held again on every pass, attached again when changed (`vm.rs::a_held_down_port_is_held_again_on_every_pass`). Run 2 of the host check (§11, 2026-12-14) showed a tap held with its link up, brought up without a restart. D24: forks record their clones on the checkpoint (`storage_tests.rs::forks_are_named_under_their_root_and_own_their_clones`), a node's progress keeps them (`sandbox::checkpoint::a_checkpoints_progress_keeps_its_fork_disks`), and a clone is purged whole as its own volume (`hyperstor.rs::a_forks_trashed_clone_is_purged_whole`); run 2 showed the purge against hyperstor. SB2 task 1: the agent's answers and its noticing a fork (`glidex-agent` unit tests); `wait` refused over the network, answered at once for another VM and held for the same one (`glidex-metad::tests::an_agent_waits_over_vsock_and_learns_its_vm`); the seed's agent and unit (`cloud_init.rs`), and a seed with all three guest programs in its volume (`functional_tests.rs::seed_image_holds_the_pylon_guest_agent`). SB2 task 3: a fork's states and its 60 s (`sandbox::post_fork` unit tests); a fork's NIC MACs from a real checkpoint's config (`storage_tests.rs::a_forks_mapping_covers_its_checkpoints_devices`); the agent endpoints refused over the network and for an unknown VM (`connector_tests.rs::metad_socket_answers_metad_alone_and_only_for_vm_ports`); metad's `fork` answer at once with random bytes and time, and the report relayed (`glidex-metad::tests::an_agent_waits_over_vsock_and_learns_its_vm`); the answer checked, netplan and `/etc/hosts` rewritten, and the hook's files in a guest tree (`glidex-agent` `hook` tests), run once and reported until taken (`a_forks_hook_runs_once_and_is_reported`). The hook in a real fork is R2 and R3, not run yet. SB2 task 4: an order answered to a held `wait`, the report ending the checkpoint's wait, an order nobody took withdrawn and one taken thawed all the same (`sandbox::post_fork::a_freeze_is_an_order_and_a_report`); `/v1/agent/frozen` refused over the network and for an unknown VM (`connector_tests.rs::metad_socket_answers_metad_alone_and_only_for_vm_ports`); metad passing on the hold and the order, and relaying the report (`glidex-metad::tests::an_agent_waits_over_vsock_and_learns_its_vm`, the `route` tests); the filesystems chosen from a mountinfo, the root last, the thaw in reverse, by the host or by itself, and none left frozen when one won't freeze (`glidex-agent` `freeze` tests). A real freeze around a checkpoint is R1 and R5, not run yet. SB2 task 5: the capped lifetimes and the lower floor for forks only (`workload::tests::a_forks_lifetimes_are_capped_and_may_be_shorter`); a fork's identity token of 300 s verified as a relying party would, and 300 s not granted to another VM (`connector_tests.rs::vm_identity_tokens_verify_against_the_directory_jwks`), and its glidex token of 300 s (`connector_tests.rs::a_vm_gets_glidex_tokens_for_its_service_account`); a checkpoint's `token_ttl` out of range refused and shown back (`security_tests.rs::checkpoints_are_their_vms_operators`), taken to its forks and theirs, the shorter kept (`storage_tests.rs::forks_are_named_under_their_root_and_own_their_clones`). A fork asking on a host is R4, not run yet. SB2 task 6: the checkpoint's line, the token TTL's forms and range, `Post-fork:` naming `nic-up` when the NICs stay held, the token cap on `Fork of:` (`gxctl` `vm.rs` unit tests). |
| Not yet | K8's two parts not shown (§11, run 3): vCPUs parking in `pylond`'s stats, and an older `pylon` refused a checkpoint on a host; the per-project change to D13's limits; a fork whose VM's vCPUs or memory changed since its checkpoint gets the checkpoint's in the guest but the VM's current ones in glidex's records; SB2's host check (R1–R6); a fork's `post_fork` and a checkpoint's `consistency` in the web UI; SB3–SB6. |
