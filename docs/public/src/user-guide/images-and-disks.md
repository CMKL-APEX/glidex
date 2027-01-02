# Images and disks

- An **image** is a read-only base: a distro cloud image that VMs'
  disks are made from, or the UEFI **firmware** VMs boot through. The
  cluster's images are a library shared by every project; a project can
  also have [images of its own](#project-images).
- A **disk** is a writable volume in a project: a VM's root disk or an
  extra data disk. A disk can start blank or as a copy of an image.

Pulling and deleting the library's images needs the host-wide
`image-admin` role; everyone can see and use the library. A project's
own images are its editors' to upload, share and delete. Creating, resizing and deleting
disks needs the `editor` role in the disk's project.

## The catalog

Glidex has a built-in catalog of distro cloud images. Each entry points
at the vendor's current build, and every download is checked against
the checksum the vendor publishes next to it.

| Key | Image |
|-----|-------|
| `ubuntu-26.04` | Ubuntu 26.04 LTS |
| `ubuntu-24.04` | Ubuntu 24.04 LTS |
| `ubuntu-22.04` | Ubuntu 22.04 LTS |
| `debian-13` | Debian 13 |
| `debian-12` | Debian 12 |
| `fedora-cloud` | Fedora Cloud Base, latest release |
| `alma-9` | AlmaLinux 9 |

Each is available for x86_64 and aarch64; Glidex fetches the one for the
host.

**Web UI:** **Images**, *Cloud image catalog*. Downloaded entries say
so.

**gxctl:**

```bash
gxctl image catalog
```

## Pulling an image

**Web UI:** **Images**, then **Pull** on a catalog entry. The image
appears under *Cloud images* and shows its download progress, then
**Ready**. Above the tables, each pull shows its phase, a bar of the
bytes received, and **Cancel pull (deletes the image)**.

**gxctl:**

```bash
gxctl image pull ubuntu-24.04
```

It follows the pull's [long operation](../reference/gxctl.md#long-operations)
to its end, a line per change, with the bytes received:

```text
Pulling ubuntu-24.04 as ubuntu-24.04 (operation 0123456789abcdef)
  downloading ubuntu-24.04
  downloading ubuntu-24.04 (1.2 GiB of 4.0 GiB)
  verifying ubuntu-24.04 (4.0 GiB of 4.0 GiB)
  ubuntu-24.04 is ready; extracting its kernel ubuntu-24.04-kernel (4.0 GiB of 4.0 GiB)
Ready: ubuntu-24.04
  ubuntu-24.04 is ready, with its kernel ubuntu-24.04-kernel
```

It exits non-zero if the pull fails or is cancelled; `--no-wait` returns
at once (follow it later with `gxctl op watch <id>`), and Ctrl-C stops
following, not the download. A catalog pull ends once its kernel has
been extracted too; a kernel that couldn't be leaves the image ready,
and the last line says why. Pulling the same catalog image again while
it downloads answers the download in flight and its operation. In a
cluster, a change of leader restarts a download from zero: the count
goes back, and the line says `restarted on a new leader`. `--name <name>` names the image (default: the catalog key, or
the file name for a URL); names are 1-64 characters of letters, digits, `.`, `_` and
`-`.

### From a URL

Any qcow2 or raw image reachable over HTTPS can be pulled too:

```bash
gxctl image pull https://images.example.org/my-image.qcow2 --name my-image --sha256 <sha256>
```

**Web UI:** **Images**, **Download from URL**: *Type* **Cloud image
(qcow2 or raw)**, the **Image URL (https)**, the **sha256** and an
optional **Name**.

Give the sha256 whenever you can: without it the image is stored but
listed as *unverified*. URLs must be `https://` and, unless the operator
allows it, on a public address. A downloaded qcow2 that names a backing
file or an external data file is refused, because those name paths on
the host: flatten it first (`qemu-img convert -O qcow2 in.qcow2
out.qcow2`).

### Listing, retrying and deleting

```bash
gxctl image list
gxctl image retry my-image     # download a failed image again
gxctl image rm my-image
```

`image list` shows each image's state (`downloading 40%`, `verifying`,
`ready`, `failed: <reason>`, `missing`), size and source. In the web UI
the image tables have **Retry** for a failed download, **Cancel** for
one in progress and **Delete**.

