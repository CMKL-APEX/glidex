# Datastores

A **datastore** is a place where disks live. Every disk is on exactly
one. Every host has the built-in datastore `local`: the control plane's
own disk directory on each node. You can register more:

- a **node-local** datastore (driver `dir`): a directory each node has its
  own of, such as a faster SSD. A disk on it lives on one node, and its
  VM runs there;
- an **LVM-thin** datastore (driver `lvm`): a volume group and thin pool
  on each node. A disk on it is a raw logical volume on one node, and
  its VM runs there (see [LVM-thin](#lvm-thin));
- a **shared** datastore (driver `shared-dir`): one filesystem that every
  node mounts, such as NFS or CephFS. A disk on it isn't tied to a node,
  so its VM can run on any node that reaches the datastore, and can be
  placed on another node when it is stopped or its node is lost;
- a **hyperstor** datastore (driver `hyperstor`): a pool of a
  [hyperstor](https://github.com/CMKL-APEX/hyperstor) cluster. A disk on
  it is a hyperstor volume, shared like a disk on a shared filesystem
  (see [Hyperstor](#hyperstor)).

Glidex doesn't mount anything or make volume groups. You mount the
filesystem (or make the volume group) on each node, and Glidex checks
what it finds there. Datastores belong to the cluster
(or to the standalone host): register one once, from any server, and
every node checks it.

Registering, changing and deleting datastores needs the `system-admin`
role. Everyone can see them, and put disks on them unless a
[site policy](#who-may-use-a-datastore) says otherwise.

`local` is listed with the others, marked *built in*. It can't be
changed or deleted (`409 conflict`), and it is the default for new disks
until you [make another the default](#the-default-for-new-disks). Its
disks stay where they always were: nothing moves when you add
datastores.

## Mount it under /srv/glidex

This and the next sections are about directories (`dir` and
`shared-dir`). An LVM-thin datastore needs no mount: see
[LVM-thin](#lvm-thin).

The installer creates `/srv/glidex` (`root:root 0755`) and leaves it in
place on uninstall. The control plane and the VMs may write only there
and in their own directories, so datastores go below it, one directory
each, owned by the `glidex` user. A path elsewhere, or `/srv/glidex`
itself, is refused (`400 invalid_datastore`).

```bash
sudo mkdir /srv/glidex/nfs1
sudo mount -t nfs4 -o hard nfs.example.org:/export/glidex /srv/glidex/nfs1
sudo chown glidex:glidex /srv/glidex/nfs1
```

Add it to `/etc/fstab` so it comes back after a reboot. A mount made
while Glidex runs is seen at once; nothing needs restarting. For a
node-local datastore, create the directory on each node that should have
it:

```bash
sudo install -d -o glidex -g glidex -m 0750 /srv/glidex/fast
```

Glidex never creates the datastore's directory itself. It creates what it
needs inside: `disks/`, and on a shared datastore also `images/` and
`.locks/`. A shared datastore's directory must be **empty** when you
register it (`lost+found` is ignored); Glidex never takes over a
directory with files in it.

For NFS:

- export the directory owned by the `glidex` uid, which must be the same
  number on every node. Root squash is fine: Glidex never writes as root;
- mount it **hard**. With `soft`, a server outage fails the guests' disk
  writes, which can leave a qcow2 disk corrupt;
- keep NFS locking on (no `nolock`, no `local_lock=`). Glidex locks each
  disk file so that two nodes can't run it at once, and that only works
  when the lock reaches the server.

Glidex warns about `soft` and local locks: the datastore stays usable,
but `gxctl datastore show` and the **Datastores** page show the warning
for that node (see [Mount warnings](#mount-warnings)).

> **Note:** a filesystem mounted after the services started is writable
> by them wherever it is mounted, even outside `/srv/glidex`: the
> sandbox only covers what was mounted when they started. Use file
> ownership to decide what `glidex` may write.

## Register it

**Web UI:** **Datastores**, **Add Datastore**: a **Name**, the **Path**
(default `/srv/glidex/<name>`), and **Shared** for a filesystem every
node mounts. You can limit it to some **Nodes** (none ticked: every
node, including nodes that join later), give some nodes **Paths of
their own** (one `node=path` per line), make it the default for new
disks, and turn overcommit off.

**gxctl:**

```bash
gxctl datastore create nfs1 --path /srv/glidex/nfs1 --shared
gxctl datastore create fast --path /srv/glidex/fast --nodes node1,node2
gxctl datastore create fast2 --path /srv/glidex/fast --node-path node3=/srv/glidex/nvme
```

- `--shared`: one filesystem on every node (`shared-dir`); without it,
  each node has its own directory (`dir`).
- `--nodes N,M`: only these nodes have it (names or ids; default: every
  node).
- `--node-path NODE=PATH`: this node mounts it elsewhere (repeatable).
- `--default`: new disks go here unless they name a datastore.
- `--no-overcommit`: refuse a disk that doesn't fit in the free space
  (see [Overcommit and capacity](#overcommit-and-capacity)). By default
  disks are thin files and may promise more than there is.

A name is 1-64 letters, digits, `.`, `_` and `-`, not starting with `.`,
and unique (`local` included). Over the API it is `POST /datastores`
with `name`, `driver` (`DATASTORE_DRIVER_DIR` or
`DATASTORE_DRIVER_SHARED_DIR`; for LVM-thin see
[Register an LVM-thin datastore](#register-an-lvm-thin-datastore)),
`path`, and optionally `node_paths`,
`nodes`, `default_for_disks` and `overcommit`; see the
[REST API](../api/rest.md). In a cluster, datastores can be registered
only once every server runs a release that has them; until then the
request is refused with `409 conflict`.

### VM folders

A VM may be given files by their path on a server: a cloud-init seed, a
kernel, an initramfs or a firmware. Without more, they stay where they are,
are read again at each start, and the VM works only on a node that has
them. Set a datastore as the home of VM folders, and each new VM gets a
folder there, with its own copies:

```bash
gxctl datastore set nfs1 --vm-folders
```

- One datastore is the home. In a cluster it is a `shared-dir` one; on a
  standalone host, a `dir` one will do too.
- The files are copied when the VM is created, from the server that takes
  the request. Changing or deleting the originals afterwards doesn't change
  the VM. A seed is at most 16 MiB, the boot files together 1 GiB.
- The folder is `vms/<vm id>/` in the datastore. It also has `vm.json`, a
  copy of the VM's settings, for you to read if the database is lost.
  Glidex never reads it: editing it changes nothing.
- The VM runs only on nodes that reach the datastore. If it is away when
  the VM starts, the VM waits, with the reason `FolderUnreachable`.
- Deleting the VM deletes the folder. If the datastore is away, the VM stays
  in deletion until it is back. A datastore with folders on it can't be
  deleted.
- VMs made before you set a home have no folder, and setting another home
  moves none.
- In a cluster, folders are made once every node, agents too, runs a
  release that has them. Until then VMs are made without.

`gxctl datastore set nfs1 --no-vm-folders` stops making folders for new VMs.

### Registering at install time

The installer can register datastores too, once:
`--datastore NAME=PATH` (shared), `--local-datastore NAME=PATH`, and
`--datastore-default` (the first of them becomes the default). They are
not saved for later runs. Run interactively without them, it offers each
unregistered mount point directly under `/srv/glidex` as a shared
datastore named after its directory, and asks whether it becomes the
default (suggested answer: no). Unattended runs ask nothing. If
registering fails, the installer prints a warning and goes on; register
the datastore with `gxctl` on a server. See
[Installation](installation.md).

### What "reachable" means

Each node checks every datastore it should have: at start, every
minute, when a datastore is added or changed, and when another node's
view changes. A node reaches it when the directory exists under
`/srv/glidex`, is a directory, and is writable; it also reports the
filesystem's total and free space.

A shared datastore also has a marker file, `.glidex-datastore`, with the
datastore's and the cluster's id. One node writes it into the empty
directory when the datastore is new (the first ready node, by id, and
only while no node reaches the datastore yet), and every other node
must find it. That catches the usual mistake: a node where the NFS
export isn't mounted sees an empty directory on its own disk, and
writing disks there would hide them from every other node. It shows as
unreachable with `NoMarker` instead. The marker also keeps two clusters,
or two datastores, from sharing one directory by mistake
(`ForeignMarker`).

So **mount the filesystem on every node before registering it**. If the
node that writes the marker hadn't mounted it, the marker lands on its
own disk and only that node reaches the datastore ("1 of N"). Then,
while no disk is on it, delete the datastore, remove the marker on that
node, mount, and register it again.

| Reason | Meaning | What to do |
|---|---|---|
| `Missing` | The directory doesn't exist on this node | Create it, or mount the filesystem |
| `NotADirectory` | The path is a file | Fix the path |
| `OutsideRoot` | The path isn't under `/srv/glidex` | Fix the path or the node's own path |
| `ReadOnly` | Glidex can't write there (mounted read-only, or the wrong owner) | Give `glidex` write access |
| `NoMarker` | Shared: no marker, so probably not mounted on this node | Mount it |
| `NotEmpty` | Shared: files but no marker; not claimed, since they aren't Glidex's | Register an empty directory |
| `ForeignMarker` | Shared: another datastore's or another cluster's directory | Use another export or directory |

An LVM-thin datastore has reasons of its own; see
[Node status](#node-status).

```bash
gxctl datastore list          # each datastore, how many nodes reach it, free space
gxctl datastore show nfs1     # each node's path, free space, or why it can't
```

`gxctl datastore list` shows how many nodes reach each datastore
(`NODES OK`, such as `2/3`) and the most free space on one of them. On
the **Datastores** page that is *Nodes reaching it* (`2 of 3`, in amber
when some don't); click a datastore's name for each node's path, status
and free space.

The VMs of a disk on a registered datastore are placed only on nodes
that reach it; other nodes are refused with *datastore … is not
reachable here* (see the VM form's **Placement**).

### Mount warnings

A node that reaches a shared datastore on NFS also looks at the mount's
options, and records a warning for:

- `soft` or `softerr`: *mounted soft: an NFS server outage fails the
  guests' disk writes; mount it hard*;
- node-local locks, `nolock` or `local_lock=` other than `none`: *NFS
  locks are local to this node (…): disk locks don't keep other nodes
  off a disk*. The [volume locks](#volume-locks) then no longer keep two
  nodes' hypervisors off one disk.

The datastore stays reachable. `gxctl datastore show` prints the
warnings under the node; on the **Datastores** page the node shows
*reachable, with warnings*, with the warnings listed. Remount with the
right options; the warning goes at the node's next check.

## Disks on a shared datastore

### Workers

A disk on a shared datastore isn't bound to a node. One node at a time,
its **worker**, does the work on its file (making, resizing, deleting
it): the node of its VM once the VM is placed, otherwise a ready node
that reaches the datastore, chosen again when nodes come and go. The
**Disks** page's *Node* column shows it as `shared · node2`.

### Volume locks

Glidex locks every disk on a shared datastore while a VM runs it or the
worker works on it, with a lock file in the datastore's `.locks/`
directory. A VM whose disk is locked by another node doesn't start
(reason `DiskBusy`: *disk … is in use elsewhere (… is locked)*), and a
disk operation waits until the lock is free. This keeps two nodes from
writing one disk, for example if a node that seemed gone still runs the
VM.

The locks are POSIX record locks on the shared filesystem. Use a
filesystem that enforces them between nodes (NFSv4 does, with locking
on; see [Mount warnings](#mount-warnings)).

<!-- TODO(verify): which filesystems besides NFSv4 were tested for cluster-wide OFD locks (CephFS, vendor NAS). -->

## The default for new disks

New disks go to `local` unless they name a datastore, or another one is
the default. A VM's root disk made along with the VM goes there too.
Keeping `local` (fastest, but its disks tie VMs to their node) or
choosing shared storage (VMs can move, at network-storage speed) is
your call.

```bash
gxctl datastore set nfs1 --default        # takes it from any other
gxctl datastore set nfs1 --no-default     # back to local
```

In the web UI it is **Make default** on the datastore's row (on
`local`'s row to go back). Disks that already exist stay where they are.

## Overcommit and capacity

Disk files and LVM-thin volumes are thin, so by default (overcommit on)
a datastore accepts
disks bigger than its free space, as `local` always has. With overcommit
off, a new disk, or a disk moved in, that doesn't fit in the free space
of the best node (less the disks still being made there) is refused
with `507 insufficient_storage`, with `free_bytes` and `needed_bytes`
in the error's details.

**Web UI:** **Stop overcommit** / **Allow overcommit** on the row.
**gxctl:** `gxctl datastore set fast --no-overcommit` (or
`--overcommit`).

The check happens when a disk is created or moved; files that grow
later can still fill the datastore. Project `disk_gib` quotas count
disks on every datastore together.

## Changing and deleting

```bash
gxctl datastore set fast --nodes node1,node2,node4
gxctl datastore set fast --all-nodes
gxctl datastore set fast --node-path node4=/srv/glidex/ssd
gxctl datastore set nfs1 --no-overcommit
gxctl datastore rm fast
```

You can change the nodes, the nodes' own paths, the default and
overcommit (`PATCH /datastores/{id}`). The name, the path and whether it
is shared can't be changed: register a new datastore and
[move the disks](#moving-a-disk-between-datastores).

Refused, with `409 conflict` and the reason:

- changing a node's path while a running VM there has a disk on the
  datastore open: stop it first;
- taking a node out of `nodes` while a disk on the datastore is bound
  to it;
- deleting a datastore while disks are on it: move or delete them
  first. On the **Datastores** page, **Delete** is disabled meanwhile;
- deleting the images' home: set another home, or none, first
  ([The images' home](#the-images-home));
- deleting an LVM-thin datastore while a node keeps an image's volume
  in it (`gxctl datastore show` lists them as *image volumes*): delete
  those images first, or remove their `gx-i-…` volumes with `lvremove`.
  It can go once each node has looked again, within a minute (see
  [Deleting an LVM-thin datastore](#deleting-an-lvm-thin-datastore)).

Deleting a datastore leaves its directory and files, or its volume group
and pool, alone; clean them up yourself.

### Disks that can't be deleted

Glidex removes a deleted disk's file or volume first, and its record
once that is gone. While the datastore is away the disk stays, marked
**deleting**, and Glidex tries again, at most 5 minutes apart. Its
`Ready` condition (`DeleteFailed`) and its events say why:

```bash
gxctl disk show <disk>
```

Bring the datastore back, and the disk goes by itself. If it never will
come back, give up on the disk, as a `system-admin` with a recent login:

```bash
gxctl disk rm --leave-storage <disk id>
```

This drops the record and leaves the storage. It prints what was left
and where, and the control plane's log keeps it (*gave up on a deleted
disk's storage*). Remove that file or volume by hand if the datastore
does come back: nothing in Glidex names it any more. It is refused for a
disk whose deletion hasn't failed.

A disk bound to a node that is gone for good is dropped with the node's
other records, by `gxctl node purge`.

## Moving VMs and disks

- A stopped VM whose disks are all on shared datastores can be placed on
  another node: **Place on another node** on its page, or
  `gxctl place <vm> --node node2`. To start it there in the same step,
  use **Place and start**, or `gxctl start <vm> --node node2`.
- When a node is gone for good, `gxctl node forget <node> --fenced` marks
  its VMs lost; those on shared datastores can then be placed on a live
  node the same way (**Place on a live node**).
- A disk can be moved to another datastore while no running VM uses it:
  `gxctl disk move <disk> --datastore nfs1`. Moving a node-local disk to
  a shared datastore is how a VM on a node's own disk becomes free to
  move. Moving it straight to another node's own disk isn't possible:
  move it to a shared datastore first, then from there.

See [Images and disks](../user-guide/images-and-disks.md#moving-a-disk)
for moving disks, and [Clusters](clusters.md) for nodes. Nothing moves
by itself; a running VM moves only by live migration
([Clusters](clusters.md)).

### Placing a stopped or lost VM again

A VM stays on the node it was placed on. A **stopped** VM can be placed
again on another node, and so can a **lost** one, whose node was
forgotten (see [A node is gone for good](clusters.md#a-node-is-gone-for-good)).

**Web UI:** the VM's page, **Place on another node** (**Place on a
live node** for a lost VM): pick a ready node, or *Where there is room*.

**gxctl:**

```bash
gxctl place web1 --node node2      # on node2
gxctl place web1                   # wherever the scheduler finds room
```

It prints where the VM went, or *Not placed yet* with the reason it
waits. Over the API: `POST /vms/{id}/place` with an optional `node`.

To place it and start it there in one step:

```bash
gxctl start web1 --node node2
```

The VM must be stopped, and the same rules apply as for `place`. If it
is already on `node2`, this is a plain start. **Web UI:** in the same
dialog, pick a node and **Place and start**. Over the API:
`POST /vms/{id}/start?node=node2`. Naming a node needs the permission
to place VMs (`placeVm`, cluster operators), as `place` does, even when
the VM is already there. If the node has no room, the VM is placed
nowhere and starts when room appears. If a quota refuses the start, the
VM stays placed on the new node, stopped.

What can go with the VM:

- disks on shared datastores (their worker follows the VM);
- a disk on a node-local datastore only if it is already on the target
  node, and never for a lost VM: [move it](#moving-a-disk-between-datastores)
  to a shared datastore first;
- no host-path root disk, no PCI devices, and no networks that exist on
  one node only (use a cluster network).

Anything else is refused with `400 invalid_config`, naming the cause. A
VM that isn't stopped is refused with `400 invalid_state`: stop it
first. On a standalone host there is nowhere else to go
(`400 invalid_config`).

Placing a VM with `--node` pins it to that node, as choosing a node
when creating it does; without `--node` it loses its old pin. Start it
again afterwards. Files the VM kept on its old node stay there: its
runtime directory (console log) and, for QEMU, its UEFI variable store;
on the new node it starts with fresh UEFI variables from its firmware.

Placing VMs needs the `system-admin` role.

### Moving a disk between datastores

A disk moves while no running VM uses it: from `local` to a shared
datastore and back, or onto another node-local datastore, LVM-thin
included. Users with the
`editor` role in its project move it, on the **Disks** page or with
`gxctl disk move`; see
[Moving a disk](../user-guide/images-and-disks.md#moving-a-disk) for the
commands and what is refused.

- One node, the one that has the disk's file and reaches the
  destination, copies it into the destination, checks the copy, and
  only then switches the disk over and removes the old file. If the copy
  fails, the disk stays where it was (event `MoveFailed`).
- An old file that can't be removed stays on the disk's record
  (`left_behind`, shown by `gxctl disk show`) and is tried again until it
  is gone. Meanwhile its datastore can't be deleted, its node can't be
  removed or detached, and the disk can't move back there. On a shared
  datastore, another node takes over when the one that should remove it is
  away. If a node-local one's node has left the cluster, Glidex forgets
  the file and says so (event `OldCopyForgotten`). In a cluster, this
  starts once every node, agents too, runs a release that has it; before,
  a failure is only logged.
- The move is a long operation of kind `move-disk`
  ([`gxctl op`](../reference/gxctl.md#long-operations)), done when the
  disk is on the destination and failed, with the reason, when it isn't.
  Its progress is the bytes the copy on the destination takes so far, of
  the disk's size, recorded every 2 s by the node that copies (a file
  datastore's; an LVM-thin volume is its full size from the start, so a
  move onto one shows no progress). A move that waits more than an hour
  for its image on the destination fails, with the reason (event
  `MoveFailed`). While it runs the disk can't be deleted (`409 conflict`): wait for the
  move to end, or cancel it (`gxctl disk move --cancel <disk>`, or
  `gxctl op cancel <id>`). A cancel stops the
  copy (the `qemu-img` or `cp` it runs is killed), deletes the partial
  copy on the destination, and leaves the disk where it was (event
  `MoveCancelled`); once the copy has been renamed into place, the move
  finishes instead. The node that copies needs feature level 5; a move
  by a node of the release before runs as before, without an operation,
  and can't be cancelled.
- Between two hyperstor datastores that are pools of one hyperstor
  cluster, nothing is copied through glidex: the leader when the move
  starts asks hyperstor to move the volume (`MoveVolume`) and follows
  hyperstor's operation, its progress and its end; a cancel is
  hyperstor's `CancelOperation`, and once hyperstor has switched the
  volume to its new pool the move finishes. The volume keeps its id, and
  hyperstor removes the old pool's data. If that server stops, the move
  waits for it, and on its return it follows hyperstor's operation, not
  a new one. Moves off hyperstor to other kinds of datastore, and
  between two hyperstor clusters, are refused when asked
  (`400 invalid_disk`).
- Onto hyperstor from another kind of datastore, a server makes the
  volume, and the node that has the disk's file copies it there through
  its own `hyperstor-vhost`. That node needn't be a server, and no disk
  data passes through one. It then reads the whole volume back and
  compares it with the file, so expect about twice the disk's data over
  the storage network, and a move that takes longer than the copy alone.
  Every node, agents too, must run a release with these moves. If
  `hyperstor-vhost` or hyperstor goes away, the move waits, copies again
  from the beginning when it is back, and fails after an hour. A volume
  that can't be removed after a failed or cancelled move is named on the
  disk like an old copy, and goes when hyperstor is back; the disk works
  where it is meanwhile.
- Onto or off an LVM-thin datastore, the copy is always full, and raw
  on it (see [Moving disks on and off](#moving-disks-on-and-off)).
- A linked disk that isn't flattened is rebased onto the image's copy
  at the destination; on a shared datastore Glidex makes that copy
  first (see [Images on a shared datastore](#images-on-a-shared-datastore)).
- A destination without overcommit that lacks the space refuses the
  move (`507 insufficient_storage`).
- A disk can't go straight from one node's datastore to another node's
  (for example from `local` on node1 to `local` on node2): move it to a
  shared datastore, then from there.

## LVM-thin

An LVM-thin datastore (driver `lvm`) keeps each disk as a raw thin
logical volume in a volume group and thin pool on each node. It is
node-local: a disk on it lives on one node, and its VM runs there.

Glidex runs as an unprivileged user, so a small root helper,
`glidex-stord`, makes, activates, grows and removes the volumes for it.
stord acts only on the volume groups you allow, and only on Glidex's
own volumes: `gx-d-<disk-id>` for disks and `gx-i-<image-id>` for
images. It never touches physical volumes, other logical volumes, or a
volume group you didn't list. The installer sets it up on every host
(see [Installation](installation.md)); it keeps no state of its own.

### Prepare the volume group

You make the volume group and its thin pool, on each node that should
have the datastore. Give Glidex a volume group of its own:

```bash
sudo apt-get install lvm2 thin-provisioning-tools   # dnf: lvm2 device-mapper-persistent-data
sudo vgcreate vg-glidex /dev/nvme1n1
sudo lvcreate --type thin-pool -l 95%FREE -n pool vg-glidex
```

<!-- TODO(verify): the installer doesn't install lvm2 or the thin-provisioning tools; check the package names on dnf, yum and pacman hosts. -->

Leaving some of the volume group free lets you grow the pool, or its
metadata, later.

### Allow it in glidex-stord

stord allows no volume group by default. List yours in
`/etc/glidex/stord.json`, on each node:

```bash
cargo run -p glidex-install -- --stord-allow-vg vg-glidex
```

The installer adds the group to the file (repeat the flag for more
than one; it is not saved for later runs, but the file keeps the list)
and restarts `glidex-stord`. Or edit the file and restart stord
yourself:

```json
{ "allowed_vgs": ["vg-glidex"] }
```

```bash
sudo systemctl restart glidex-stord
```

A missing file means no volume group. A file stord can't read or parse
stops it from starting (`journalctl -u glidex-stord`); every node then
shows the datastore as `StordUnavailable`. Restarting stord doesn't
disturb running VMs: they keep their devices open.

### Register an LVM-thin datastore

**Web UI:** **Datastores**, **Add Datastore**, *LVM-thin on each node*:
the **Name**, the **Volume group** and the **Thin pool**. In a cluster,
**Volume groups of their own** takes one `node=volume-group` per line
for nodes whose group is named otherwise.

**gxctl:**

```bash
gxctl datastore create thin1 --lvm vg-glidex/pool
gxctl datastore create thin2 --lvm vg-glidex/pool --nodes node1,node2 --node-path node3=vg-nvme
```

- `--lvm VG/POOL`: the volume group and its thin pool, instead of
  `--path`.
- `--node-path NODE=VG`: this node's own volume group (same pool name).
- `--nodes`, `--default` and `--no-overcommit` work as for a directory.

Over the API: `POST /datastores` with `driver`
`DATASTORE_DRIVER_LVM`, `volume_group` and `thin_pool`, and no `path`
(`400 invalid_datastore` otherwise); `node_paths` then maps nodes to
their volume groups. Volume group and pool names are plain LVM names:
letters, digits, `.`, `_`, `-` and `+`, not starting with `-`.

The volume group and the pool can't be changed afterwards; a node's own
volume group can (`gxctl datastore set thin1 --node-path node3=vg-nvme`),
but Glidex doesn't move volumes from the old group.

### Node status

Each node asks its `glidex-stord` about the pool, as it checks a
directory (see [What "reachable" means](#what-reachable-means)). A node
that reaches it reports the pool's size and free space; `gxctl datastore
show` prints its path as `vg-glidex/pool`.

| Reason | Meaning | What to do |
|---|---|---|
| `StordUnavailable` | `glidex-stord` isn't running on this node, or doesn't answer | `systemctl status glidex-stord`; it isn't installed with `--no-services` |
| `NotAllowed` | The volume group isn't in `/etc/glidex/stord.json` | [Allow it](#allow-it-in-glidex-stord) |
| `NoVolumeGroup` | No volume group of that name on this node, or the LVM tools failed (the message says which) | Create it, fix the node's own volume group, or install `lvm2` |
| `NoThinPool` | The volume group has no thin pool of that name | Create the pool, or fix the name |

It also warns, while the datastore stays usable, when the pool's data
or its metadata is 80% full (see [Thin pool space](#thin-pool-space)).

### What is different from a directory

- **Raw only.** Every disk is a raw volume; asking for qcow2 is refused
  (`400 invalid_disk`).
- **Linked disks are thin snapshots.** The first linked disk from an
  image on a node makes that node's image volume, `gx-i-<image-id>`,
  from the verified image, and seals it read-only. Each linked disk is
  a thin snapshot of it: quick to make, and it takes pool space only
  for what the guest changes. A full disk is a converted copy.
- **Image volumes stay with their image.** A node keeps an image's
  volume until the image is deleted, even when no linked disk uses it
  any more. Deleting the image removes its volumes on every node.
- **Disks grow but never shrink** (`400 invalid_disk`). Growing a disk
  made from an image extends its root partition as usual.
- **Device access per VM.** Before a VM starts, stord lets that VM's
  unit open exactly its own volumes; deleting the VM takes that away.
- **No volume lock of Glidex's own.** The volumes are on one node, and
  the hypervisors' own locks refuse a second instance of a disk.

### Moving disks on and off

A disk moves onto or off an LVM-thin datastore like any other (see
[Moving a disk between datastores](#moving-a-disk-between-datastores)),
always as a full, standalone copy: a raw volume has no backing file.
A disk moved onto it becomes raw. A disk moved off it to a directory
stays raw, as a raw file.

Volumes are on one node, so the usual rules hold: a disk can't go
straight from one node's volume group to another node's; move it
through a shared datastore. A VM with a disk on an LVM-thin datastore
can be placed again only on the node that has the volume.

### Metering

`disk.stored` for a volume is the pool space it holds, not its size.
For a file it is still the file's allocated size. For a linked volume
it is what LVM reports as mapped, which includes the blocks it still
shares with its image volume, so the linked disks of one image together
can count more than the pool holds.

### Thin pool space

Volumes are thin, so the pool, like a directory with overcommit on, can
promise more than it has. With overcommit off, a new or moved disk that
doesn't fit in the pool's free space is refused
(`507 insufficient_storage`). Either way, keep an eye on it:

- when the pool's data or metadata is 80% full, the node shows a
  warning (*reachable, with warnings* on the **Datastores** page,
  `warning:` under the node in `gxctl datastore show`);
- **a full thin pool stops every guest on it at its next write.** Grow
  the pool before that, from free space in the volume group:

  ```bash
  sudo lvextend -L +100G vg-glidex/pool                  # data
  sudo lvextend --poolmetadatasize +1G vg-glidex/pool    # metadata
  ```

  LVM can also grow it by itself (`thin_pool_autoextend_threshold` in
  `lvm.conf`), as long as the volume group has room.

### Deleting an LVM-thin datastore

Besides the disks, its image volumes keep an LVM-thin datastore: the
delete is refused (`409 conflict`, naming the images and nodes) while
any node keeps one. `gxctl datastore show` lists them under each node
as *image volumes* (image ids). Delete those images, or remove the
volumes on the node:

```bash
sudo lvremove vg-glidex/gx-i-<image-id>
```

The delete goes through once each node has looked again, within a
minute. The volume group, the pool and anything else in them stay.

## Hyperstor

A hyperstor datastore (driver `hyperstor`) keeps each disk as a volume
of a hyperstor cluster's pool, replicated across that cluster's nodes.
It is shared: a disk on it isn't tied to a node, and its VM can run on
any node that runs `hyperstor-vhost`, hyperstor's vhost-user-blk
service. The VM's hypervisor opens the volume through that service's
socket, as a disk with 512-byte sectors.

Glidex manages the volumes (create, clone, grow, delete) through the
cluster's API, as a management identity of its own. A hyperstor volume
is held by one node at a time: the node whose VM uses it holds its
lease, and another node can't attach it meanwhile.

A hold can outlive its VM there: the VM's node crashed, or a detach
failed. Each node lets go, within a minute, of the volumes it holds for
VMs placed on another node. It keeps the holds of VMs placed nowhere or
not known to it, and lets go of nothing while its control plane is
starting, so a restart doesn't take the disks of the VMs running there.
And a VM starting on a node takes its disks from
another node's `hyperstor-vhost` that still holds them, which cuts off
only those volumes there; the node's other VMs carry on. It takes them
from its own node's `hyperstor-vhost` too when that service no longer
has them attached: a hold left from before the host rebooted or the
service restarted. A disk that a
Glidex disk operation holds (`hsctl`, on a server) is waited for:
the VM shows `DiskBusy` until it ends. This needs hyperstor with
per-volume fencing on every node; with an older `hyperstor-vhost`, a
held disk is waited for as before.

### Prepare the nodes

On each node that should run VMs from hyperstor disks:

- run hyperstor's `hyperstor-vhost` for the cluster's map service, with
  its default directory (`/run/hyperstor/vhost`), letting the `glidex`
  user use its control socket and giving its disks' sockets the
  `glidex` group, so that the hypervisors may open them. hyperstor's
  installer does this:
  - on a host that already runs a hyperstor role:
    `hyperstor-install install --vhost --vhost-user glidex`. It uses the
    certificate that host already has.
  - on a host that only runs VMs, join the hyperstor cluster with a
    single-use **host token**, which gives the host its own certificate
    (see [Host tokens](#host-tokens) below):

    ```bash
    gxctl datastore host-token hs1 --node node-a > host.token
    # then on node-a, with host.token copied there (mode 0600):
    sudo hyperstor-install install --role vhost --join 192.0.2.21:8850 --token-file host.token --vhost-user glidex
    ```

    The older form, `hyperstor-install install --role vhost --map
    ADDR[,ADDR...] --vhost-user glidex`, leaves the host without a
    certificate. It works while the cluster's data path doesn't ask for
    one, and stops working once a hyperstor administrator sets the
    cluster's data-path TLS mode to `require`;
- install `hsctl`: Glidex writes images into volumes and edits
  their partitions with it, and reads a disk's partition table with it
  for `gxctl disk show` and the disk's details in the web UI.

Servers also need to reach the cluster's API (port 8850 by default):
they do the volume operations, because only they hold Glidex's
identity.

### Host tokens

`gxctl datastore host-token DATASTORE --node NODE [--ttl SECONDS]` asks
the datastore's hyperstor cluster, as Glidex's identity, for a `host`
token named after the node's host name:

- the token alone goes to standard output, so `> host.token` keeps it;
  the node, its host name and the command to run on it go to standard
  error;
- it is shown once and kept nowhere: neither Glidex nor hyperstor can
  show it again;
- it is valid for an hour by default (`--ttl`, at most a week), and for
  one join;
- it is named after the host name the node reports, which must be the
  name `hyperstor-install` sees on that host. A node running an older
  Glidex release hasn't reported one yet: upgrade it first.

Only administrators can ask, with a recent login, as for join tokens
(`createHyperstorHostToken`).

A node whose `hyperstor-vhost` runs without a certificate shows a
warning on the datastore (Datastores page, `gxctl datastore show`), with
this command. A host that runs another hyperstor role presents that
role's certificate and isn't flagged. An older `hyperstor-vhost` doesn't
say which it has, and isn't flagged either.

If Glidex's identity is bound to realms (the usual set-up when
hyperstor tenants are linked to Glidex), a hyperstor administrator must
first allow it to make host tokens. The refusal Glidex shows names the
command (`hsctl realm client-tokens --client <name> --role host`,
where `<name>` is the name Glidex enrolled with). Without that, make the
token on a map service host instead: `hsctl token create --role
host --name <the node's host name>`.

### Register a hyperstor datastore

Make a single-use management token on the hyperstor cluster, and give
it to Glidex in a file:

```bash
hsctl token create --role mgmt --name glidex > glidex.token
gxctl datastore create hs1 --hyperstor 192.0.2.21:8850,192.0.2.22:8850 --pool 1 --token-file glidex.token
```

- `--hyperstor API,...`: the cluster API's addresses, tried in turn.
- `--pool N`: the hyperstor pool for the disks (`hsctl pools`).
- `--token-file F`: the token. Glidex enrolls with it once, from the
  server that takes the request: it makes a key, gets a certificate for
  the identity the token names, and keeps the key sealed with the
  cluster's secrets key. The token is used up and isn't kept.
- `--mgmt-url URL`, optional: the cluster's management UI,
  `https://host[:port]`. The datastore links to it as *Manage cluster*
  (in `gxctl datastore show` and on the **Datastores** page); without
  it, the page links to the address the cluster gave when one of your
  tenants opted in to it, if any. Change it with
  `gxctl datastore set hs1 --mgmt-url URL` (`""` removes it).
- `--nodes`, `--default` and `--no-overcommit` work as for a directory.
  With `--no-overcommit`, a disk larger than the pool's free space is
  refused (`507 insufficient_storage`).

While the pool is **full** (past hyperstor's full ratio), new disks on
the datastore are refused with `507 insufficient_storage`, overcommit
or not, and `gxctl datastore show` says so on each server's line. A
disk whose creation hyperstor refuses for it waits (`DatastoreFull`)
and is tried again each minute, so freeing space (purging hyperstor's
trash, adding a device) lets it finish. Disks already there keep
working. A nearly full pool is a warning only.

**Web UI:** **Datastores**, **Add Datastore**, *hyperstor cluster*: the
**Name**, the **Cluster API** addresses, the **Pool**, the **Token**,
and optionally the **Management UI**.

Over the API: `POST /datastores` with `driver`
`DATASTORE_DRIVER_HYPERSTOR`, `hyperstor_api`, `hyperstor_pool` and
`hyperstor_token` (and optionally `hyperstor_mgmt_url`), and no `path`. `gxctl datastore show` prints the
identity and when its certificate expires; the leader renews it when a
third of its life is left.

### When hyperstor's members move

Glidex keeps the datastore's addresses current itself. Every 15 minutes,
and after renewing the certificate, the leader reads the cluster's
member list, and records the voters' cluster API addresses (the
leader's first) and their map service addresses. `gxctl datastore show`
prints them, and when they were last checked with the members. So after
`hsctl member add` or `member remove`, the datastore follows
within 15 minutes, as long as one of the addresses it has still answers.
Members that have never led the cluster record no API address; the
datastore then keeps the API addresses it has.

If none of its addresses answers any more (every member it knew has
moved), give it the new ones:

```bash
gxctl datastore set hs1 --hyperstor 198.51.100.14:8850,192.0.2.12:8850
```

Each address must answer as the datastore's own cluster, checked against
the cluster's root and id that Glidex enrolled with; another cluster's
API is refused. The map service's addresses are then read from the
member list. Run it on a server: the servers hold the datastore's
identity. Over the API: `PATCH /datastores/{id}` with `hyperstor_api`.

### Node status

Each node reports whether its `hyperstor-vhost` answers
(`VhostUnavailable` otherwise), and each server whether the cluster's
API answers with Glidex's identity (`ApiUnavailable`).

Free and total space are the pool's, as hyperstor reports them: usable
space, after its copies or erasure coding. Servers read them from the
cluster's API; other nodes report none (`0` in `gxctl datastore show`,
`—` on the **Datastores** page), and so does a server whose hyperstor
doesn't report space yet (a hyperstor too old to report it, or while one of the
pool's devices is yet to report). `gxctl datastore list` and the
**Datastores** page show the most any node reports. Pools of one hyperstor cluster that share devices each
count the same free space.

### What is different from a directory

- **Disks are raw.** A request for qcow2 is refused; a linked disk is a
  hyperstor clone of the image's volume, made at once.
- **Images** are written into one volume per image and datastore, the
  first time a linked disk needs it, and kept as its snapshot `golden`.
- **Disks grow, and never shrink.** Growing and the root partition's
  extension work as for a file; the partition is edited through
  `hsctl`, not a block device.
- **Moves** between two pools of one hyperstor cluster are hyperstor's
  own (`MoveVolume`): a server (the leader when the move starts) asks
  it and follows hyperstor's operation, and the volume keeps its id.
  Glidex's hyperstor identity must reach the destination pool (its
  tenant's realm). A move onto a hyperstor datastore from another kind is
  copied by the node with the disk (see
  [Moving a disk between datastores](#moving-a-disk-between-datastores)).
  Moves off it to another kind, and between hyperstor clusters, are
  refused when asked (`400 invalid_disk`).
- **Placing a lost VM again** (`--fenced`) takes its disks' leases from
  the forgotten node at its next start. Otherwise a VM takes only holds
  that another node's `hyperstor-vhost` left behind (see above); a hold
  of a disk operation is waited for.
- **Metering** reports the disks' size, not the space they use.
- **Projects.** Each disk's volume names its glidex project, and
  hyperstor puts it in the project linked to it. A project is linked
  once its tenant is admitted to the hyperstor cluster and the
  directory's feed brings the project there, within a minute or so of its
  creation. Trusting the hyperstor cluster for the whole directory with
  automatic opt-in admits every tenant ([clusters](clusters.md#trusting-a-storage-cluster-for-the-whole-directory)). Until a
  disk's project is linked, the disk stays pending and says why, and is
  made once it is. Image volumes name no project and live in hyperstor's
  `default`, so glidex's identity there must be bound to `default` too.

### Deleting

A deleted disk's volume goes to hyperstor's trash, where hyperstor's
operators can bring it back until its grace period ends. Hyperstor counts
it as its project's storage meanwhile, so the project can't be deleted
until then. A project's `owner` can skip the trash when deleting
(`gxctl disk rm --purge`, `gxctl delete <vm> --purge-disks`): the disk
goes once its volume is purged too. A volume left
by a disk or image that failed to be made holds no one's data: Glidex
deletes it for good (purging it from the trash), so that a retry can
make it again. A clone there
still needs its image's volume. When the image is deleted, glidex first
purges from the trash the clones of the linked disks made from it, so
those deleted disks can no longer be restored, and then deletes the
volume. A linked disk made and deleted between two of the leader's
rounds (a few seconds) isn't recorded: its clone keeps the volume until
hyperstor's grace period ends, and the leader then removes the volume
within a minute. Deleting the datastore removes Glidex's sealed key; it
needs no disks on it, and leaves the identity's certificate to expire
(revoke it with `hsctl cert revoke`).

## Images on a shared datastore

A linked disk (a thin overlay on an image) on a shared datastore needs
the image on that datastore too. Glidex copies it there by itself, as
`images/<image-id>.qcow2` next to `disks/`, the first time a linked disk
needs it, and checks it against the image's checksum; the disk waits
meanwhile (*image … has not been copied into datastore … yet*). Full
copies, and disks on node-local datastores, use the node's own copy of
the image.

The **Images** page lists these copies apart from the node copies (*in
1 shared datastore*). They have no **Remove** button: they go when the
image is deleted, which isn't possible while a linked disk uses it, or,
for the images' home, when the home is cleared or moved.

### The images' home

A cluster can name one shared datastore, `shared-dir` or `hyperstor`,
as the images' **home**: where every ready image keeps a copy that the
nodes fill their own copies from. Set it on the **Cluster** page's
*Images' home* card, or:

```bash
gxctl cluster images --home nfs1     # by name or id
gxctl cluster images                 # show it
gxctl cluster images --no-home       # clear it
```

The call is `PUT /cluster/settings/images` and needs `image-admin` (or
`system-admin`). It's refused, with `400`, on a host without a cluster
and for a node-local or LVM-thin datastore. The home datastore can't be
deleted until another home, or none, is set.

Once a home is set, every ready image gets a copy there, made by a node
that has the image and reaches the datastore, each file checked against
its checksum: a disk image at `images/<image-id>.qcow2` like a linked
disk's, a firmware image as `images/<image-id>.fd` (with its
variable-store template, `<image-id>.vars.fd`), a kernel image as
`images/<image-id>.kernel` (with its initramfs, `<image-id>.initrd`).
Images that were ready before the home was set get theirs too, at most
`GLIDEX_MAX_DOWNLOADS` at a time per node. The **Images** page marks
it *(home)*. It goes only with the image. Setting another home makes the
copies there; the old home's copies go once no linked disk on that
datastore uses them.

Once an image's home copy is ready:

- **Nodes fill their copies from it.** A node that needs an image, or
  is asked to keep a copy, reads it from the home when it reaches the
  datastore, and checks it against the image's checksum. A node that
  doesn't reach the home gets it from a node that does.
- **Node copies nothing needs go.** The copy of the server that
  downloaded or staged the image, and any other node's copy that no disk
  or VM there uses and that isn't kept with **Copy to node**, is
  removed, so the image is stored once. The image stays ready.
- **Other shared datastores' copies** (for linked disks) are made from
  it too.

If the home moves after node copies have gone, the new home's copy is
made from the old one, and the old one goes once the new one is ready.
With the home cleared, a former home's copy stays while it holds the
only copy of an image.

#### A hyperstor home

With a `hyperstor` home, an image's home copy is its **image volume**,
raw, with its `golden` snapshot: the volume that linked disks on that
datastore are cloned from, so they need no other copy. The leader makes
it from a checked copy of the image and records the sha256 of the raw
content. A volume that was already there, made for a linked disk, is
read back and must hold the image.

A node that needs the image reads the volume with `hsctl read-volume`,
checks it against that sha256 and converts it to qcow2. Its copy is not
the image's original bytes, so it never serves another node: a node
that doesn't reach the datastore gets the image from a node holding the
original bytes, or from a `shared-dir` copy.

Because the volume isn't the image's original bytes, one server keeps
its copy of them when the others go: the image is stored as its volume
plus that one copy. When the home is cleared or moved, the volume goes
once that copy is there, and the image is kept as it was before the
home was set, on that server.

Deleting a linked disk on a hyperstor datastore puts its clone in
hyperstor's trash, where it can be restored, and the clone still needs
the image volume. When the volume is to go (the home cleared or moved,
or the image deleted), glidex first purges from the trash the clones of
the linked disks made from it, then deletes the volume. Until then,
those deleted disks can be restored.

An image's copies (the Images page, or `copies` in `GET /images/{id}`)
show which is which: the volume's entry carries its `raw_sha256`, and
a node's copy converted from it is marked *converted* (`derived`).

A `hyperstor` home holds disk images only. Firmware and kernel images
get no home copy there: nodes keep their copies of them, and get them
from each other, as without a home.

### Idle copies

A node's copy of an image that nothing on the node has needed for
**7 days** (a VM booting it, a disk using it, or **Copy to node**) is
let go, but only while the image is kept elsewhere: in a `shared-dir`
home, or on another node as the original bytes. The last copy always
stays. The days are a cluster setting, 1 to 3650:

```bash
gxctl cluster images --cache-idle-days 14
```

or **Idle copies go after** on the Cluster page's *Images' home* card
(`cache_idle_days` in `PUT /cluster/settings/images`). Each node counts
the days itself, from when its copy was last needed, and starts again
when it restarts; the leader then lets the copy go. A copy needed again
before it goes is kept. An image's copies (the Images page, or `copies`
in `GET /images/{id}`) mark such a copy *idle* (`idle`): one still
listed is the last copy of the image, or is about to go.

## Who may use a datastore

Every user who can create disks in a project can put them on any
datastore. To keep one for some tenants, add a
[site policy](access-control.md#site-policies) that forbids
`useDatastore` on it:

```cedar
@id("site.fast-for-research")
forbid (principal, action == Glidex::Action::"useDatastore", resource == Glidex::Datastore::"<datastore-id>")
unless { principal in Glidex::Tenant::"<tenant-id>" };
```

`gxctl datastore show <name>` prints the datastore's id. The check
applies when a disk is created on the datastore (including a VM's root
disk on the default datastore) and when a disk is moved to it.

## Limits

- A running VM moves only by live migration, and only when you ask
  ([Placement](clusters.md#placement)): on Cloud Hypervisor, with its
  disks on hyperstor and no PCI devices. Others move while stopped.
- A node that leaves the cluster with its VMs
  ([detach](clusters.md#detach-a-node-with-its-vms)) can't take its disks
  on node-local datastores other than `local` along: move them to
  `local` first.
- A node that leaves the cluster drops out of each datastore's status
  within a minute; a node that is only down keeps its last status.
- Existing data can't be registered as a datastore: Glidex doesn't take
  over a directory that already has files in it.
- Block storage is node-local LVM-thin or a hyperstor pool: no shared
  LVM, no Ceph RBD, no CSI plugins, no disk snapshots, and no
  per-datastore quotas yet.
- Disks don't move off hyperstor to another kind of datastore yet, nor
  between two hyperstor clusters.
- A VM's root disk made along with the VM always goes to the default
  datastore. To put it elsewhere, create the disk first
  (`gxctl disk create … --datastore`) and boot the VM from it.
