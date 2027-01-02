# VM folders and packages

Status: **draft** (2027-01-02); of VF1, tasks 1–3 are built. D1–D7 and D14–D17 are
settled; the other decisions are proposals, and §9 has the open questions.
VF1 is next (§8.1). Extends [24-storage.md](24-storage.md) (what a shared
datastore holds, and re-placing VMs, §9), [32-live-migration.md](32-live-migration.md)
§5 (what can migrate), [04-hypervisors.md](04-hypervisors.md) (the UEFI
variable store), [34-operations.md](34-operations.md) (two new kinds) and
[11-security.md](11-security.md) (new actions).

A VM is more than its disks. It may have a cloud-init seed of its own, a
kernel, and UEFI variables. Today these are files on one host, and the VM
can't follow its disks to another node without them (glidex#1047). There is
also no way to take one VM to another cluster: only a whole node can leave
with its VMs (14-clustering.md §5.8).

This spec adds two things:

- a **VM folder**: one directory per VM, on a shared datastore, that holds
  the VM's small files;
- a **VM package**: one file that holds a VM, to import it in another
  cluster. Its disks are copied into it, or, where both clusters use the
  same hyperstor cluster, only named.

## 0. What exists (2027-01-02)

Read in the code and in hyperstor's API, not tried on a host.