A retry is a new long operation, which `image retry` follows as `image
pull` does. Cancelling a pull is deleting its image, with what it has
downloaded: `gxctl image rm`, **Cancel** or **Cancel pull (deletes the
image)** in the web UI, or `gxctl op cancel <operation>` all do it, and
the operation ends cancelled. A VM that would boot a kernel or firmware
image still downloading is refused (`409 conflict`, naming the pull's
operation in `details.operation`).

An image can't be deleted while a disk is being made from it or a
linked disk still uses it as its base (see [Clone modes](#clone-modes)).

In a cluster, a server downloads and checks the image, and nodes copy
it from there when they need it. When pulling in the web UI you can pick
**Copy to nodes** to have copies ready sooner; the **Images** page shows
each node's copy and can copy an image to another node or let a copy go.

Linked disks on a [shared datastore](#where-a-disk-lives) use a copy of the
image kept in that datastore. The **Images** page lists these copies
apart from the node copies (*in 1 shared datastore*); they go when the
image is deleted.

## Project images

Besides the cluster's library, a project can have images of its own,
which its editors upload. A project image is seen and used only in its
project, unless it is shared:

- In a request, a bare name means a cluster image or your project's own
  image. A project image can't take a cluster image's name, so a bare
  name never means two images. Calls on one image (`GET`, `DELETE`,
  `PATCH /images/{name}`, its events, retry and copies) take the project
  as `?project=<project>` (in the body for `PATCH` and `publish`);
  gxctl sends the one `-p` names.
- Name an image another project shares with yours as
  `<project>/<name>`, or by its id.
- A project's editors share its image with other projects of the same
  tenant: **Share…** on its row in **Images**, or `PATCH /images/{id}`
  with `{"shared_with": ["<project>"]}`, which replaces the list. Stopping a share keeps the VMs and disks already
  made from the image working.
- `GET /images?project=<project>` lists the images shared with that
  project, with the cluster's and your own.
- A project's editors can delete its images; an image a disk still uses
  can't be deleted, as with any image.
- An image admin who can read a project image can **publish** it as a
  cluster image that every project may use: **Publish…** on its row,
  `gxctl image publish <image> --name <name>`, or
  `POST /images/{id}/publish` with `{"name": "<name>"}`. The cluster
  image is a new image with the same bytes (the files are linked, not
  copied) and its own name, one no image has, the project image's
  included. The project image stays as it was; deleting either leaves
  the other.

### Uploading a disk image

**Web UI:** **Images**, **Upload image**: the *Type* (a disk image, or a
kernel with an optional initramfs and command line), the **Project**,
the file, and optionally a **Name** (the file's by default) and the
**sha256** to check it against. The page sends the file in ranges and
shows the progress, and the image is listed under its project once it is
checked. **Stop**, or closing the page, leaves the upload open:
**Resume upload…** on its row takes the same file again and sends only
what is missing; **Cancel** deletes it. The button is shown to those
who may add images to at least one project.

With gxctl:

```bash
gxctl image upload ./my-image.qcow2 --project lab        # name: my-image.qcow2
gxctl image upload ./vmlinuz --kernel --initrd ./initrd.img --cmdline "console=ttyS0" --name my-kernel
gxctl image share my-image.qcow2 web                     # share with project web
```

`gxctl image upload` computes the file's sha256, sends it in ranges and
finishes the upload; if it is interrupted, run it again with
`--resume <upload id>` (printed when it starts) to send only what's
missing.

Over the API, in three steps:

1. **Start** with the image's name, size and, best, its sha256:

   ```bash
   api -X POST https://host.example.org:8841/projects/lab/images/uploads \
     -d '{"name": "my-image", "size_bytes": 2361393152, "sha256": "<sha256>"}'
   ```

   The answer is the image, `Uploading`, and `max_range_bytes` (16 MiB).
   The upload counts against the project's `image_gib` quota (50 GiB by
   default) from now on. The name can't be a cluster image's.
2. **Send the bytes** in ranges, in any order, each at most
   `max_range_bytes`, with `Content-Range`:

   ```bash
   curl … -X PUT --data-binary @part-0 \
     -H 'Content-Range: bytes 0-16777215/2361393152' \
     https://host.example.org:8841/images/uploads/<id>
   ```

   A range sent again is written again, so an interrupted upload goes on
   where it stopped: `GET /images/uploads/<id>` says which ranges came.
3. **Finish**: `POST /images/uploads/<id>/finish`. glidex computes the
   sha256 over the whole file and compares it with the one you gave,
   then checks the image as it checks downloads (qcow2 or raw; no backing
   or data file, not encrypted, within `GLIDEX_MAX_IMAGE_SIZE`) and
   converts a raw one to qcow2. The image is `ready`, or `failed` with
   the reason. While bytes are missing, finishing answers `409` and the
   upload stays open.

An upload not finished within 24 hours is deleted with its image; delete
the image (`DELETE /images/<id>`) to cancel one sooner.

A **kernel image** is uploaded the same way, with `"kind":
"IMAGE_KIND_KERNEL"`: `size_bytes` and `sha256` are the kernel's,
`initrd_size_bytes` and `initrd_sha256` its initramfs's, and `cmdline`
its default command line. Send the kernel's bytes, then the initramfs's,
as one upload (the initramfs starts at byte `size_bytes`). Finishing
checks each against its digest and the kernel's header against the
image's architecture, as for a pulled kernel. Firmware can't be
uploaded: an operator pulls it.

## Firmware images

VMs that boot a cloud image start through UEFI firmware built for their
hypervisor. Firmware is managed like the other images:

| Key | Firmware | Hypervisor |
|-----|----------|------------|
| `cloudhv-edk2` | Cloud Hypervisor's EDK2 build (pinned) | Cloud Hypervisor, Pylon |
| `ovmf` | OVMF from the host's package | QEMU |
| `ovmf-debian` | OVMF from a pinned Debian package | QEMU |

The control plane imports `cloudhv-edk2` (from the installer's copy)
and the host's OVMF by itself, once, at its first start. If they are
missing, add them:

**Web UI:** **Images**, *Firmware catalog*: **Pull** (or **Import** for
the host's OVMF). Firmware you have appears under *Firmware*.

**gxctl:**

```bash
gxctl image pull --firmware cloudhv-edk2
gxctl image pull --firmware ovmf
```

`gxctl image catalog` lists the firmware catalog after the cloud images,
with a hint when a host package is missing.

Other firmware builds can be pulled by URL: in **Download from URL**
choose **UEFI firmware (.fd)** and **For hypervisor**; or

```bash
gxctl image pull https://fw.example.org/OVMF_CODE.fd --firmware-for qemu \
  --sha256 <sha256> --vars-url https://fw.example.org/OVMF_VARS.fd --vars-sha256 <sha256>
```

`--vars-url` is the variable store that goes with a split OVMF build;
each VM gets its own copy of it.

A new VM uses the newest firmware image for its hypervisor unless you
pick another when creating it (see [Virtual machines](vms.md)).

## Kernel images

A VM can also boot a kernel directly, without firmware: a *kernel image*
is a kernel, an optional initramfs and the kernel command line VMs get
by default.

**From a cloud image.** Pulling a catalog image also takes the kernel
out of it: a second image, `<image>-kernel`, appears and becomes ready
a few seconds after the image (state *extracting* meanwhile). It is the
kernel the image's own bootloader would boot, with its initramfs and
command line (`root=…`, then `console=ttyS0`). To skip it, pull with
`"with_kernel": false`; to take the kernel of any other disk image,
including one pulled from a URL:

```bash
curl … -X POST /images -d '{"kernel_from": "my-image"}'
```

or **Extract kernel** on the image under **Images**, or `gxctl image
extract-kernel my-image`. `gxctl image pull <key> --no-kernel` skips it.

glidex reads the image inside a small, network-less VM it builds from
pinned Debian packages the first time (a 35 MB download), never on the
host. Hosts that can't download it can turn this off with
`GLIDEX_KERNEL_EXTRACTION=off`.

**From a URL**:

```bash
curl … -X POST /images -d '{
  "url": "https://example.org/vmlinuz-6.8.0-147-generic", "sha256": "<sha256>",
  "kind": "IMAGE_KIND_KERNEL",
  "initrd_url": "https://example.org/initrd.img-6.8.0-147-generic", "initrd_sha256": "<sha256>",
  "cmdline": "root=LABEL=cloudimg-rootfs ro console=ttyS0"
}'
```

or, for an administrator, from files on the host (`"kernel_path"`,
`"initrd_path"`, `"cmdline"`). Kernel images appear under **Images**,
*Kernels*, with their release; `gxctl image list` shows them as
`kernel <release>`. Like firmware, a kernel image can't be deleted while
a VM boots it or keeps it to go back to (`409 conflict`, naming the VMs).

Use the kernel the cloud image was built with: the guest loads the
kernel's modules from its own disk. Extraction does that for you; for a
URL, Ubuntu publishes each build's kernel and initramfs next to the
image, in `unpacked/`.

Extraction runs on a host of the image's architecture (x86_64, or
aarch64 with Cloud Hypervisor); in a cluster, a server of another
architecture hands it to a ready node of the image's architecture. An
aarch64 kernel gets
`console=ttyAMA0` instead of `console=ttyS0`; a failed extraction fails only
the kernel image (**Retry**, or `gxctl image retry`). See
[Kernel boot](kernel-boot.md) to boot VMs from kernel images and to
follow the guest's kernel.

## Disks

### Creating a disk

Creating a VM from an image already makes its root disk (see
[Virtual machines](vms.md)). Create disks yourself for data, or to keep
a root disk independent of any one VM.

**Web UI:** **Disks**, **Create Disk**:

- **Name**: 1-64 characters of letters, digits, `.`, `_` and `-`.
  Disk names are unique.
- **Contents**: **Blank disk**, or an image.
- **Size (GiB)**: required for a blank disk. From an image it defaults
  to the image's size or 10 GiB, whichever is larger, and can't be
  smaller than the image.
- **Format**: `qcow2` (default) or `raw`. On a block datastore
  ([LVM-thin](#disks-on-an-lvm-thin-datastore) or
  [hyperstor](#disks-on-a-hyperstor-datastore)) the form shows
  *raw (block volume)* instead: such disks are always raw.
- **Clone** (from an image): **Linked** or **Full copy**. A raw disk on
  any other datastore can only be a full copy.
- **Datastore**: where the disk lives, shown once the operator has
  registered more than `local` ([Datastores](../operator-guide/datastores.md)).
  The default is preselected and marked *(default)*.

**gxctl:**

```bash
gxctl disk create data1 --size-gib 50                    # blank qcow2
gxctl disk create web-root --image ubuntu-24.04 --size-gib 20
gxctl disk create web-root2 --image ubuntu-24.04 --full --raw
gxctl disk create data2 --size-gib 50 --datastore nfs1   # on a datastore other than the default
```

When a disk is made from an image and given more space than the image
has, Glidex extends its root partition to fill it (the guest grows the
filesystem when it boots). `--no-extend` leaves the partition as it is.

If the image is still downloading, the disk waits for it. On a shared
datastore, a linked disk also waits while the image is copied into the
datastore.

A datastore whose operator turned overcommit off refuses a disk that
doesn't fit in its free space (`507 insufficient_storage`).

### Clone modes

- **Linked** (default for qcow2): a thin overlay on the image. Fast and
  small, but the image must stay as long as the disk exists.
- **Full**: an independent copy. Needed for `raw` disks, except on a
  block datastore, where a linked disk is a raw thin snapshot (LVM-thin)
  or clone (hyperstor) of the image.

### Listing and inspecting disks

```bash
gxctl disk list
gxctl disk show web-root      # size, format, partitions, free space at the end
```

`disk list` shows the disks of the selected project (see
[Choosing a project](projects.md#choosing-a-project)), with their size,
format, origin, status and the VM each is attached to. In the web UI,
click a disk's name for its details and partitions.

### Attaching a disk to a VM

A disk is attached to one VM at a time.

- **As the root disk** when you create a VM: in the web UI choose
  **Boot Disk**, *Existing disk*; in `gxctl create` answer `disk` at
  *Boot disk from*.
- **As a data disk**: `gxctl create` asks for *Data disks* (disk names,
  comma-separated). For an existing VM, pick a free disk of the project
  under **Disks** on the VM's page and click **Attach**, or:

  ```
  gxctl> attach-disk my-vm data1
  gxctl> detach-disk my-vm data1
  ```

  Over the API, `POST /vms/<vm-id>/disks` with `{"disk": "data1"}`
  attaches it and `DELETE /vms/<vm-id>/disks/<disk>` detaches it (see
  [Data disks](vms.md#data-disks)).

  On a running VM either change takes effect the next time the VM
  starts. **Detach** next to the disk on the VM's page detaches it too;
  the disk and its data stay. A disk detached from a running VM stays
  attached to it until the VM stops (or is deleted), and can be deleted
  from then on.

### Growing and shrinking

**Web UI:** **Disks**, **Resize**, enter the **New size (GiB)**. When
growing a disk made from an image, **Extend the root partition into the
new space** is ticked.

**gxctl:**

```bash
gxctl disk resize web-root 40               # grow, and extend the root partition
gxctl disk resize data1 100 --no-extend     # grow, leave the partitions alone
gxctl disk resize data1 30                  # shrink
```

- Growing counts against the project's `disk_gib` quota.
- Shrinking only gives back unpartitioned space at the end of the disk;
  Glidex never shrinks filesystems. A size that would cut into a
  partition is refused with the smallest size allowed.
- A resize of a disk a running VM uses is recorded and applied once the
  VM stops.
- A disk on a block datastore (LVM-thin or hyperstor) can only grow;
  shrinking it is refused (`400 invalid_disk`).

To grow the root partition into space that is already there (say, after
a resize with `--no-extend`):

```bash
gxctl disk extend-root web-root             # from the host, once no running VM uses the disk
gxctl disk extend-root web-root --on-boot   # by the guest, at its next boot
```

In the web UI it is **Extend root** on the disk's row. `--on-boot` relies
on the cloud-init seed Glidex generates; a VM with a custom seed has to
grow the partition itself (see [Guest credentials](credentials.md)).

### Deleting a disk

**Web UI:** **Disks**, **Delete** (disabled while the disk is attached).

**gxctl:**

```bash
gxctl disk rm data1
```

It asks for confirmation; the disk's data is gone afterwards. A disk
attached to a VM can't be deleted: detach it or delete the VM first. A
disk that is still being made (a create that is copying, or retrying
after a failure) can be deleted: the delete is taken, and the disk goes
once the running attempt ends. A disk busy with a resize, move or
root-partition extension refuses it (`409 conflict`, *disk … is busy
(…)*).

The disk is gone from the list once its file or volume is. If that can't
be removed now (its datastore is away, say), the disk stays, marked
**deleting**, with the reason in its `Ready` condition and its events,
and Glidex tries again, at most 5 minutes apart, until it is gone.
Deleting it again (**Try again** on the **Disks** page) usually tries at
once. Until then it keeps its name,
counts against the project's disk quota and can't be attached to a VM.

**Skipping the trash.** On a hyperstor datastore a deleted disk's volume
goes to hyperstor's trash, where its operators can bring it back until
hyperstor's grace period ends. Hyperstor still counts it as your project's
storage then, so the project can't be deleted until the trash lets it
go. When you know the data is worthless, delete it for good:

```bash
gxctl disk rm --purge data1
gxctl delete my-vm --purge-disks     # the VM's own disks, for good
```

(`?purge=true`, `?purge_disks=true` in the REST API.) The disk goes only
once its volume is out of the trash too. This needs the project's
`owner` role; an `editor` may delete, into the trash, but not purge. On
other datastores, which have no trash, it deletes as usual.

A root disk that was created along with a VM is deleted with the VM,
unless you delete the VM with `--keep-disk` (in the web UI, **Keep disk**
in the delete dialog); a kept disk is then like any other and can be
deleted. The VM's page lists its disks and marks that one *deleted with
the VM*. If its file or volume can't be removed now, the VM still goes,
and the disk stays as above until it can be; until then a new VM of the
same name can't be created from an image, because its root disk would
have the same name.

### Where a disk lives

A disk lives on a datastore. On the built-in `local`, or another
datastore each node has its own of, it lives on one node: the node of
the first VM that uses it, and its VMs run there. On a **shared**
datastore (one filesystem every node mounts), it is tied to no node, and
its VM can run on any node that reaches the datastore; disk access then
goes over the network. A [hyperstor](#disks-on-a-hyperstor-datastore)
datastore is shared in the same way. The **Disks** page has a
*Datastore* column once there is more than `local`; `gxctl disk show`
names it too (`local`, or the datastore's id). The **Datastores** page,
and `gxctl datastore list`, show every datastore, the default, and its
free space of its total (the most any node reports; *—* while no node
reports it).

In a cluster, the **Disks** page's *Node* column shows a disk's node,
`shared · <node>` for a disk on a shared datastore (the node currently
working on it), or *unbound* for a node-local disk no VM has used yet.

Over the API, `node` (a node's name or id) binds a new disk on a
node-local datastore to that node when it is created; an unknown node is
refused with `400 invalid_config`, and a disk on a shared datastore
can't be bound to a node (`400 invalid_disk`).

A VM's root disk made along with the VM goes to the default datastore.
To put it on another, create the disk first with `--datastore` (or the
**Datastore** field) and create the VM from that disk.

### Disks on an LVM-thin datastore

An LVM-thin datastore keeps each disk as a raw volume in a volume group
on one node (see [LVM-thin](../operator-guide/datastores.md#lvm-thin)).
Like other node-local disks, it lives on one node and its VMs run
there. What differs:

- **Always raw.** Leave the format out (`gxctl disk create` does) and the
  disk is raw; asking for qcow2 is refused (`400 invalid_disk`, *disks on
  a block datastore (lvm, hyperstor) are raw volumes; leave format out*).
  In the web UI, the form shows **Format** as raw on such a datastore,
  and offers both **Linked** and **Full copy**.
- **Linked or full.** A linked disk (the default with `gxctl`) is a thin
  snapshot of the image on that node: quick to make, and small until
  the guest writes. A full disk is an independent copy. Either way the
  image stays as long as a linked disk uses it.
- **Grow, never shrink.** `gxctl disk resize` to a larger size works as
  usual, root partition included; a smaller size is refused.
- **Moves make full, raw copies.** Moving a disk onto an LVM-thin
  datastore, or off one, always copies it whole: **Flatten** makes no
  difference. On the volume group it becomes raw; moved off to a
  directory it stays raw.

```bash
gxctl disk create db-root --image ubuntu-24.04 --size-gib 40 --datastore thin1   # linked, raw
gxctl disk create db-data --size-gib 200 --datastore thin1
gxctl disk move data1 --datastore thin1
```

### Disks on a hyperstor datastore

A hyperstor datastore keeps each disk as a volume of a hyperstor
cluster's pool, replicated across that cluster's nodes (see
[Hyperstor](../operator-guide/datastores.md#hyperstor)). Like a disk on
a shared filesystem, it is tied to no node: its VM runs on any node that
reaches the datastore. What differs from a disk file:

- **Always raw**, as on LVM-thin: leave the format out; qcow2 is
  refused (`400 invalid_disk`).
- **Linked or full.** A linked disk is a hyperstor clone of the image's
  volume in that datastore, made at once. The image is written into that
  volume the first time a linked disk needs it.
- **Grow, never shrink**, root partition included.
- **Moves onto it** from another kind of datastore, and between pools of
  one hyperstor cluster (see [Moving a disk](#moving-a-disk)); not off it
  to another kind yet.
- **A full pool** refuses new disks with `507 insufficient_storage`,
  whether or not overcommit is on. Disks already there keep working.

```bash
gxctl disk create app-root --image ubuntu-24.04 --size-gib 40 --datastore hs1   # linked, raw
```

### Moving a disk

A disk can move to another datastore while no running VM uses it (stop
the VM first, or detach the disk). Its data is copied and checked, then
the old file is removed; if the move fails, the disk stays where it was.

**Web UI:** **Disks**, **Move** on the disk's row (shown when there is
more than one datastore): pick the datastore. For a linked disk,
**Flatten** makes it a full copy instead of an overlay on the image
there.

**gxctl:**

```bash
gxctl disk move data1 --datastore nfs1
gxctl disk move web-root --datastore fast --flatten
```

It follows the move's [long operation](../reference/gxctl.md#long-operations)
to its end, a line per change, with the bytes copied of the disk's size:

```text
Moving: data1 to datastore nfs1 (operation 0123456789abcdef)
  copying to datastore nfs1 on node node-a
  copying to datastore nfs1 on node node-a (1.2 GiB of 4.0 GiB)
Moved: data1 is on datastore nfs1
```

It exits non-zero if the move fails or is cancelled. `--no-wait` returns
at once; follow it later with `gxctl op watch <id>`. Ctrl-C stops
following, not the move. A sparse disk's copy writes only its data, so
the count can end short of the disk's size. A linked disk moved to a
shared datastore waits for the image to be copied there first; a move
that waits more than an hour fails, with the reason (event
`MoveFailed`). Asking for the same move again while it runs answers the
move in progress and its operation.

While a disk moves, the **Disks** page shows it *· moving*, with
**Resize** and **Move** disabled, and above the table its phase, a bar
of the bytes copied, and **Cancel move**. Resizing it, extending its root,
adding it to a VM's data disks, moving it elsewhere and deleting it are
refused (`409 conflict`, naming the move's operation in
`details.operation`): wait for the move to end, or cancel it with
**Cancel move**, `gxctl disk move --cancel <disk>` or `gxctl op cancel
<operation>`. A cancelled move stops its copy, deletes
the partial copy, and leaves the disk where it was (event
`MoveCancelled`), unless the copy is already in place on the destination:
then the move finishes. A VM using it waits to start (condition
`DisksReady` `False`, reason `DiskMoving`) until the move is done.

Moving needs the `editor` role in the disk's project, and the right to
use the destination datastore. It is refused:

- for a disk that is being deleted, not ready, or used by a running VM
  (`409 conflict`), or already moving to another datastore (`409
  conflict`, with the move's operation in `details.operation`);
- back to a datastore where the disk's old copy from an earlier move is
  still to be removed (`409 conflict`);
- for the datastore the disk is already on, or one that the node with
  the disk, or its VM's node, doesn't reach (`400 invalid_disk`);
- between two hyperstor clusters (`400 invalid_disk`);
- onto or off hyperstor by a node that doesn't run `hyperstor-vhost`
  (`400 invalid_disk`), or while a node of the cluster runs a release
  without these moves (`409 conflict`), each naming the node;
- off hyperstor while a checkpoint holds the disk (`409 conflict`), or to
  a node's own storage without saying which node, when no VM placed on one
  uses the disk (`400 invalid_disk`);
- for an unknown datastore (`404 not_found`);
- when the destination has overcommit off and lacks the space
  (`507 insufficient_storage`).

Onto or off an LVM-thin datastore, a disk is always copied whole; see
[Disks on an LVM-thin datastore](#disks-on-an-lvm-thin-datastore).

Between two hyperstor datastores that are pools of the same hyperstor
cluster, hyperstor moves the disk's volume itself: it keeps its id, so
nothing is copied through glidex and no old copy is left to delete. The
move is followed the same way, with the bytes hyperstor has gone
through. A linked disk comes out full. Cancelling stops it before
hyperstor switches the volume to its new pool; after that, the move
finishes. Hyperstor refuses a disk with hyperstor snapshots, or a pool
outside its tenant's realm: the move fails with hyperstor's reason
(event `MoveFailed`).

Onto hyperstor from another kind of datastore, the disk is copied into a
new volume and then read back whole and compared, before Glidex switches
to it and deletes the old file. The operation's phase is `preparing`, then
`copying`, then `checking`. The disk comes out raw and, if it was linked,
full. Cancelling works until the switch, and removes the volume.

Off hyperstor to another kind of datastore, the disk is copied into a file
or LVM volume, raw and full, by the node it goes to: the one its VM is
placed on, or the one you name with `--node`. Cancelling works until the
switch. The volume it leaves goes to hyperstor's trash, where hyperstor's
operator can restore it for a while. Moving the disk back onto that
hyperstor cluster ends that, and deleting the disk for good doesn't empty
it.

A move between two hyperstor clusters isn't possible yet: it is refused at
once (`400 invalid_disk`), without an operation. Move the disk to another
kind of datastore first, then from there.

The old copy is removed right after the move. If that fails, because its
datastore is away for instance, the disk works as usual on its new
datastore, and Glidex tries again, at most 5 minutes apart. `gxctl disk
show` names the old copy and says why it is still there, and the disk's
events say so once (`OldCopyNotRemoved`, then `OldCopyRemoved`). Until it
is gone, deleting the disk waits for it too.

Moving a disk from one node's own storage to another node's isn't
possible directly: move it to a shared datastore, then from there. A
disk on a shared datastore lets its VM move between nodes (see
[Placement on a cluster](vms.md#placement-on-a-cluster)).

### Over the API

```bash
api() { curl --cacert host.crt -H "Authorization: Bearer $GLIDEX_TOKEN" -H 'Content-Type: application/json' "$@"; }
api -X POST https://host.example.org:8841/images -d '{"catalog": "ubuntu-24.04"}'
api -X POST https://host.example.org:8841/disks -d '{"name": "data1", "project": "lab", "size_gib": 50}'
api -X POST https://host.example.org:8841/disks -d '{"name": "data2", "project": "lab", "size_gib": 50, "datastore": "nfs1"}'
api -X POST https://host.example.org:8841/disks/data1/resize -d '{"size_gib": 100}'
api -X POST https://host.example.org:8841/disks/data1/move -d '{"datastore": "nfs1", "wait_secs": 300}'
api -X DELETE https://host.example.org:8841/disks/data1
```

See the [REST API](../api/rest.md) for every field.
