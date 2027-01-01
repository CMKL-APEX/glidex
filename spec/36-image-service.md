# Image service

Status: **draft**; IM0, IM1, IM2 and IM3 built, IM2's `hyperstor` home checked on a host; there I15's check failed and its fix (#904) is not run yet, and IM3's boot from a peer's copy passed, its idle step not run yet (§15). Settled by the owner: I16 and I17 on 2026-12-16, for IM3 (I16 narrowing I7: no `StageFile`, hsfs later as a `shared-dir` home); I15 on 2026-12-14, after that check; I14 on 2026-12-13, before it; I5
on 2026-12-07, by going ahead with IM0; I1–I4, I8, I9 and I11 on
2026-12-12, the last with the changes recorded in them; I6, I7, I10 and
I12 (§12's former question 4) on 2026-12-12, as proposed; I13 on
2026-12-12, for IM2's hyperstor home. §12 keeps the
questions still open. Extends [10-images.md](10-images.md) (images, downloads, the
VM's image fields), [23-kernel-boot.md](23-kernel-boot.md) (kernel images
and the extractor VM), [24-storage.md](24-storage.md) (image copies per
location, hyperstor's image volume), [11-security.md](11-security.md)
(Cedar, quotas) and [13-metering.md](13-metering.md). Image sources other
than URLs and the catalog are providers of
[35-extensions.md](35-extensions.md) (E12).

Today an image is one cluster-wide record that operators pull from the
catalog or a public URL. Each node keeps its own copy of the files a VM
needs, a shared datastore keeps one copy for its disks, and firmware and
kernels are files on the node that launches the VM. Users can't bring
an image of their own.

This document makes images a service:

- **Users upload images** (disk images and kernels) into their projects,
  and share them with other projects.
- **Images live on shared storage** when the cluster has it: one home
  copy per image on a shared datastore, from which every node and every
  other datastore is filled, firmware and kernels included.
- **Untrusted bytes are checked in a confined process**, never by tools
  run with the control plane's rights; that also fixes today's URL
  downloads.
- **Other sources** (OCI registries, S3, Glance) come as image source
  providers (35-extensions.md E12), not core code.

## 0. What exists (2026-12-07)

- `Image` (10-images.md §3): kind `disk`, `firmware` or `kernel`;
  sources catalog, URL, firmware catalog, host file (kernels) and
  extraction (23-kernel-boot.md); one sha256; a name unique in the
  cluster. Cedar entity `Image in [Cluster]`; `pullImage` and
  `deleteImage` need `image.manage` (the `image-admin` role); base
  policy `base.read-shared` lets everyone read every image
  (11-security.md).
- Downloads (10-images.md §5) stream into `images/<id>.qcow2.part`,
  check the digest, then run `qemu-img info` and, for raw images,
  `qemu-img convert` **on the host, as the control-plane user**. A
  backing file and an oversized image are refused. Since 34-operations.md
  a pull is an `import-image` operation.
- Copies (24-storage.md §6): `image_caches` rows per location (a node, or
  `ds:<datastore>` for a shared one), filled from any Ready copy
  reachable or from a peer, sha256 checked; `Image.pinned` locations.
  On hyperstor an image is an image volume per datastore with snapshot
  `golden` (S28, S33); hyperstor can't hold firmware or kernel files
  (`holds_image_files` is true only for `shared-dir`).
- Kernel images are extracted from disk images inside an extractor VM
  (23-kernel-boot.md K9); a VM may boot a kernel taken from its own disk
  before each launch (K11).
- Metering: base images are host-level `image.stored`, with no project
  (13-metering.md); a shared datastore's copy isn't metered.
- No upload, no project images, no sharing, no image quota.

## 1. Scope

- **In:** project images and sharing (§3, §4); upload (§5); the confined
  check (§6); home copies on shared storage and copies filled from them
  (§7); firmware and kernels from shared storage (§8); Cedar, quotas and
  metering (§9).
- **Later:** image sources as providers (35-extensions.md X4); exporting
  an image back to a user (§12 question 5); building or customizing
  images.
- **Out:** a public image marketplace; installer ISOs (10-images.md
  non-goal).

## 2. Decisions

| # | Topic | Decision | Why |
|---|---|---|---|
| I1 | Where the service lives (*settled 2026-12-12*) | Image records, upload, sharing, the checks, quotas and Cedar stay in the core. Only fetching from other systems is a provider (35-extensions.md E12). | Images gate VM creation (`readImage`, a firmware image never a disk, kernel extraction); an extension owning them would hold part of glidex's security. |
| I2 | Project images (*settled 2026-12-12*) | `Image.project`: none for a **cluster image** (today's, managed by `image.manage`), or the project that owns it. A project image's name is unique in its project, and **may not be a cluster image's name**: creating one (or publishing a cluster image whose name a project image has) is refused (`409 conflict`). A bare name in a request resolves in the caller's project, then among cluster images; an image shared from another project is named `project/name`, never by its bare name. | Users manage their own images without operator rights, and today's images keep working unchanged. A bare name never means two images, so nobody can upload `ubuntu-24.04` into a project and have a teammate boot it in place of the cluster's. |
| I3 | Sharing (*settled 2026-12-12*) | A project image may be shared with other projects of its tenant (`shared_with`), with `shareImage`. Unsharing stops new uses only: VMs and disks already using the image keep working. Making an image available to everyone is publishing it as a cluster image, an operator's `image.manage`. | Sharing inside a tenant is the common case; across tenants it is the operator's call (§12 question 2). |
| I4 | Upload (*settled 2026-12-12*) | A resumable upload session: create it with the kind, name, size and optionally the sha256; send the bytes in ranges (`PUT` with `Content-Range`); finish it. glidex computes the sha256 itself and compares it with the one given. Sessions expire after 24 h. | Large images over unreliable links; the digest glidex stores is one it computed. |
| I5 | Untrusted bytes are checked confined (*settled 2026-12-07*) | The `qemu-img` runs that read bytes glidex didn't make (uploads, URL and catalog downloads, image sources) run in **`glidex-image-check`**: the oneshot unit `glidex-image-check@<image id>.service`, started by the control plane over D-Bus, as its own system user `glidex-check`, with no network, only the image's work directory visible and writable, and limits on memory, CPU time, file size and wall time (as OpenStack limits `qemu-img info`). A static user, not a dynamic one: a dynamic user's uid can be given to another unit later, which could then write the image files it left. It refuses a backing file, an external data file, encryption, a format other than qcow2 or raw, and a virtual size over the limit, and converts raw to qcow2. Filesystems are still read only inside the extractor VM (23-kernel-boot.md K9). | qemu-img's parsers have had vulnerabilities, and a crafted qcow2 can point at host files; today these run as the control-plane user, which can read the store. |
| I6 | Home copies (*settled 2026-12-12*) | A cluster setting `images.home` names a shared datastore (`shared-dir` or `hyperstor`). Every Ready image then has a **home copy** there, made once when the image becomes Ready; node caches and other datastores' copies are filled from the home copy (24-storage.md §6 sources), not from the URL again. Without `images.home`, copies work as today. | One download per image, uploads stored once, and nodes fill their caches inside the cluster. |
| I7 | Firmware and kernels from shared storage (*settled 2026-12-12*) | A node launching a VM that boots a firmware or kernel image it has no copy of fetches it from the home copy: read from a `shared-dir`, or `StageFile` from a block datastore into the node's cache (35-extensions.md §5.2; hyperstor in-tree first). The sha256 is checked before launch. A node's cached copy is removed when no VM there has used it for a set time (default 7 days). | The hypervisor needs a file; the home copy needn't be one. |
| I8 | What users may upload (*settled 2026-12-12*) | Disk images and kernel images (with an initramfs). **Firmware stays operator-only** (`image.manage`) at first. | A guest can already hand the VMM a kernel of its own (23-kernel-boot.md K11), so a user's kernel adds no exposure; firmware runs earlier in the VMM's start and on QEMU comes with a variable store, so it waits for a review (§12 question 1). |
| I9 | Quota (*settled 2026-12-12*) | A project quota `image_gib`: the stored size of the project's images (the home copy, or the first Ready copy without a home), plus the declared size of its open upload sessions. Cache copies on nodes and datastores are not counted: they are the operator's. **Default 50 GiB**, through the site's `quotas.default` like the other quotas (11-security.md §6.3); `null` there makes it unlimited. | Users can't fill shared storage with uploads; caching stays the operator's decision. Without a default, uploads would be unlimited until an operator set one. |
| I10 | Metering (*settled 2026-12-12*) | A project image's home copy is metered to its project as `image.stored` with the project; cluster images stay host-level as today. | Usage follows who uploaded. |
| I11 | Records (*settled 2026-12-12*) | A project image is a record in the replicated store like a cluster image; its bytes never are. An upload session is a record too, **written when it is created and when it ends** (finished, cancelled or expired), naming the node that stages its bytes. The ranges received are kept by that node in a file beside the staging file, never in the store; a range sent to any other server is forwarded to the staging node (§5). | One write per range would load the cluster's single write lane (150–300 writes a second for everything, 33-agent-sandboxes.md §0; one disk looping at 25 a second was noticed cluster-wide, #643): a 10 GiB upload in 8 MiB ranges is about 1,300 ranges. The session record is enough to find the staging node and to count the quota. |
| I12 | The home copy's format on a block datastore (*settled 2026-12-12*) | **Raw**: what hyperstor's image volume holds and its clones need. A node's qcow2 cache copy is converted from it. | One form at home, the one clones use; the conversion is the node's, once per cached copy. |
| I13 | A cache copy converted from a raw home (*settled 2026-12-12*) | When a raw home copy is written, glidex records the sha256 of its raw content (`raw_sha256`). A node filling its qcow2 cache from a raw home checks what it read against that before converting. Its qcow2 is not the original's bytes, so its copy is marked **derived** and is never a source for another node: they fill from the home or from a copy of the original bytes. | The image's sha256 is of the checked qcow2 and can't verify a converted file; a derived copy serving others would need a second way to check it. |
| I14 | One copy of the original bytes with a raw home (*settled 2026-12-13*) | With a raw home copy (hyperstor, I12), releasing node copies once the home copy is Ready (IM2 task 3) keeps one node's copy of the image's original bytes: the last one that isn't derived is never released. A former raw home's volume then goes once a node holds the original bytes, so clearing or moving the home leaves the images as they were before it, on one node. | A raw home copy can't be checked against the image's sha256 nor serve as the original (I13): without a kept copy, setting a hyperstor home would leave every disk image only as a converted volume, for good, and a later `shared-dir` home could never be filled. Found before the host check, which would have changed the test cluster's catalog images so. |
| I15 | A raw home volume's deleted clones are purged when it goes (*settled 2026-12-14*) | Deleting a linked disk on a `hyperstor` datastore puts its clone in hyperstor's trash, where it can be restored, and it still depends on the image volume's `golden` snapshot. While the volume is needed, those clones stay in the trash. When the volume is to go (its datastore no longer the home, or the image deleted), glidex purges from the trash the clones of the linked disks made from it whose disks are gone, then deletes the volume. The image records the linked disks made from it on a block datastore (`linked_disks`), as a checkpoint records its forks' disks (spec/33 D24). | Found by the hyperstor home's host check: with the home cleared, the test image's volume stayed until hyperstor's trash (24 h there) let the clone go, and was purged by hand. Waiting would leave a volume as large as the image for the trash's whole retention after every clear or delete; purging only when the volume goes keeps a deleted disk restorable for as long as nothing else is lost. |
| I16 | Firmware and kernels on a block home (*settled 2026-12-16*) | Firmware and kernel images get home copies on a `shared-dir` home only: their files as they are (`images/<id>.fd` and `<id>.vars.fd`, `images/<id>.kernel` and `<id>.initrd`), each checked against its own digest, never converted. With a block (`hyperstor`) home they get none: their node copies stay as before, and the home rule never releases them. hyperstor's filesystem (hsfs), once its host checks pass, serves as a `shared-dir` home mounted on every node, so glidex needs no `StageFile` for them. This narrows I7. | hyperstor has no file storage glidex uses yet (hsfs is still a design, its host checks not run); a raw volume per file would be code that hsfs makes unnecessary. A `shared-dir` home already reaches every node, and an hsfs mount is one. |
| I17 | Idle node copies (*settled 2026-12-16*) | A node's copy of any image (disk, firmware or kernel) that nothing on the node has needed for `images.cache_idle_days` (default 7) is let go, unless the node is pinned, and only while the bytes are kept elsewhere: a Ready `shared-dir` home copy, or another node's Ready copy that isn't derived. A raw home copy doesn't count (I13, I14). The node notes when nothing on it needs the copy any more (the rule of IM2 task 3, `needs_image_here`), without writing the store; once that has lasted `cache_idle_days`, it marks its row idle (one write). The leader releases idle copies as it releases others, keeping the last; a node that needs the copy again before it is released clears the mark. | Without it a node's cache only grows: a firmware or kernel fetched for one VM stays after the VM leaves. One leader deciding keeps the last copy even when every node's copy is idle; one write per idle copy, not per launch, keeps the store's write lane free. |

## 3. Data model

`Image` (10-images.md §3) gains:

```rust
pub project: Option<String>,        // None: a cluster image (I2)
pub shared_with: Vec<String>,       // project ids, same tenant (I3)
pub upload: Option<UploadInfo>,     // the upload session while one fills it
// ImageSource gains:
//   Upload { declared_sha256: Option<String> }
//   Provider { provider: String, reference: String }   // 35-extensions.md E12

pub struct UploadInfo {
    pub node: String,               // the node that stages its bytes (§5); "" without a cluster
    pub size_bytes: u64,            // declared; the quota counts it (I9)
}
```

The session is the image's record: its id is the image's, and it starts
with the image (`created_at`). The record is written twice for it, when
the upload starts and when it ends (I11); the ranges received are in
`uploads/<id>.ranges` on its node.

`ImageStatus` gains `Uploading`; the check runs while the finish call
waits, so there is no `Checking` state. The cluster settings gain `images.home` (a datastore id)
and `images.cache_idle_days` (I7, I17).

## 4. API

| Call | REST | Cedar |
|---|---|---|
| Create an upload session | `POST /projects/{p}/images/uploads {name, size_bytes, sha256?, arch?}` → `201`, the image (`Uploading`) and `max_range_bytes` (16 MiB) | `createImage` on the Project |
| Send a range | `PUT /images/uploads/{id}` with `Content-Range: bytes <first>-<last>/<size or *>`, body the bytes (REST only) → what has come | `createImage` on its project |
| Status of a session | `GET /images/uploads/{id}` → `size_bytes`, `received_bytes`, `received` (ranges) | as above |
| Finish | `POST /images/uploads/{id}/finish` → the image, `Ready`; `409` while bytes are missing; a refusal fails the image | as above |
| Cancel | `DELETE /images/{id}` (`deleteProjectImage`) | its project's editors |
| List a project's images | `GET /projects/{p}/images` (its own, shared with it, cluster images) | `readImage` each |
| Share, unshare | `PATCH /images/{id} {shared_with}` | `shareImage` on the image and `readProject` on each target |
| Publish as a cluster image | `POST /images/{id}/publish` (a copy as a cluster image, the same bytes) | `image.manage` |
| Delete | `DELETE /images/{id}` (10-images.md §6.6 holds apply) | `deleteImage` on the image |

- RPC: the same in `glidex.storage.v1`, except the bytes, which go
  over REST only: browsers can't stream a request over Connect, and a
  range `PUT` resumes simply.
- gxctl: `image upload FILE [--project P] [--kind kernel --initrd F
  --cmdline …]` (resumes an interrupted upload by its session),
  `image share`, `image publish`.
- Web UI: an **Upload** button on the Images page (the file read in
  ranges by the browser), project images and *Shared with* on the image
  page.
- A kernel upload (`kind: IMAGE_KIND_KERNEL`, with `initrd_size_bytes`,
  `initrd_sha256` and `cmdline`) sends the kernel and then its initramfs
  as the bytes of one session; finishing splits them into the two files
  a kernel image holds (23-kernel-boot.md §4.1), checks each against
  the digest declared for it, and installs them with a pulled kernel's
  checks (its header and architecture, `GLIDEX_MAX_KERNEL_SIZE` and
  `GLIDEX_MAX_INITRD_SIZE`). `sha256` is the kernel's. Firmware isn't
  uploaded (I8).

## 5. Upload

1. The session is created with the image (`Uploading`); the quota is
   checked against `size_bytes` (I9).
2. **Staging.** The server that creates the session stages it, and is
   named in it (`node`): its bytes go to `images/uploads/<id>.part`
   there. In a cluster that is the leader, since every API write runs
   there, and so do the ranges, which are writes too. If leadership has
   moved since, the leader sends a range, the status read and the
   finish on to the staging node over the cluster port
   (`/cluster/v1/uploads/{id}`, servers only). If the staging node can't
   be reached, the upload must start again.
3. Each range is written at its offset and noted in `<id>.ranges`
   beside it (the data fsynced first), not in the store; a range
   already received is written again (retries). A range is 1 byte to
   16 MiB, within the declared size, and its length must be what
   `Content-Range` says.
4. **Finish** refuses (`409`, the session kept) while bytes are
   missing. Then the sha256 is computed over the whole file (never from
   the ranges' digests), and compared with the declared one if given.
5. The check (§6) runs on the staging node and installs the image there,
   as a download's; the leader records it `Ready` (the session ended in
   the same write). A wrong digest or a refusal records it `Failed`
   with the reason. A Ready image goes to its home copy (§7, IM2).
6. A session not finished 24 h after it started expires: the leader
   deletes its image (event `UploadExpired`), as deleting cancels one.
   The leader decides from the record alone; the time of the last range
   is only on the staging node. A node removes the staged files of
   uploads that have ended when its next upload starts.

## 6. The confined check

`glidex-image-check` (a binary of the control plane's package,
`images/check.rs`, run as `glidex-image-check@<image id>.service`, I5):

- **Work directory:** `<image dir>/check/<id>/`, made by the control
  plane, group `glidex-check` (0770; the control plane's unit is in the
  group). In it: the download as `in` (0640), an empty `out.qcow2` the
  control plane made (0660, so a converted image stays the control
  plane's file), `request.json` (the size limit) and the check's
  `result.json`. The unit binds it at `/work` and hides the service home
  (`InaccessiblePaths`); nothing else is writable.
- **Unit:** user and group `glidex-check`, `PrivateNetwork`,
  `IPAddressDeny=any`, only `AF_UNIX`, `ProtectSystem=strict`,
  `ProtectHome`, `PrivateDevices`, `NoNewPrivileges`, no capabilities,
  `MemoryDenyWriteExecute`, a seccomp filter (`@system-service` without
  `@privileged`, `@mount`, `@debug` and the like), `MemoryMax=2G`,
  `TasksMax=64`, `TimeoutStartSec=2h`. The binary also limits itself
  (file size to what a converted image can reach, CPU time, open files,
  no core dumps).
- **Polkit:** the installer's rule lets the control plane's user start,
  stop and kill `glidex-image-check@<uuid>.service`, as it does
  `glidex-vm@` units.
- **Without systemd** (dev runs, tests; `GLIDEX_IMAGE_CHECK=in-process`)
  the same check runs in the control plane's process.
- **Steps:** `qemu-img info --output=json` (format, virtual size,
  backing file, data file, encryption); refuse what I5 lists; on a
  qcow2, `qemu-img info` again with the format given and `qemu-img
  check`; convert raw to qcow2 into `out.qcow2` (and, for a block home,
  qcow2 to raw: IM2). A tool's failure is answered as a refusal.
- **Answer:** `result.json`, at most 64 KiB, which the control plane
  parses (`ready` with the final `qemu-img info` and whether it
  converted, or `refused` with the reason). A converted image is hashed
  again; then the file is made read-only and renamed into place, and the
  work directory removed.
- The same check replaces steps 4–5 of 10-images.md §5 for downloads.
- A kernel upload is checked by size and header only (the kernel's
  magic, the initramfs's compression), as a pulled kernel is.

## 7. Home copies

- With `images.home` set, a Ready image gets a copy row
  `ds:<home>` (24-storage.md §4.2) as soon as it is Ready, filled by
  the node that holds the checked file: a file on `shared-dir`, or
  `ImportVolume` into a block datastore (35-extensions.md §5.2; on
  hyperstor, the image volume of S28).
- Copies elsewhere (a node's cache, another datastore) name the home
  copy as their source first.
- A raw home copy (I12) records the sha256 of its raw content
  (`raw_sha256` on its row); a node's cache filled from it is checked
  against that and marked derived, never a source for another node
  (I13).
- The home copy is pinned: it is removed only with the image.
- Changing `images.home` makes copies on the new home for every image,
  then lets the old ones go when none is still needed.
- Existing images get home copies the first time the setting is made,
  in the background, at most `GLIDEX_MAX_DOWNLOADS` at a time.

## 8. Firmware and kernels on nodes

- At launch, a VM booting a firmware or kernel image needs its files on
  the node (24-storage.md §6 "Firmware and kernel images"). If the node
  has no copy, the launch waits on `DisksReady=False` with reason
  `ImageNotCached`, and the image is queued at once for the node to
  fetch it; once the copy is Ready, the VM is queued again.
- With a `shared-dir` home, a firmware or kernel image has a home copy
  there (I16): every file of it, each checked against its digest
  (`sha256`; `vars_sha256` for a firmware's variable-store template;
  `initrd.sha256` for a kernel's initramfs). A node fills its cache
  from the home copy first, else from a peer as before.
- With a block home they have no home copy, and their node copies are
  never released by the home rule (I16).
- A node's copy, of any image, nothing on the node has needed for
  `images.cache_idle_days` is let go while the bytes are kept elsewhere
  (I17); one a VM or disk on the node names is never let go.

## 9. Cedar, quotas, metering

- `entity Image in [Cluster, Project] { project?, shared_with }`: a
  project image is in its project, so project roles reach it.
- Every action is in exactly one marker group (tenant-scoped,
  host-scoped, shared), so a project image has actions of its own,
  tenant-scoped, beside the cluster images' (`readImage`, `pullImage`,
  `deleteImage`, which stay as they are):
  - `readProjectImage` (Image, group `disk.read`);
  - `createImage` (Project), `shareImage` and `deleteProjectImage`
    (Image), group `disk.write`: a project's editors manage its images
    as they manage its disks;
  - `useImage` (Image, context `project`, marker `shared`, in no group,
    like `useNetwork`): whether a VM or disk of that project may be made
    from it. A base forbid allows a cluster image, the project's own, or
    one shared with it, and a base permit leaves who may create to
    `createVm` and `createDisk`.
- `base.read-shared` no longer covers images; `base.read-cluster-images`
  lets everyone read a cluster image, as before. A project image is read
  by its project's roles; a project it is shared with lists it with
  `GET /images?project=<it>`, and uses it by `project/name` or id.
- A VM or disk create resolves each image as its project names it, checks
  `readImage` (cluster images) and `useImage`, and creates from the id it
  resolved to.
- Firmware creation stays `image.manage` (I8).
- `image_gib` joins the project quotas (11-security.md §6.3), with a
  default of 50 GiB (I9), checked under the same lock as the others;
  `exceedQuota` applies as for every quota.
- Names (I2): a project image can't take a cluster image's name, and
  publishing can't take a project image's; an image shared from
  another project is named `project/name`.
- `image.stored` carries the project for project images (I10).

## 10. Security considerations

- Uploaded, downloaded and fetched bytes are parsed only by the confined
  check (I5) or inside the extractor VM; the control plane parses only
  the check's small answer.
- glidex computes every digest it stores, and a copy is checked against
  it wherever it lands, a node's firmware or kernel included (I7).
- Users can't upload firmware (I8) and can't make an image visible
  outside their tenant (I3).
- Quotas bound what a project can store (I9); upload sessions expire.
- A user's image runs only inside that user's VMs; nothing on the host
  executes it.

## 11. Testing

- Unit: name resolution (project, cluster, `project/name`); sharing and
  unsharing with VMs in use; the quota with open sessions; session
  ranges (repeat, gap, out of order, expiry); the check's refusals
  (backing file, data file, encryption, oversize, garbage) on crafted
  files.
- The confined check: it can't reach the network or write outside its
  output directory (a test image whose check tries both, on a host).
- Cluster tests: an upload whose ranges go to two servers; finish on a
  third; a VM from the uploaded image on a node with no copy, filled
  from the home copy.
- On a host with hyperstor: a home on hyperstor (IM2, checked
  2026-12-13). Firmware and kernels from hsfs wait for hsfs (I16).
- Security tests: a project member can't read another project's image
  unless shared; a user can't upload firmware.
- UI e2e: upload from the Images page, share, boot a VM from it.

## 12. Open questions

1. **Firmware uploads by users (I8):** allow them once someone reviews
   what Cloud Hypervisor and QEMU do with a firmware file on the host,
   or keep them for operators.
2. **Sharing across tenants:** only by an operator publishing a cluster
   image (I3), or by a project granting another tenant's project,
   which that project accepts.
3. **Credentials for private sources:** an image source provider's own
   configuration (35-extensions.md §5.3) serves an operator's mirror;
   a tenant's private registry needs the tenant's credentials, sealed
   per project and handed to the provider for one fetch.
4. *(Settled as I12: raw.)*
5. **Downloading an image back** (export), for project images and for
   disks: useful and simple, but it lets data leave; it would need its
   own action.

## 13. Changes to other specs (on acceptance)

- **10-images.md:** `project`, `shared_with`, `upload`; the sources
  `Upload` and `Provider`; statuses `Uploading`, `Checking`; §5 steps
  4–5 run in the confined check.
- **11-security.md:** `Image in [Cluster, Project]`, `createImage`,
  `shareImage`, `base.read-shared` on cluster images only, the
  `image_gib` quota.
- **24-storage.md:** home copies (§7); a datastore's copy of a firmware
  or kernel image as its files (I16); idle node copies (I17).
  `StageFile` isn't needed for firmware and kernels (I16).
- **23-kernel-boot.md:** kernel uploads.
- **13-metering.md:** `image.stored` with a project.
- **06-rest-api.md, 18-grpc.md, 01-cli.md, 07-web-ui.md:** §4.

## 14. Milestones

| # | Scope | Needs | Acceptance |
|---|---|---|---|
| **IM0** confined check | `glidex-image-check` and I5, for today's downloads (built) | | §11's check tests; every catalog image still pulls and boots (on a host: pass, 2026-12-07) |
| **IM1** project images and upload | I1–I4, I8, I9, I11; §4 API, gxctl and UI, in the tasks below | IM0 | §11 unit, cluster, security and UI tests |
| **IM2** home copies | I6, I12, I13, §7, with `shared-dir` and hyperstor homes | IM1 | A VM from an uploaded image on a node without a copy, filled from the home copy |
| **IM3** firmware and kernels from shared storage | I7, I16, I17, §8 | IM2 | A kernel image booted on a node that never had it, from a `shared-dir` home; an idle node copy let go while the home keeps the image |
| **IM4** image sources | 35-extensions.md X4 | IM1, 35-extensions.md X1 | 35-extensions.md X4 |
| — | Metering by project (I10) | IM1 | The project's usage shows its images' stored size |

IM1's tasks, one PR each:

1. **Project images** (built): `Image.project` and `shared_with`, names
   (I2), the Cedar of §9, `PATCH /images/{id}` (`ShareImage`) and
   `GET /images?project=`.
2. **The quota** (built): `image_gib` end to end (config, API, gxctl,
   UI), with its 50 GiB default (I9).
3. **Upload of disk images** (built): sessions (§3), ranges at the
   staging node (§5), finish through the check (§6), expiry;
   `createImage`.
4. **Upload of kernel images** (built): the kernel and its initramfs in
   one session (§4).
5. **gxctl** (built): `image upload`, `image share`, the project in
   `image list`.
6. **Web UI** (built): upload from the Images page, sharing, the project.
7. **Publishing** (built) a project image as a cluster image (§4), refused when
   a project image has the name (I2).
8. **A test in a cluster** (built): an upload staged on one server and
   finished through another, then published.

IM2's tasks, one PR each:

1. **The setting** (built): `images.home` (a datastore id, or none), kept as
   one value in the store's settings like the OVN and PCI settings,
   with who set it and when; `GET`/`PUT /cluster/settings/images`
   (Cedar `configureImages`, in `image.manage`); refused for a
   datastore that doesn't exist or isn't `shared-dir` or `hyperstor`,
   and without a cluster; the home datastore can't be deleted.
   gxctl `cluster images [--home <ds> | --no-home]`, and the Cluster
   page's *Images' home* card. Nothing uses it yet.
2. **A `shared-dir` home** (built, for disk images; firmware and kernel
   images' home copies come with IM3): with one set, every Ready image gets its
   home copy, the row `ds:<home>`, made by a node that holds the file
   (the store-copy code of 24-storage.md §4.5, now started by the home
   as well as by a linked disk). The home copy is pinned: it goes only
   with the image. Existing images get theirs in the background, at
   most `GLIDEX_MAX_DOWNLOADS` at a time. Changing the home makes the
   new copies, then lets the old ones go once no linked disk uses them.
   An image's copies mark the home one (`home: true` in the API, a mark
   in the UI; gxctl shows no image's copies).
3. **Filling from a `shared-dir` home** (built): a node's cache, and another
   `shared-dir` datastore's copy, are filled from the home copy first
   when the node mounts the home (sha256 checked), else from a peer as
   today. Once the home copy is Ready, the node that downloaded or
   staged the image lets its own copy go unless it needs it, so an
   upload is stored once. Built so: the leader releases every node copy
   that nothing on its node needs nor pins (a disk bound to the node,
   a VM booting from it, or a shared disk the node is still making
   from it; a made linked disk needs none: the node and the leader
   ask the same) (§9.2.2's rule for
   `keep_server_copy: false`, whatever that flag says), but for one
   copy of the original bytes when the home copy is raw (I14); any ready
   `shared-dir` copy, a former home's or a linked disk's, is a source
   too, the home's first; a node without a copy of its own serves one
   it reaches, for nodes that don't reach the home; a new home's copy is
   made from a former home's when no node holds the file, and a former
   home's copy goes only once the bytes are kept elsewhere.
4. **A `hyperstor` home** (built; I12, I13): the home copy is the image's
   volume (`image_volume_id`, raw, with its `golden` snapshot), made
   when the image becomes Ready by a server holding the file, and
   recorded as `ds:<home>` with the `raw_sha256` computed while it is
   converted. Linked hyperstor disks clone it as today. A node fills
   its cache with `hsctl read-volume` into a raw file, checks
   `raw_sha256`, and converts it to qcow2; that copy is derived (I13)
   and never a source for another node. Built so: the leader makes the
   volume (it holds the datastore's identity; one maker, no race on the
   row), from its own copy, a `shared-dir` copy, or one fetched from a
   node and checked; a volume made before is read back and must hold
   what the file converts to. A former hyperstor home's volume is
   deleted by the leader once no linked disk there uses it (kept while
   clones need it).
5. **A test in a cluster** (built; IM2's acceptance): with a `shared-dir`
   home, an image uploaded on one server, whose staging copy is let go
   once the home copy is Ready, is used by a disk on a node that never
   had it, and that node's copy comes from the home copy (no peer holds
   one). The `hyperstor` home is a check on a host, in §15, run when
   the owner agrees: on the test cluster with a hyperstor datastore as
   the home, an image uploaded on one server gets its image volume
   (with `golden`) and its row's `raw_sha256`; the staging copy goes;
   a node that never had the image fills a derived copy from the
   volume (`hsctl read-volume`, the digest checked, converted); a
   linked disk on the home clones the volume and boots a VM; one
   server keeps a copy of the original bytes (I14); the home then
   cleared, the image stays `Ready` and its volume is gone; the image
   then deleted.

IM3's tasks, one PR each:

1. **The launch's fetch**: a VM waiting for a firmware or kernel file
   waits with reason `ImageNotCached` (not `DiskNotReady`); placing a VM
   on a node queues its boot images for that node at once (today the
   next resync, up to 30 s, finds them); a node's fill that ends Ready
   queues the VMs on it that boot the image, as it queues its disks.
2. **Firmware and kernel home copies on a `shared-dir` home** (I16): a
   datastore's copy of an image has a path for each of its files
   (`images/<id>.qcow2`, `.fd`, `.vars.fd`, `.kernel`, `.initrd`, as
   the node's own files are named); `tend_home_copies`, `make_store_copy`
   and `fetch_into` copy every file and check each against its digest;
   a node fills every file from the home copy (`shared_file_here` per
   file), and serves the `vars` and `initrd` files from a shared copy it
   reaches as it serves the main file. With a block home, firmware and
   kernels keep their node copies, and the leader never releases them
   for the home.
3. **Idle copies** (I17): `images.cache_idle_days` in the images'
   settings (`GET`/`PUT /cluster/settings/images`, default 7, at least
   1), gxctl `cluster images --cache-idle-days N`, and the *Images'
   home* card; the node's note of when a copy stopped being needed (in
   memory: a restart starts the count again), its row's `idle` mark
   written once the setting's days have passed and cleared when it is
   needed again; the leader's release of idle copies, never the last
   copy of the bytes, nor a pinned node's.
4. **A test in a cluster** (IM3's acceptance): with a `shared-dir` home,
   a kernel image (with an initramfs) uploaded on one server, its
   staging copy let go once the home copy is Ready; a VM booting it is
   placed on a node that never had it, waits with `ImageNotCached`, and
   starts once that node's copy, filled from the home copy, is Ready.
   Then, with the idle days shortened for the test, the VM deleted, the
   node's copy is marked idle and let go, and the image stays Ready.

## 15. Status

| | |
|---|---|
| **Spec \| Code** | IM3 done: tasks 1–4 built. Since: an image's copies (`GET /images/{id}`, `ImageCopy.idle`; the Images page's *(idle)*) mark a node copy idle. Fixed since (I15): the leader records each linked disk's datastore with it (`Image.linked_disk_datastores`), and a former home's volume purges only its own datastore's deleted clones (`trashed_clones(img, Some(ds))`); before, clearing a hyperstor home purged deleted linked disks of the same image on any hyperstor datastore, ahead of their trash grace. Deleting the image still purges them all, as all its volumes go. IM3 task 3 built: `images.cache_idle_days` (`ImageClusterSettings.cache_idle_days`, 7 unless set; `ImageSettings.cache_idle_days` in `GET`/`PUT /cluster/settings/images`, 1 to 3650, kept by a `PUT` without it), gxctl `cluster images --cache-idle-days N` (alone, it keeps the home), the *Images' home* card's **Idle copies go after**; a node notes in memory when its ready copy stopped being needed (`image_unneeded`) and marks the row `idle` once the days have passed (`note_idle`), clearing it when needed again; the leader releases an idle copy unless pinned or used, while a ready `shared-dir` home copy or another node's non-derived copy not being released keeps the bytes (`tend_image_copies`); `reconcile.image_idle_secs` replaces the days for tests. IM3 task 2 built: firmware and kernel images get home copies on a `shared-dir` home, every file as the node names it (`part_file_name`: `.fd` and `.vars.fd`, `.kernel` and `.initrd`; `Datastore::image_copy_file`), each checked against its digest and the main file placed last (`make_store_copy`, `fetch_into` per part); a node fills every file from a shared copy (`shared_part_here`) and serves a template or initramfs from one it reaches; with a block home they get none (the home volume is made for disk images only). Fixed on the way: a node copying a kernel and its initramfs from a peer put both in `<id>.cache.part`, so the copy always failed. IM3 task 1 built: a VM whose node has no copy of its firmware or kernel image yet waits with `DisksReady=False`, reason `ImageNotCached` (`500 image_error` on a start that fails on it), and queues the image so its node fetches it at once; a node's fill that ends Ready queues the local VMs booting the image. IM2 done: tasks 1–5 built, and the `hyperstor` home checked on a host (below). Since (#859): the calls on one image (`GetImage`, `DeleteImage`, `RetryImage`, `AddImageCopy`, `RemoveImageCopy`, `ListImageEvents`, `ShareImage`, `PublishImage`) take an optional `project` (REST `?project=`, in the body for `PATCH` and `publish`) and resolve a bare name in it, as I2 says (`image_id_of`); gxctl sends `-p`. I15 built: the leader records an image's linked disks on a hyperstor datastore (`linked_disks`, `note_linked_disks`; a linked disk's reconcile requeues its image); before a former home's volume is deleted, or the image's volumes when it is deleted, the clones of those whose disks are gone are purged from the trash (`trashed_clones`, `purge_from_trash`), and the purged ones forgotten. A node that is a linked disk's worker lets its released copy go once the disk is made (`disk_needs_image_on`, asked by both the leader and the node; before, the node kept it forever). An image's copies (`GET /images/{id}`, the Images page) show a raw home copy's `raw_sha256` and mark a copy converted from it `derived`, so the host check sees which nodes hold the original bytes. I14 built: with a raw (hyperstor) home copy, the leader keeps the last node copy of the original bytes when it releases the others (`tend_image_copies`); a former home's volume goes once any node, the leader included, holds the original bytes (`held_by_any_node`). IM2 task 4 built: with a `hyperstor` home, the leader makes the image volume as the home copy (`make_home_volume`, `HyperstorDriver::home_volume`: made with `golden`, or read back and checked), its row `ds:<home>` with `volume` and `raw_sha256` (`raw_digest`); a node with no `shared-dir` copy to read fills from it (`fill_from_raw`: `hsctl read-volume`, the raw digest checked, converted to qcow2), its row `derived`; a derived copy is no source (`holder_of`, `image_file`, `fetch_into`, `held_by_a_node`); a raw home copy keeps an image from `Missing`; a former hyperstor home's volume deleted by the leader when no linked disk there uses it. IM2 task 3 built: a node fills its copy from a ready `shared-dir` copy it reaches, the home's first (`shared_file_here`), else from a node with a copy or one reaching such a copy (`holder_of`), which serves it (`image_file`); another shared datastore's copy is made the same way (`fetch_into`); once the home copy is ready, the leader releases node copies nothing needs nor pins (`tend_image_copies`); an image with no node copy but a shared one is not `Missing` (`held_elsewhere`: the leader's check, a found file, start-up); a new home's copy made from a former home's when no node holds the file; a former home's copy kept until the new home's is ready or a node holds one. IM2 task 2 built: with a `shared-dir` home, every Ready disk image's copy there (`store_copies.rs`: `images_home`, the home in `stores_needing` for a node that holds the file and reaches it, `tend_home_copies`), the row's `home` flag, a download slot each (`download_slot`); an existing copy there marked; a former home's copy let go once no linked disk there uses it; every image queued when the setting changes; `ImageCopy.home` in the API and *(home)* on the Images page. IM2 task 1 built: the setting `image_settings` in `Meta` (`image_settings.rs`: `home`, `updated_by`, `updated_at`), written with its datastore checked in the same write; `GetImageSettings`/`PutImageSettings` (`GET`/`PUT /cluster/settings/images`, `readCluster`/`configureImages`, by id or name, `home_name` shown); refused without a cluster (`400`), for another kind (`400`), for no such datastore (`404`); deleting the home datastore refused in its write (`409`). gxctl `cluster images`; the Cluster page's *Images' home* card. IM1 done: tasks 1–8 built. Since: a follower forwards an upload's `Content-Range` to the leader; images published from an image being deleted are linked on each node before its files go. IM1 task 7 built: `PublishImage` (`POST /images/{id}/publish {name}`, Cedar `publishImage` in `image.manage`, with `readProjectImage` on the image): a new cluster image, `ImageSource::Published {image_id, project, verified}`, the project image's metadata and digest, under a name no image has (the project image's included: `409`); its files are hard links of the project image's (a copy where a link can't be made, `images/publish.rs`), made at once where the leader has them and by each other node that has them as it reconciles the image (`link_published`, whether it needs the image or not); the leader waits for those nodes while the project image exists; a node about to remove the project image's files, because it is deleted, first links the images published from it and records their copies; an event `Published`. gxctl `image publish <image> --name N`; the UI's **Publish…** on a project image (with `publishImage`), the source shown as "published from project …". IM1 task 6 built: the Images page's **Upload image** (a disk image, or a kernel with its initramfs and command line, into a project the caller may `createImage` in; ranges of `max_range_bytes` with progress, three retries a range, then finish), **Resume upload…** on an uploading image (the same files, checked by size; only the gaps are sent), **Share…** on a project image (`shareImage`; projects of its tenant, keeping shares with projects the caller can't see), and a project image's project and shares under its name; deleting takes `deleteProjectImage` too; **Extract kernel** and **Retry** are not offered on project and uploaded images. The browser computes no sha256: the field is optional and glidex keeps the one it computes. IM1 task 5 built: `gxctl image upload <file> [--name] [--project] [--sha256] [--arch] [--kernel [--initrd] [--cmdline]] [--resume <id>]` (sha256 computed, ranges of `max_range_bytes` with progress, three retries a range, resume from what the server has), `gxctl image share <image> [<project>…]`, `image list` showing a project image's project and shares; `CreateImageUpload` takes the caller's default project when none is named. IM1 task 4 built: `CreateImageUpload` takes `kind` (disk or kernel; firmware refused), `initrd_size_bytes`, `initrd_sha256` and `cmdline`; `UploadInfo.kernel_bytes` marks where the kernel ends; finishing a kernel upload splits it, checks each digest and installs it as a pulled kernel (`install_kernel`); `upload::Finished` carries the result from the staging node. IM1 task 3 built: `CreateImageUpload` (`POST /projects/{p}/images/uploads`), ranges (`PUT /images/uploads/{id}`, REST only, `Content-Range`, 16 MiB at most), `GetImageUpload`, `FinishImageUpload`; Cedar `createImage` (disk.write, tenant-scoped); `ImageStatus::Uploading`, `ImageSource::Upload`, `Image.upload` (`images/upload.rs`; `VmManager::create_upload`, `upload_range`, `upload_state`, `finish_upload`); the cluster routes `/cluster/v1/uploads/{id}` and `…/finish` (servers only) for a staging node that no longer leads; the quota counts an open upload by its declared size; the image controller expires an upload 24 h after it started; finish runs the confined check (IM0) and installs the image where it was staged. IM1 task 2 built: the project quota `image_gib` (`Quotas`, `Usage`, `Delta`, the RPC `Quotas.image_gib` and `ProjectUsage.image_gib`, gxctl's `project quota` and admission caps, the UI's quota card and forms), 50 GiB when left out (records from before it too, and over the API as `networks` is), unlimited in an admission's cap unless set; its use is the stored size of the project's images. Nothing creates a project image yet, so nothing asks for it yet (task 3). IM1 task 1 built: `Image.project` and `shared_with`; `get_image_in` resolves a bare name to a cluster image or the project's own and `<project>/<name>` (project by id or by name in the tenant) to another's, and `get_image` without a project finds only cluster images by name; `project_image_name_free` (I2); Cedar `Image in [Cluster, Project]`, `readProjectImage`, `shareImage`, `deleteProjectImage`, `useImage`, `base.read-cluster-images`, `base.image-use`; VM and disk creates and a VM's kernel update resolve each image for their project (`image_for`) and use the id; `ShareImage` (`PATCH /images/{id}`, within the tenant); `ListImages` with `project`. No project image can be made yet (task 3). IM0 built: `glidex-image-check` (`images/check.rs`, binary `bin_image_check.rs`), the unit template `packaging/glidex-image-check@.service.in`, the polkit rule's new unit, the installer's `glidex-check` user and group (the control plane's unit in it), `runner::run_oneshot`; downloads go through it (`verify_and_install`), refusing also encryption and damaged qcow2 (`qemu-img check`). Settings `GLIDEX_IMAGE_CHECK` and `GLIDEX_IMAGE_CHECK_DIR`. |
| **Tests** | Since IM3: cluster test `a_needed_copy_is_kept_past_the_idle_time` (two nodes hold a kernel, a VM on the agent boots it: the server's copy is let go, the agent's stays ready and never idle for 8 s past the 2 s); `idle_copies_go_but_never_the_last` also reads the kept copy's `idle`; UI e2e (`image-copies.spec.ts`): *(idle)* on an idle copy only. I15's scope: `a_former_homes_volume_purges_its_deleted_clones_and_goes` now also holds a deleted linked disk on a second hyperstor datastore, whose clone and record stay when the home is cleared (it fails without the fix). IM3 task 4, IM3's acceptance, a cluster test (`a_kernel_from_the_home_boots_and_its_idle_copy_goes`, a server and an agent reaching a `shared-dir` home): a kernel and its initramfs uploaded into a project are kept in the home, the server's staging copy let go; a VM booting it on the agent, which never had it, waits with `ImageNotCached` while the home's initramfs holds other bytes, then launches with the agent's copy, filled from the home (its bytes checked) while no other node holds one; with the idle time at 2 s, the VM deleted, the agent's copy and files go, and the image stays ready in the home. IM3 task 3: cluster test `idle_copies_go_but_never_the_last` (the setting's default, range and keeping; two nodes holding a kernel nothing needs: one copy let go, the last kept, the image ready, one node's files left); gxctl `cluster_images_reads_its_flags`; the UI e2e for the card (`cluster.spec.ts`: 0 days refused, 3 saved with the home). IM3 task 2: cluster tests `firmware_and_kernels_are_kept_in_the_images_home` (a kernel with its initramfs and a firmware with its template get every file in the home, checked; the server's copies go; the agent fills every file from the home) and `a_kernel_and_its_initramfs_are_copied_from_a_peer` (fails without the fix: the copy never gets Ready). IM3 task 1: a cluster test (`a_vm_waits_for_its_firmware_with_image_not_cached`): the server holds other bytes than the firmware's digest, so the agent's fetch fails its check and the VM waits with `ImageNotCached`; with the right bytes the VM launches through the agent's copy within 25 s, inside the failed fetch's 30 s retry (the tests' 5 s resync would also queue it, so the test doesn't tell the two apart). It fails without the change (no `ImageNotCached`). I15: a unit test against the fake hyperstor, whose trash now holds clones (`a_former_homes_volume_purges_its_deleted_clones_and_goes`): the disk recorded once; its clone kept in the trash while the home stays; the home cleared, the clone purged, the volume and its row gone, the disk forgotten. It fails without the purge. The worker's release: a unit test (`a_linked_disks_worker_lets_its_copy_go_once_the_disk_is_made`), failing without the fix. The copies' fields: a unit test (`a_copy_shows_its_raw_digest_and_whether_it_was_converted`). IM2 task 5, IM2's acceptance, a cluster test (`an_uploaded_image_is_kept_in_the_home_and_used_from_it`, a server and an agent reaching a `shared-dir` home): an image uploaded into a project is staged and installed on the server; once its home copy is ready the staging copy goes and the image stays `Ready`; a disk made from it on the agent, which never had it, is `Ready`, the agent's copy holding the home copy's bytes, while no other node holds a copy. I14: a unit test (`a_raw_home_leaves_one_original_copy_and_goes_when_cleared`): of two original copies and a derived one, one original stays when the others are released, and stays when asked again; with the home cleared, the volume and its row go. IM2 task 4: a unit test against the fake hyperstor API and a file-backed `hsctl` (`home_hyperstor_tests`): the leader makes the volume with its `golden` snapshot and records its raw digest; a volume already there is read back and recorded; a node without a copy fills a derived qcow2 whose content is the image's; a volume that no longer holds the image fails the node's check and is refused as the home copy. IM2 task 3: a cluster test (`nodes_fill_their_copies_from_the_images_home`, a server and an agent reaching a `shared-dir` home): once the home copy of an image only the server held is ready, the server's copy goes and the image stays `Ready`; a copy asked on the agent is filled with the image's bytes while no node holds one. IM2 task 2: a cluster test (`every_image_gets_a_copy_in_the_images_home`): an image ready before the home was set gets its checked home copy, marked; the home moved, the new home gets one, the old one's stays (no longer marked) while a linked disk there exists, and goes once the disk is gone. IM2 task 1: a cluster test (`the_images_home_is_a_shared_datastore`): a node-local datastore and an unknown one refused, a shared-dir one set by name and kept by id, its deletion refused until the home is cleared; a security test: a project's editor can't read or set it, an image admin can't set one without a cluster but can clear it; gxctl's flags (unit); UI e2e (`cluster.spec.ts`, mocked cluster): the card offers only shared datastores and sets one. IM1 task 8, a cluster test of three servers (`an_upload_is_staged_on_its_server_and_published_by_a_link`): an upload started through a follower is staged on the leader; leadership moves to another server, which forwards the remaining range, the read of what came and the finish to the staging node; the image is checked and installed there only, and its copy recorded. Published through the new leader, which has no file, the cluster image's file is linked on the staging node (same inode), its copy recorded `Ready`, and the leader never marked it `Missing`. A range and a read sent to the third server, which neither leads nor stages, reach the staging node (a follower forwarded no `Content-Range` before; it does now). Deleting the project image then leaves the published image `Ready`, with its file and copy. A security test on one host: a published image whose link isn't made yet is linked when its project image is deleted, before that image's files go (it failed before the fix). IM1 task 7: a unit test: a published image's file is a link of the project image's (same inode), survives the project image's file going, is linked again where missing, and is refused for a name any image has, a cluster image and an image not ready; a security test: a project's editor can't publish (`403`), an image admin who can't read the image doesn't find it (`404`), taken names are `409`, an image admin who can read it publishes a `Ready` cluster image of the same digest that another project then reads by name, while the project image stays its project's; a cluster image isn't published again. UI e2e: publishing from the row, its own name refused first. IM1 task 6: UI e2e (`image-upload.spec.ts`): an image uploaded into a project from the page is listed `Ready` in it, shared with another project from its row and deleted; an upload started over the API is resumed from its row, a file of another size refused first. IM1 task 5: a unit test of reading ranges across a kernel and its initramfs and of skipping received ranges; `gxctl image upload` against a server has no test. IM1 task 4: a kernel and its initramfs uploaded as one, finished into a `Ready` kernel image with its release, command line and initramfs digest; a wrong initramfs digest fails it; firmware, and an initramfs without a kernel, are refused. IM1 task 3: unit tests of merging ranges and finding gaps, and of `Content-Range`; a security test on a host without a cluster: an editor starts an upload, sends ranges out of order, reads what came, can't finish with a gap, is refused a range past the end or of the wrong length, finishes into a `Ready`, verified qcow2 image made from a raw one and makes a disk from it by name; another user can't send bytes; a cluster image's name, a wrong digest (the image `Failed`) and an upload over the quota are refused. IM1 task 2: unit tests of the quota's default, of a record without it, and of an upload over it (`overruns`). IM1 task 1: a unit test of names (bare, `<project>/<name>`, by id, from another project, the free-name rule); a security test: a project image is listed and read only in its project, can't be used by another project by id, `project/name` or bare name until shared, is shared only by its project's editors, only within the tenant and only as a project image, is then listed with `?project=` and used by `project/name`, and isn't deleted by another project's editor. IM0: unit tests of the check on crafted images (a qcow2 taken as it is; a raw image converted into the prepared output; refused: a backing file, an external data file, encryption, over the size limit, a damaged qcow2), of the result's size limit and of the work directory's cleanup; the binary on work directories (convert, refuse a backing file, answer a tool's failure); the oneshot unit through a real systemd, the user's manager (ignored by default: `image_check_unit_tests`, passed on a dev host 2026-12-07); the installer's rendered unit and its sandbox lines, the groups, the polkit rule, the user's creation and removal. On a host: **pass** (the test cluster, 2026-12-07, glidex `461ad62` on the leader only, where a cluster's downloads run): the installer made the `glidex-check` user and group, the binary, the unit and the polkit rule, and put the control plane in the group. A catalog image pulled under a new name ran through `glidex-image-check@<id>` (as `glidex-check`, with no network and only its work directory writable; `Result=success`), went `ready`, and was installed read-only as the control plane's file, with the work directory removed. `systemd-analyze security` rated the unit 0.5, "SAFE". The test image was deleted afterwards. |
| **Not yet** | I15's fix (#904) on a host: not run yet (its check failed on the scope, below). IM3's idle step on a host: a follower's idle copy let go while another node keeps one was seen only by its outcome, not in a log (the results below); IM3 with a `shared-dir` home on a host (the test cluster has none). A deleted linked disk recorded before `linked_disk_datastores` has no datastore: a former home's volume doesn't purge its clone (it is purged when the image is deleted, or by hyperstor after its grace). A linked disk made and deleted between two of the leader's rounds on its image isn't recorded, and its clone then holds the volume until the trash lets it go (S24). IM0 on a host: a raw image's conversion and the refusals (covered by unit tests on crafted images only). `qemu-img` on an image after its check (a disk's overlay, hyperstor's conversion to raw) still runs as the control plane's user, on a file the check passed. A pull cancelled while its check runs removes the work directory, but doesn't stop the unit, which ends on its own. Task 3: the staged files of an expired or deleted upload stay until the next upload starts on that node. Task 6: the browser itself isn't run against a cluster (the UI e2e runs one control plane); its REST calls are task 8's test's. The page doesn't compute a sha256, so an upload from it is checked only for its format unless one is pasted. IM2 task 4: the API doesn't show a copy as derived; a linked disk on the hyperstor home still needs its worker's copy of the image file before it is cloned from the volume (after task 3 lets that copy go, the worker converts one from the volume first). IM2 task 3: a node that doesn't reach the home, filled through one that does, has no test; a home copy is made only by a node holding the file or reaching a former home's copy (an image whose only holder doesn't reach the home gets none, and its copies stay). IM2 task 5. IM4. |


The `hyperstor` home's host check (§14, task 5), on the four-node test
cluster (three servers, one agent) with a hyperstor datastore as the
home; full log in glidex-apex:

| Date | Build | Check | Result |
|---|---|---|---|
| 2026-12-13 | `a3ebfc7` | 1. Home set: each disk image gets its volume with `golden`; volumes left by earlier linked disks taken over | **pass** |
| 2026-12-13 | `a3ebfc7` | 2. An upload on the leader: staging emptied, the volume made; the leader's copy kept as I14's original | **pass** |
| 2026-12-13 | `a3ebfc7` | 3. A follower that never had the image fills a derived copy from the volume | **pass** |
| 2026-12-13 | `a3ebfc7` | 4. A linked disk on the home; a VM on another server boots from it | **pass** |
| 2026-12-13 | `a3ebfc7` | 5. One ready copy of the original bytes per image | **pass**. Copies released on servers that were a linked disk's worker stayed `releasing`: fixed in #848 |
| 2026-12-13 | `a3ebfc7` | 6. Home cleared: images stay `Ready` with an original copy; volumes go | **pass** after a hand purge: a deleted linked disk's clone in the trash held the test image's volume (I15) |
| 2026-12-13 | `a3ebfc7` | 7. The test image deleted: rows, copies and files go | **pass** |
| 2026-12-14 | `58ba07a1` | After #848 installed: the copies stuck `releasing` go; step 5 read again from the API (one ready original per image, none `derived`) | **pass** |

I15's and IM3's host checks, on the same cluster, glidex `70920016`
(main at #891) on all four; full log in glidex-apex. The cluster has no
`shared-dir` datastore, so IM3's was run without a home: a node fills
its copy from a peer.

| Date | Build | Check | Result |
|---|---|---|---|
| 2026-12-16 | `70920016` | I15: a hyperstor home set; a linked disk from an image on it, deleted (its clone in hyperstor's trash, grace 24 h); the home cleared | **fail**: the check's clone was purged by glidex when the home was cleared, and every image volume went at once, the images staying `Ready` with a node copy. But a deleted linked disk of the same image on another hyperstor datastore was purged too, ahead of its grace: fixed in #904 (a former home's volume purges only its own datastore's clones) |
| 2026-12-16 | `70920016` | IM3: a VM booting a kernel (with its initramfs) on a server that never had it | **pass**: `DisksReady=False`, `ImageNotCached` for 0.4 s while the server filled its copy from the one holder, both files matching the image's digests; the VM ran with that copy and the guest booted its kernel |
| 2026-12-16 | `70920016` | IM3: the VM deleted, `cache_idle_days` 1: the server's copy marked idle and let go, the holder's kept | **pass, not as written** (read 2027-01-01). The server's copy was marked idle at 2026-12-17 16:06:18, a day after its VM went, and was kept, as the last one. The copy let go was the other holder's: nothing there had needed it since its control plane started about six hours earlier, so by the code its day ended first, while the server's copy was still ready. That order is inferred: that node's log no longer goes back so far. The image stayed `Ready` with one copy. The setting was changed to 3 days by someone else on 2026-12-22, and left so |

## 16. References

- OpenStack Glance's image import and the `qemu-img info` limits Nova and
  Glance apply to untrusted images (CVE-2015-5162).
- qcow2's backing files and external data files (`data-file`).
- RFC 9110 `Content-Range` for resumable uploads.
