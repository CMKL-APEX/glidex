# NVMe disks

Status: **draft** (2027-01-02); nothing is built. N1–N4, N12 and
N13 are settled; the other decisions are proposals, and §9 has the one open
question. Extends
[04-hypervisors.md](04-hypervisors.md) (how each backend attaches disks),
[24-storage.md](24-storage.md) §11.2 (hyperstor volumes) and
[30-pylon.md](30-pylon.md), and uses
[32-live-migration.md](32-live-migration.md).

Every disk glidex gives a VM today is a virtio disk. Some guests can't use
one: an operating system or appliance image without virtio drivers, or
software that looks for an NVMe device. This spec lets a VM have all or
some of its disks as NVMe namespaces instead, on QEMU first and on Pylon after, with the same
glidex disks behind them, hyperstor volumes included.

It is about what the guest sees. Handing a physical NVMe drive to a VM is
PCI passthrough, which exists
([22-host-topology.md](22-host-topology.md)).

## 0. What exists (2027-01-02)

Read in the code, in the help output of QEMU 8.2.2 (Ubuntu 24.04's) and in
hyperstor's specs. Nothing here was tried with a guest. **(verify)** marks
what §8's checks must show first.

| # | Finding | Consequence |
|---|---|---|
| 1 | Cloud Hypervisor has no NVMe device of its own. Its only way to one is an outside process over vfio-user, which it calls experimental. | No NVMe on Cloud Hypervisor (N2). |
| 2 | Pylon's VMM comes from Cloud Hypervisor and has none either. | It needs a controller written for it (§6). |
| 3 | QEMU has `nvme` (a controller) and `nvme-ns` (a namespace with its own `drive`, `nsid`, `uuid` and `bootindex`). | One controller with a namespace per disk needs nothing new in QEMU. |
| 4 | QEMU's NVMe controller is marked as not migratable upstream **(verify)**. | glidex migrates no QEMU VM today (spec 32 §5), so nothing is lost. It rules out adding it later with this device. |
| 5 | QEMU's `nvme` needs a block backend. A hyperstor volume is a vhost-user-blk socket, which QEMU attaches as a whole virtio device (`vhost-user-blk-pci`), not as a backend. | A hyperstor volume needs something between the two (§5). |
| 6 | QEMU can open a vhost-user-blk socket as a backend only when built with libblkio. Ubuntu's isn't. | It would mean a QEMU build of our own. |
| 7 | 24-storage.md S58 designs `glidex-volume-nbd`, a library that shows an attached volume as an NBD server on a Unix socket, for `qemu-img` (glidex#1044). It isn't built yet. QEMU opens NBD as a backend. | The same crate could serve a VM's disk, if it does more than `qemu-img` needs (§5). |
| 8 | Disks are on the command line at launch. None is attached to a running VM (26-apps.md plans it). | No hot-plug to design here. Whoever adds it for virtio adds it for namespaces too. |
| 9 | The default kernel arguments say `root=/dev/vda`. Extracted kernels carry the image's own, which usually name a label or a UUID. | A kernel boot needs another default (N7). |
| 10 | Disk metering finds QEMU's disks by the device id `vd<i>`. | Namespaces keep those ids, if `query-blockstats` names them the same way **(verify)**. |

## 1. Goals and non-goals

**Goals**
- A VM's disks as NVMe, chosen when the VM is made or while it is stopped,
  on QEMU and on Pylon.
- The same disks, datastores, images, quotas and metering as now. A disk is
  the same disk on either bus, and can change bus.
- A VM can have disks on both buses at once.
- Hyperstor volumes work, without SPDK.
- On Pylon, VMs with NVMe disks migrate live.

**Non-goals**
- Speed. An emulated NVMe controller isn't expected to beat virtio. virtio
  stays the default and the recommendation.
- NVMe over fabrics, to guests or from them.
- Zoned namespaces, several controllers on one namespace, SR-IOV, and
  end-to-end data protection.
- Live migration and checkpoints of QEMU VMs.
- Drivers for guests without virtio *network* support. The NIC stays virtio
  (N12).

## 2. Decisions

| # | Decision | Why |
|---|---|---|
| N1 | (Settled 2027-01-02.) **QEMU first, Pylon after.** Pylon's live migration of virtio disks comes before both (spec 32 LM9), and NVMe on Pylon isn't released until its migration is tested. On QEMU, hyperstor volumes (NV2) come before Pylon (NV3). | QEMU has the device, so it shows soon whether the rest is right. Hyperstor volumes are wanted on QEMU too, though its VMs can't migrate. |
| N2 | (Settled 2027-01-02.) **No NVMe on Cloud Hypervisor.** A VM with any NVMe disk is refused there. | Finding 1. |
| N3 | (Settled 2027-01-02.) **No SPDK.** | It wants cores and hugepages of its own on every host, and would be a second data path beside hyperstor's. |
| N4 | (Settled 2027-01-02.) **A VM can mix buses.** `disk_bus`, `virtio` (the default) or `nvme`, is the bus of the root disk, the seed and every data disk that names none; a data disk can name its own. The choice belongs to the VM's use of the disk, not to the disk. | A guest without virtio drivers sets one field. A guest with them can keep its root on virtio and have one NVMe disk for software that looks for it. The root may have no id when the VM is made, so it follows the VM's field. |
| N5 | **One controller, a namespace per NVMe disk, in today's order:** the root disk, then the data disks, then the seed, numbered from 1 and leaving out the virtio ones. A VM with no NVMe disk has no controller. | An NVMe root is `/dev/nvme0n1` when the VM has no other NVMe controller. One controller per disk would be numbered in the order the guest finds them. |
| N6 | **A namespace's UUID is the disk's id**, and the controller's serial the first 20 hex digits of the VM's id. | A guest can name a disk in a way that outlives its order: `/dev/disk/by-id/nvme-uuid.<disk id>`. The serial belongs to the controller, so it can't tell disks apart as virtio's does. |
| N7 | **On a kernel boot with the default arguments, an NVMe root is `/dev/nvme0n1`;** a virtio root stays `/dev/vda`. With an NVMe root, arguments that say `root=/dev/vd…` are refused, and so is the default for a VM that also has PCI devices passed through. Such a VM names its root by label or UUID. | A VM that can't find its root is hard to diagnose. A passed-through NVMe drive may become `nvme0`. |
| N8 | **A disk's bus changes only while the VM is stopped** (`409` otherwise), and glidex doesn't look at whether the guest can boot from the new bus. The docs say what to check. | Devices are fixed at launch. What is inside the guest isn't glidex's to know. |
| N9 | **A hyperstor volume reaches QEMU's NVMe controller through a small process per VM, `glidex-vol-bridge`**, built on S58's crate (§5). Proposed; Q2. | No root, kernel module or QEMU of our own. `hyperstor-vhost` stays the one holder of a node's volumes, so S26's and S31's rules stay true. |
| N10 | **A node says what it can do:** `features.nvme_disks`, the list of hypervisors it can give NVMe disks on. The scheduler places such a VM only there. The field needs a feature level of its own; until every server has it, an NVMe disk is refused (`409`). | An older server would drop the field and start the VM with virtio disks, which such a guest can't boot from. |
| N11 | **On Pylon, the controller is Pylon's own**, in its VMM, opening files itself and hyperstor's sockets as a vhost-user front end (§6). | There it can put the guest's own pages in the request, with no copy and no process between. It can also save its state, which a migration needs. |
| N12 | (Settled 2027-01-02.) **Linux guests first.** Windows is an area of its own, later. | Windows has no virtio network driver either, and glidex offers no other NIC. |
| N13 | (Settled 2027-01-02.) **QEMU VMs get NVMe disks on hyperstor volumes** (NV2), not only on files and LVM volumes. | Otherwise NVMe and hyperstor together would wait for Pylon. |

## 3. What the user sees

- **API:** `disk_bus` (`DISK_BUS_VIRTIO`, `DISK_BUS_NVME`; unset is virtio)
  in `CreateVm`, in the VM and in `VmChange`. `data_disk_buses`, a list of
  a data disk and its bus, in the same three, for those that differ;
  `AttachDisk` takes an optional bus. Detaching a disk drops its entry, and
  an entry for a disk the VM doesn't have is refused (`400`). Refusals: with Cloud
  Hypervisor, or with no hypervisor named where the default is Cloud
  Hypervisor (`400`, saying which to choose; glidex doesn't change the
  hypervisor itself); changed while running (`409`); N7's `root=`; N10's.
- **gxctl:** `gxctl create … --disk-bus nvme`, a bus for one data disk when
  it is given or attached, flags to change either on a stopped VM, and each
  disk's bus in the VM's details.
- **UI:** a choice in the create form's advanced part, offered only for a
  hypervisor that has it, a choice per data disk, and each disk's bus on
  the VM's page.
- **Docs:** when to use it (a guest without virtio drivers) and when not
  (speed), device names (with both buses,
  `/dev/vd…` letters count only the virtio disks), and changing an existing VM: its initramfs must
  hold the `nvme` driver and its `fstab` must not name `/dev/vd…`.

## 4. QEMU

```
-device nvme,id=nvme0,serial=<20 hex>,max_ioqpairs=<n>,msix_qsize=<n+1>,ioeventfd=on
-blockdev {…,"node-name":"disk0",…}
-device nvme-ns,bus=nvme0,drive=disk0,nsid=1,uuid=<disk id>,id=vd0,bootindex=1
-blockdev {…,"node-name":"disk1",…}
-device nvme-ns,bus=nvme0,drive=disk1,nsid=2,uuid=<disk id>,id=vd1
```

- With both buses, a virtio disk keeps today's device and has no namespace.
  Ids stay `vd<i>` by the disk's place in the whole list, so metering
  doesn't depend on the bus. They aren't the guest's names.
- The `-blockdev` part doesn't change: format, backing-file rule, direct
  I/O, locking and `host_device` stay as they are for files and LVM
  volumes.
- `n` is the VM's vCPUs, at most 64, and counts `max_vcpus` where set.
- Blocks are 512 bytes, so that cloud images' partition tables work.
- A disk without an id (a host path, the seed) gets a UUID derived from the
  VM's id and its place, so that it stays the same.
- The seed is read-only. If QEMU's namespace can't be **(verify)**, the
  seed is a copy made for that launch, and a write to it changes nothing
  that lasts.
- The firmware boots namespace 1 through `bootindex` **(verify)**, with
  Secure Boot too.
- The controller is ahead of passed-through devices on the PCI bus. That
  makes `nvme0` likely, not certain, which is why N7 refuses the default.
- The extractor VM and the image tools keep virtio.

**Security.** QEMU's NVMe emulation is more code facing the guest than
virtio-blk's. It runs in the same unprivileged unit, and only in VMs that
ask for it.

## 5. Hyperstor volumes on QEMU

| | A. `glidex-vol-bridge` (proposed) | B. `hyperstor-ublk` | C. QEMU with libblkio |
|---|---|---|---|
| Path | QEMU → NBD on a Unix socket → bridge → `hyperstor-vhost` | QEMU → `/dev/ublkbN` → `hyperstor-ublk` | QEMU → `hyperstor-vhost` |
| Root on the node | No | Yes: a root process per volume and the `ublk_drv` module | No |
| Who holds the volume | `hyperstor-vhost`, as now | Another kind of client: S26, S31, the probe and staging each need a second case | `hyperstor-vhost`, as now |
| Extra cost per request | A socket and a copy | The block layer | Least |
| To build | The bridge, with reconnecting | A root helper, its units and device permissions, and taking devices back after a restart | Nothing in glidex, but a QEMU to build, ship and patch for security |
| `hyperstor-vhost` restarts | The bridge connects again and sends what wasn't answered | Not affected, but a restart of `hyperstor-ublk` itself is | Unknown **(verify)** |

**A, in detail.**

- It serves only the VM's NVMe disks on hyperstor. A virtio disk on
  hyperstor keeps its direct path to `hyperstor-vhost`, in the same VM too.
- One process per VM that needs it, in the VM's own unit and cgroup,
  started before QEMU and ended after it. It doesn't run in the control
  plane, whose restart must not touch a running VM. The shim starts it, so
  it is one more program on the shim's list.
- One NBD socket per volume in the VM's runtime directory, which only
  glidex's user can open. QEMU opens it with `"driver":"nbd"` and a
  `reconnect-delay`, so requests wait rather than fail if the bridge is
  started again.
- Beyond what S58 needs for `qemu-img`: many requests at once, flush and
  forced writes passed on as given, trim and write-zeroes, and connecting
  again to `hyperstor-vhost`.
- **The rule that matters:** a write that was answered is never lost, and
  one that wasn't may be sent again only when the first can no longer land
  after a later write to the same place. Both the bridge's restart and
  `hyperstor-vhost`'s must keep to it. This is the part to test hardest
  (§8).
- The bridge's memory is shared with `hyperstor-vhost`, not the guest's, so
  a VM needs no shared guest memory for these disks.
- The VM's unit must stay within its CPU and memory limits with the bridge
  in it; what it needs is measured in NV2.

NV2 begins by measuring A against virtio on the same volume. If A costs
more than the person steering accepts, B is next.

## 6. Pylon

Work in the Pylon repository, with its own design there. What glidex needs
from it:

- `--disk …,bus=nvme`, or its like, per disk, beside virtio ones, with the
  order, UUID and serial of N5 and N6, over the two backends it has: files, and vhost-user sockets.
- The guest's pages handed to `hyperstor-vhost` as they are. NVMe's page
  lists become a virtio request's buffers.
- **Migration.** When paused, the controller takes no new commands, waits
  for those under way, and saves its registers, queues and features. After
  the move it goes on from there, and the guest sees no reset. Its writes
  to guest memory, completions and read data alike, are in the dirty log,
  as virtio's are. The volume moves as it does today (hyperstor's
  delegate).
- A release that has it, which the migration check asks for on both nodes,
  as decision 29 of spec 32 does for v0.0.13.

**Security.** The controller reads queues and page lists the guest wrote:
every address and length is checked, loops in page lists end, and the
parser is fuzzed before a release.

Checkpoints and forks (spec 33) need the same saved state. They come after
migration, and are refused for such VMs until then.

## 7. Milestones

| Milestone | Depends on | Done when |
|---|---|---|
| **NV0** this spec | – | §9's question is settled |
| **NV1** QEMU, files and LVM volumes | NV0 | A cloud image boots from NVMe through firmware and through a kernel, with a data disk and a seed, and goes back to virtio; one VM has disks on both buses |
| **NV2** QEMU, hyperstor volumes | NV1; S58's crate (24-storage.md §8.6, task 2) | The same on hyperstor, and a busy disk keeps every answered write through restarts of `hyperstor-vhost` and of the bridge |
| **NV3** Pylon | NV2; spec 32 LM9 checked on hosts | The same on Pylon, files and hyperstor |
| **NV4** Pylon, live migration | NV3 | A busy VM moves there and back with its data checked. NV3 isn't released before this |

**NV1's tasks**, one PR each:

1. `disk_bus` and `data_disk_buses` in the record, the API and its refusals, the feature level,
   `features.nvme_disks` and the scheduler (N4, N8, N10).
2. QEMU's arguments and the kernel default (N5–N7), with an `#[ignore]`d
   test that boots a guest; the block counters.
3. gxctl, the UI and the docs.

Until NV2, a hyperstor volume as an NVMe disk is refused, naming the disk.
One on virtio in the same VM is not.

## 8. Checks

On a host, when the person steering agrees:

| # | Check | Expected |
|---|---|---|
| NV-H1 | A QEMU VM from each catalog image with `nvme`, firmware boot; one with Secure Boot | Boots; root on `nvme0n1`; `by-id` names carry the disk ids; the seed is applied |
| NV-H2 | A kernel boot, with the default and with the image's own arguments | Boots |
| NV-H3 | A VM changed from virtio to NVMe and back | Boots both times, same data |
| NV-H4 | A Linux image without virtio disk drivers, or with them blocked (N12) | Boots and uses its disks |
| NV-H5 | Metering of an NVMe VM under a known load | The counters match the load |
| NV-H6 | On hyperstor: four writers that read back what they wrote, while `hyperstor-vhost`, then the bridge, is restarted and killed, over and over. With a few ms of delay added to the storage network | No write lost or changed, no hang |
| NV-H7 | IOPS, throughput, latency and host CPU: virtio, NVMe on a file, NVMe on hyperstor | Recorded; the input to Q2 |
| NV-H8 | Pylon: NV-H6's load through 40 moves, with the same delay | No hang, no lost write |
| NV-H9 | Both buses in one VM: a virtio root with an NVMe data disk, and the other way round; a hyperstor volume on each bus | Boots; each disk has its own data, name and counters |

The delay in NV-H6 and NV-H8 is there for a reason: with fast storage, few
requests are under way at the moment that matters. hyperstor#826's hang
showed once in 106 moves without a delay, and in every run with one.

## 9. Open questions

- **Q2. How do hyperstor volumes reach QEMU?** Proposed: A, the bridge (§5),
  decided for good by NV-H7's numbers.

Settled 2027-01-02: Q1, which guests (N12); Q3, mixing buses (N4); Q4,
hyperstor on QEMU before Pylon (N1, N13).

## 10. Status

| | |
|---|---|
| **Spec \| Code** | Nothing built |
| **Tests** | None |
| **Not yet** | Everything: NV1–NV4, and NV-H1–NV-H9 |