| # | Finding | Consequence |
|---|---|---|
| 1 | `cloud_init_path`, `kernel_image_path`, `initrd_path` and `firmware_path` are paths on a host, stored as given and fixed at create. Placing a VM doesn't look at them (glidex#1047), and neither does the scheduler (24-storage.md §5.3). | A VM can be placed where its files aren't, and then fails to start. |
| 2 | 32-live-migration.md §5 says a VM with a seed on a host path can't migrate. The check didn't refuse it. | Fixed on its own (#1051). |
| 3 | A seed glidex generates is written at each launch to the VM's runtime directory, `/run/glidex-cp/vms/<id>/`, which has the same path on every node. A migration's target writes it too. | A seed of the user's own can take the same way (D4). |
| 4 | QEMU's UEFI variables are in `firmware-vars/<vm>.fd` in the node's data directory. A VM placed elsewhere starts with fresh ones. The old file is removed only if the VM is deleted on that node. | They should be in the folder (D5). |
| 5 | A `shared-dir` datastore is any filesystem each node mounts under `/srv/glidex`. Its marker binds it to one glidex cluster (24-storage.md S5). | It can hold the folders, but two clusters can't share one. Between clusters there must be a package. |
| 6 | hyperstor has a filesystem of its own, hsfs. Its documentation says it mounts on Linux 6.14 and later, needs a metadata server, keeps `fcntl` locks across hosts, and shows a file closed on one host whole to a later open on another. | A hyperstor site needs no NFS for the folders, if hsfs passes VF2's check. |
| 7 | A hyperstor disk's volume id is made from the disk's id, and glidex takes a volume over from a hold labelled with another node's name (24-storage.md S26). | Two glidex clusters must never both have a record of one volume: each could take it from the other, or delete it. |
| 8 | hyperstor's `CloneVolume` makes a volume from another's snapshot without copying data, with an id of the caller's choice, in a project the caller names, which may be another tenant's. `FlattenVolume` later frees it from its parent. | A package can name a snapshot, and the importing cluster makes a volume of its own from it (D9). |

## 1. Goals and non-goals

Goals:

- A stopped or lost VM whose disks are shared starts on any node that
  reaches them, with its own seed, boot files and UEFI variables.
- No host path in a new VM, except a host-path root disk.
- One VM taken to another cluster with two commands, with or without
  copying its disks.

Non-goals:

- Disks in the folder. They stay where their datastore keeps them (D2).
- Editing a VM by editing its folder (D3).
- Importing other systems' formats (OVF, OVA), or exporting to them.
- Moving a running VM between clusters.
- Backups on a schedule.

## 2. Decisions

| # | Decision | Why |
|---|---|---|
| D1 | (Settled 2027-01-02.) **A VM's small files live in one folder per VM, on a shared datastore.** glidex has no store of its own for them in its database. | The files follow the VM because every node sees them. Nothing new to replicate. |
| D2 | (Settled 2027-01-02.) **Disks stay out of the folder.** | Hyperstor's disks are block volumes, and live migration needs them to be. Disks on other datastores already have their place. |
| D3 | (Settled 2027-01-02.) **The database stays the truth; the folder's `vm.json` is a copy**, written after each change. glidex never reads it to run the VM. | Two truths would drift apart. The copy is for a person who has lost the database, and for packages. |
| D4 | (Settled 2027-01-02.) **At launch the node copies the seed from the folder to the VM's runtime directory**, where a generated seed goes, and the VM opens that copy. A migration's target does the same. | A running VM doesn't depend on the shared filesystem for its seed, and the path is the same on every node, so the VM can live-migrate. The seed is small. |
| D5 | (Settled 2027-01-02.) **The UEFI variable store is used in the folder itself.** | It is written while the VM runs. A copy taken back at stop would lose the writes of a VM that crashed. |
| D6 | (Settled 2027-01-02.) **Files given at create are copied into the folder**, and the VM's record then names the folder's file, not the host's. Kernels and firmware from the image library stay images: they already reach every node. | What the user gave can change or go away without the VM noticing. |
| D7 | (Settled 2027-01-02.) **One package format, in which each disk is a full copy or a reference to a hyperstor volume.** | A full copy works between any two clusters. Where both use one hyperstor cluster, copying the data would be waste. |
| D8 | **A package is made from a stopped VM.** | Its disks, UEFI variables and settings then agree. Snapshots could allow a running VM later (§9, Q5). |
| D9 | **A reference names a snapshot, never the live volume. Import clones it into a volume of its own**, with a new id, in the importing project, and then flattens the clone in the background. | No volume ever has two owners (§0 #7). The source VM keeps working, and either side can be deleted without harming the other. |
| D10 | **Import makes a new VM**: new ids, and new MAC addresses. Keeping the source's MAC addresses must be asked for. | The source may still exist. Two VMs with one MAC address on one network break both. |
| D11 | **Import is a create, with the importer's rights.** Everything the package asks for is checked as if the importer had typed it. A package can't name a host path or a PCI address. | A package is a file from outside. It must give its importer nothing they couldn't have had. |
| D12 | **A package leaves out the seed unless asked** (`--with-seed`), and never holds a glidex credential, token or key. It lists what it left out. | Seeds often hold passwords and tokens. The disks may hold secrets too, and the guide says so. |
| D13 | **Moving a VM to another cluster is an export, an import, then a delete of the source**, each asked for by a person. | The two clusters don't know each other. Nothing is removed until someone has seen the new VM work. |
| D14 | (Settled 2027-01-02, Q1.) **Whoever may create a VM in a project may give it a seed of their own, uploaded from their machine.** It doesn't need `useHostPath`. Kernels, initramfs and firmware given as files still do. | The hypervisor reads the seed as a raw, read-only disk, and the guest is the user's own. A path on the server could name any file glidex can read; an upload can't. |
| D15 | (Settled 2027-01-02, Q3.) **Only a `system-admin` imports by reference**, until the check in §7 has been tried on a real hyperstor. | The import reads a volume another cluster made. A mistake there would show one project's data to another. |
| D16 | (Settled 2027-01-02, Q4.) **Glidex doesn't encrypt packages.** | People can encrypt the file with a tool they trust, and glidex then has no keys to keep or lose. |
| D17 | (Settled 2027-01-02, Q7.) **In a cluster, a VM has a folder only if a shared datastore is set as the home of VM folders.** Without one, an uploaded seed is refused, saying how to set one; host paths and UEFI variables stay on the node, as before this spec. A standalone host with no home set keeps an uploaded seed on `local`; files given there as paths are used in place (Q8, 2027-01-02). | The server that takes the request is often not the node that runs the VM. Sending it the files would need a transfer, retries and a clean-up, for a VM that still couldn't leave that node. |

## 3. The folder

```
<datastore root>/vms/<vm-id>/        0700, owned by glidex
├── vm.json          the VM's settings, without secrets (D3)
├── seed.img         the user's own cloud-init seed, if any
├── vars.fd          the UEFI variables (QEMU)
└── boot/            a kernel, initramfs or firmware given as a file
```

**Where.** One datastore is the home of new VMs' folders:
`gxctl datastore set <name> --vm-folders`. In a cluster it must be a
`shared-dir` datastore. Without one, a cluster makes no folders, and works
as it does today (D17). On a standalone host with no home, a VM has a
folder, on `local`, only for a seed uploaded to it; files given as paths
are used in place. The VM's record names its folder's datastore; a VM without
a folder names none.

**Who writes.** The server that takes the create request writes the seed
and boot files before it records the VM. If it doesn't reach the home
datastore, the create fails and says so. After that only the VM's node
writes there; `vm.json` waits for a VM that has no node yet. Each file is written
under a temporary name, flushed, and renamed. `vars.fd` is the exception:
the hypervisor writes it in place, on the one node the VM is placed on.

**Limits.** A seed is at most 16 MiB; the boot files of a VM together, at
most 1 GiB. Folders don't count against a project's `disk_gib`.

**Deleting the VM** removes its folder. If the datastore can't be reached,
the removal is retried, as a disk's storage is (24-storage.md S42).

**A datastore that goes away.** A running VM keeps running, except that a
QEMU guest that writes its UEFI variables waits. A VM that needs a file from
its folder doesn't start until the datastore is back. Its `Ready` condition
says so (`FolderUnreachable`), and names the datastore.

## 4. Creating and placing VMs

- **Create.** `--cloud-init FILE` names a file on the user's machine, which
  gxctl uploads (D14); so does the web UI's form. Over the API,
  `cloud_init_path` still names a file on the server and needs
  `useHostPath`. `--kernel PATH`, `--initrd PATH` and `--firmware PATH` name
  files on the server and need `useHostPath`, as today. All are copied
  (D6), and the create fails if one can't be read. Without a home for
  folders, paths are used where they are, on the VM's node, and in a
  cluster a seed can't be uploaded (D17). A host-path root disk is unchanged.
- **The scheduler** treats the folder's datastore as it does a disk's: only
  nodes that reach it are considered.
- **`place`** takes a folder on a shared datastore to any node that reaches
  it. A folder on `local` with a seed or boot files is refused, naming
  them. One with only UEFI variables moves as today, and the variables
  start fresh.
- **Live migration** allows a seed in the folder (D4), and boot files when
  the folder's datastore has the same path on both nodes (24-storage.md
  S14). This changes 32-live-migration.md §5.

**VMs from before** have host paths in their records:

- `place` and live migration refuse them, naming each path and the command
  below. This closes glidex#1047. Placing such a VM on the
  node it is on already is allowed. So are the create and the scheduler's
  first choice of a node: give `--node` for the node that has the files.
- `gxctl vm adopt-files <vm>`, on a stopped VM, has its node copy the files
  into a folder and rewrite the record.
- `gxctl vm set-files <vm> --cloud-init FILE …` gives a stopped or lost VM
  new files, for when its node and the old ones are gone.

## 5. The package

`<vm name>.gxvm`, a tar file:

```
manifest.json        first, at most 1 MiB
files/               the folder's files, as in §3
disks/root.qcow2     a full copy: standalone qcow2, compressed
disks/data-1.qcow2
```

`manifest.json` has the format's version, the VM's settings, each file's
size and SHA-256, what was left out, and for each disk one of:

| Kind | Holds |
|---|---|
| `copy` | the file's name in the package, its virtual size and SHA-256 |
| `reference` | the hyperstor cluster's id, the pool, the volume, the snapshot's epoch, its size, and a secret (§7) |

- **Networks, project, credential, service account, GPU pools, datastores
  and images** are given by name, as information for the importer. They
  belong to the source cluster and are mapped at import.
- **A linked disk** is copied with its image's data, so it stands alone. By
  reference it needs nothing: hyperstor's snapshot includes what the disk
  reads from its image.
- A package may mix both kinds, for a VM with disks on two datastores.

## 6. Export and import

**Export:** `gxctl vm export <vm> [--disks copy|reference|auto] [--with-seed]
[--to <datastore> | --output FILE]`. An operation, `export-vm`.

1. Check that the VM is stopped, and hold it: no start, place, resize or
   delete until the export ends (`409`, with the operation).
2. Hyperstor disks by reference: take one snapshot of them together,
   `CreateGroupSnapshot`.
3. Full copies: `qemu-img convert` into the package's place, on a node that
   reaches the disk. For hyperstor disks this goes through 24-storage.md
   S12's path.
4. Write the package on a shared datastore, under `exports/`. Without
   `--to`, gxctl downloads it, and it is removed after that.

`auto`, the default, never guesses: it copies, and says which disks could
have been references.

**Import:** `gxctl vm import <FILE | datastore:name> [--name N]
[--project P] [--network src=dst]… [--credential C] [--datastore D]
[--cloud-init FILE] [--keep-macs] [--dry-run]`. An operation, `import-vm`.

1. Read and check the manifest. `--dry-run` stops here, and prints what
   would be made and what is still missing.
2. Everything the source had that can't be matched must be mapped or
   dropped by the importer: a network, a credential, a GPU pool, a seed
   that was left out. Nothing is matched by name silently.
3. Make the disks. A copy goes through the confined check every uploaded
   image goes through (36-image-service.md I5). A reference is cloned (D9).
4. Write the folder, then create the VM, stopped.

If it fails or is cancelled, what it made is removed.

**When a reference can be used.** The importing cluster has a hyperstor
datastore on the same hyperstor cluster and the same pool, its identity
there may reach the volume, and the snapshot still exists. Otherwise the
import is refused, naming which of these failed and saying to export with
`--disks copy`.

**How long a reference lasts.** The export's snapshot is kept for 7 days by
default (`--keep DAYS`), then deleted. `gxctl vm exports` lists them, and
`gxctl vm export rm` ends one early. hyperstor doesn't delete a snapshot
that a clone still reads from, so an import that has begun isn't harmed;
glidex tries again until the clone is flattened. Until the snapshot is gone,
the source's disk can't move to another pool (hyperstor's `MoveVolume` takes
no volume with snapshots), and the space it holds is the source's.

## 7. Security

| Threat | What stops it |
|---|---|
| A package names someone else's volume, to read it | The snapshot is named with a hash of a secret made for that export, and the package holds the secret. Import checks that they match, so only an export's own snapshot can be cloned. hyperstor also refuses a volume outside the realms of the importing cluster's identity. |
| A package with a harmful disk image | The confined check, as for uploads: no backing file, no data file, a limit on size. |
| File names that climb out of the folder | Only the names of §3 and §5 are accepted. |
| A package that asks for more than its importer may have | D11. |
| Secrets in a package | D12. A package with disks must be kept as the disks are. Packages aren't encrypted (D16). |

**A package with a reference is a key to the disk's data** until its
snapshot is deleted. The guide says so.

New actions:

| Action | On | Who, in the base policy |
|---|---|---|
| `exportVm` | the VM | the project's owners: it takes a whole disk out of the project |
| `importVm` | the project | its editors, who also need `createVm`, `createDisk` and `useDatastore` |
| `importVmReference` | the datastore | `system-admin` (D15) |

Both operations are audited, with the package's SHA-256 and its disks'
kinds.

## 8. Milestones

| Id | Scope | Status |
|---|---|---|
| VF0 | This spec | Done |
| VF1 | The folder: the datastore's `vms` default, create, launch, UEFI variables, delete, `place`, `adopt-files` and `set-files`; the refusals of glidex#1047 | Planned |
| VF2 | Live migration with folders, and the host check on NFS and on hsfs (§10) | Planned |
| VF3 | Packages with full copies. Hyperstor disks need 24-storage.md S12 | Planned |
| VF4 | Packages with references | Planned |
| VF5 | The web UI: a VM's files, Export and Import | Planned |

The refusal in live migration (§0 #2) is a bug fix and needn't wait for VF1.

**An older release** would ignore the folder, and start a VM without its
seed. So new folders are made only once every node has the feature level
that comes with VF1, and VF3's operations likewise (34-operations.md D32).

### 8.1 VF1's tasks

One PR each, merged in order:

| # | Task | Status |
|---|---|---|
| 1 | The home of VM folders: a datastore's `default_for_vms`, in the API and gxctl | **Done** |
| 2 | The folder: the feature level, the folder in the VM's record, create copying the files given as paths, the scheduler, launch (D4), `vm.json`, delete | **Done** |
| 3 | The seed's upload: the API, gxctl's `--cloud-init FILE`, its limit and its rights (D14). The seed goes in the create request (`cloud_init_seed`), in gzip, so that it fits the API's 4 MiB message; the web UI's form is VF5's | **Done** |
| 4 | UEFI variables in the folder (D5), for VMs made from then on | Planned |
| 5 | `adopt-files` and `set-files`, and the refusals: `place` and live migration refuse a VM with a seed, kernel, initramfs or firmware on a host path (glidex#1047) | Planned |

The refusals come with the commands that repair a refused VM (owner,
2027-01-02). Without them, a lost VM with one of these files on a host path
could not be placed again, even if someone had put the file on another node.

## 9. Open questions

| # | Question | Answer, or what is proposed |
|---|---|---|
| Q1 | May a user without `useHostPath` give a seed, uploaded from their own machine? | **Answered** (owner, 2027-01-02): yes, for the seed only (D14). |
| Q2 | Should a host path still be possible without copying it? | **Answered** (owner, 2027-01-02): no, except the root disk (D6), and where no home for folders is set (D17, Q8). |
| Q3 | Who may import by reference? | **Answered** (owner, 2027-01-02): a `system-admin`, for now (D15). |
| Q4 | Should packages be encrypted? | **Answered** (owner, 2027-01-02): not by glidex (D16). |
| Q5 | Export a running VM? | Later, for VMs whose disks are all on hyperstor: a group snapshot, as after a power cut. |
| Q6 | A copy of a VM within one cluster? | Later, from the same steps, without a package. |
| Q7 | In a cluster with no shared home for folders, where do a VM's files go? | **Answered** (owner, 2027-01-02): there is no folder; an uploaded seed is refused (D17). |
| Q8 | On a standalone host with no home set, are files given as paths copied too? | **Answered** (owner, 2027-01-02): no. Someone who rebuilds a kernel and restarts the VM relies on the path being read again at each start. Setting a home turns copying on. |

## 10. Tests and checks

- **VF1:** an editor without `useHostPath` uploads a seed, and is refused a
  path on the server and a seed over the limit; a VM with a seed, placed on another node, starts with the same
  seed (two nodes, one shared directory); UEFI variables follow; each
  refusal of §4; `adopt-files` on an old record; a folder whose datastore
  goes away and comes back; the folder gone after a delete, and after one
  retried.
- **VF3:** export and import between two test clusters, with contents
  compared; a package cut short, with a wrong digest, or with a bad file
  name; a cancel at each step leaves nothing behind.
- **VF4**, with the fake hyperstor API: the clone has its own id and
  project; a wrong secret, pool or cluster is refused; deleting either VM
  leaves the other's disk.
- **Host check, VF2:** on a cluster with no important VMs, the folders on
  NFS, then on hsfs. Register the datastore; create a VM with its own seed;
  place it on each node; live-migrate it; stop the filesystem's server for
  a minute while the VM runs.
- **Host check, VF4:** two glidex clusters on one hyperstor cluster. Export
  by reference, import, start both VMs, write to both, delete the source,
  and check that the import is whole.
