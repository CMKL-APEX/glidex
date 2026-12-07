# Extensions

Status: **draft**; nothing built. Decisions E1–E11 settled by the owner
on 2026-12-07 (E2 leaving room for sandboxed Wasm later); §9 keeps the
questions still open. Builds on [26-apps.md](26-apps.md) (applications above the
core), [29-workload-identity.md](29-workload-identity.md) (identities for
machines), [11-security.md](11-security.md) (Cedar), [18-grpc.md](18-grpc.md)
(the API and its compatibility rules) and [24-storage.md](24-storage.md)
(the driver trait and the CSI adapter, milestone S7).

People want to build on glidex (Kubernetes on its VMs, a container
service, a partner's controller) and to put something else behind one
of its components (another storage system, another network backend).
Today every implementation is compiled into glidex, and the only design
for anything outside it is the apps layer of
[26-apps.md](26-apps.md), which is not built.

This document says how glidex can be extended without loosening its
security, and in what order. In short:

- **Extensions talk to glidex; glidex loads none of their code** (a
  sandboxed Wasm hook may come later, E2). There are two kinds: *clients* of the public API (controllers, applications,
  Kubernetes integrations) and *providers* (out-of-process
  implementations of a component behind a versioned protocol).
- **Every extension is a principal**: its own identity, its own Cedar
  rights, audited as itself.
- **What clients need first** is in the core already planned by
  26-apps.md A0, plus a watch that can resume.
- **The first provider protocol is storage's**, because its trait is
  already shaped like CSI and two of its drivers already work outside
  the control plane's process.

## 0. What exists (2026-11-28)

**The API** ([18-grpc.md](18-grpc.md)): one proto source served as REST,
gRPC, gRPC-Web and Connect, in versioned packages (`glidex.<area>.v1`,
G-D7), with `buf breaking` against `main` in CI. `WatchService.Watch`
lists then watches VMs, disks, images, networks, nodes, imports,
clusters, policies and datastores, filtered by the caller's rights; it
ends with `expired` and the client reconnects for a fresh snapshot (no
resume). Resources carry a `version` for optimistic concurrency.

**Identities for machines:** service-account tokens
(`CreateToken`, [11-security.md](11-security.md) §7), workload federation
(an external JWT exchanged for a service-account token,
[19-tenancy.md](19-tenancy.md) D26, D48, D50; a Kubernetes service account
is one of the issuers), a VM's service account and tokens from the
metadata endpoint ([29-workload-identity.md](29-workload-identity.md),
WI0–WI1b-1 built), and site Cedar policies written at run time
(`PUT /authz/policies/{id}`).

**Components behind traits** (all compiled in; the implementation is
chosen per record):

| Component | Trait | Implementations | Out of the control plane's process today |
|---|---|---|---|
| Hypervisor | `HypervisorDriver` (`hypervisor/mod.rs`) | Cloud Hypervisor, QEMU, Pylon | The VMM runs under `glidex-vm-shim`; the driver itself is in-process |
| Storage | `StorageDriver` (`datastore/mod.rs`), CSI-shaped ([24-storage.md](24-storage.md) S1) | `dir`/`shared-dir`, `lvm`, `hyperstor` | `lvm` through `glidex-stord`'s socket, `hyperstor` through `hsctl` and `hyperstor-vhost`'s socket, each its own protocol |
| Network | `Backend` (`glidex-dpu`), `DpuChassis` (`glidex-netd`) | Host OVS, DPU | `glidex-netd` and the DPU agent, each its own protocol |
| Directory sync | `directory::sync::Source` | Google | No |
| Scheduler, metering, images | none | built in | No |

Pylon was added as a third hypervisor by extending the trait
([30-pylon.md](30-pylon.md)): the precedent for a new implementation
today is a PR to glidex.

**Not there:** labels on anything but nodes, owners, `user_data`, fixed
and allowed addresses, disk hot-plug (all 26-apps.md A0; hot-plug is
also #685), a resumable watch, outbound notifications, custom resources
(`AppInstance` is designed, not built), load balancers, a metrics
endpoint, a client library in any language but Rust and TypeScript, and
any protocol for an outside implementation of a component.

## 1. Scope

- **In:** the kinds of extension and the boundary of each (§2, §3); what
  the core adds for API clients (§4); provider protocols, their
  registration, security and conformance tests (§5); where Kubernetes
  and containers fit (§6); the order of the work (§10).
- **Designed elsewhere:** applications, their descriptors and the apps
  service ([26-apps.md](26-apps.md)); third-party application controllers
  (26-apps.md §6.4), whose trust model §7 sketches; long operations a
  controller follows ([34-operations.md](34-operations.md)).
- **Out:** shared libraries and scripts loaded into glidex's processes
  (E2); running glidex on
  Kubernetes (glidex runs Kubernetes, not the reverse); a marketplace.

## 2. Decisions

E1–E11 settled by the owner on 2026-12-07; E12 proposed the same day.

| # | Topic | Decision | Why |
|---|---|---|---|
| E1 | Kinds of extension | Two: **clients**, which use the public API (controllers, applications, Kubernetes integrations, automation), and **providers**, which implement a component (storage, network, a hypervisor) as a separate process behind a versioned protocol that glidex calls. | Each has one clear boundary: the API for clients, the provider's socket for providers. |
| E2 | No native code in glidex's processes | glidex loads no shared libraries, scripts or expression languages from extensions into the control plane, netd or the shim. **Sandboxed Wasm may come later** for small hooks (scheduler scoring, say), with its own design, when a concrete need appears: a module would get only the data glidex passes it, no host calls, I/O or clock, bounded fuel and memory, and glidex would check its answer. Until then, site Cedar policies are the only operator-written logic glidex evaluates. | Code in the control plane's process passes every Cedar check and can read sealed data and the store; in netd it is root. A separate process can be confined, restarted and audited; a Wasm module without host calls can be bounded too, which is why the door stays open for it alone. |
| E3 | Extensions are principals | A client authenticates as a service account (by workload identity or federation where it runs in a VM or a Kubernetes cluster, so no long-lived token), with Cedar rights granted for what it does. A provider is a Unix user named in its registration, identified by `SO_PEERCRED` on its socket. Every change an extension makes is audited under its identity. | Least privilege and accountability without a new mechanism. |
| E4 | Provider protocols | One gRPC protocol per component kind, in `glidex-api` as `glidex.provider.<kind>.v1`, under the same `buf` lint and breaking checks as the public API. A connection starts with `Hello`: the protocol's version and the provider's features. glidex refuses a major version it doesn't know and uses only features both sides list, as with `hyperstor-vhost`'s `hello` (live_migration, standby_hold). | One versioned contract instead of a private protocol per daemon; providers and glidex upgrade independently. |
| E5 | Registration | An operator registers a provider per node (`provider` records: name, kind, socket path, Unix user). A datastore, network backend or hypervisor type names the provider it uses. Sockets live under `/run/glidex-providers/<name>/` (apart from netd's `/run/glidex`, as `glidex-stord` keeps its own), owned by the provider's user and group `glidex`; glidex checks the peer's uid against the registration on each connection. | No provider runs because a file appeared; operators decide what runs on their hosts. |
| E6 | Traits stay | The in-tree traits stay. An `external` implementation of each trait speaks the provider protocol, so the control plane needs no other change. In-tree implementations move behind the protocol only when that gains something (a crash kept out of the control plane, a separate release). | Adding the protocol doesn't rewrite working drivers. |
| E7 | Conformance | Each protocol comes with a conformance suite in the repository (`glidex-provider-tests`): the calls, their order, idempotency, errors and features, run against the in-tree implementations in CI and runnable by any provider's author. | A provider is "supported" when it passes the suite, not by review of its code. |
| E8 | Storage first | The first protocol is storage's: the `StorageDriver` calls (CSI's controller and node split, 24-storage.md S1), with staging a volume behind a vhost-user-blk or file path as the node side. | The trait is already CSI-shaped, `lvm` and `hyperstor` already work over sockets, and storage vendors are the likeliest outside implementers. |
| E9 | Order of the others | A hypervisor provider comes after storage, building on the shim (the shim already parents the VMM and speaks a socket protocol). The network comes last: netd is root and owns the datapath, so a network provider needs its own design. Directory sync sources stay in-tree. | Risk grows from storage to the network. |
| E10 | Watch resumes | `Watch` gets a `revision` on each event and a `since_revision` on the request; a reconnect within the server's history window gets only what changed, and one outside it gets a fresh snapshot, as today. | Controllers (apps, Cluster API, peer pods) reconnect constantly; a full snapshot each time doesn't scale. |
| E11 | No webhooks in the core | The core makes no outbound calls to extensions: no notification webhooks, no admission webhooks, no conversion webhooks. Notifications are a client that watches. Admission is Cedar (site policies) and schema validation. | An outbound call from the core to tenant-written code is a request-forgery and availability risk inside the control plane. |
| E12 | Image sources (*proposed 2026-12-07, not settled*) | A second provider kind, **`image_source`**, fetches images from systems glidex doesn't know (OCI registries, S3 buckets, OpenStack Glance, another glidex). It only resolves a reference and streams bytes (§5.3); glidex hashes, checks and converts them, and writes the image to its datastore, as for a URL download. Image records, Cedar and quotas stay in the core ([36-image-service.md](36-image-service.md)). | A bad source can hand over bad bytes and nothing more, and glidex's checks already assume untrusted bytes; new sources need no core code. |

The decision not to have kinds defined at run time (CRDs) is
[26-apps.md](26-apps.md) A12.

## 3. The boundary of each kind

```
  clients (apps, Cluster API, peer pods, CI)            providers (storage, later VMM)
      │  public API: REST / gRPC, token from              ▲  glidex.provider.<kind>.v1
      │  workload identity or federation                  │  Unix socket, SO_PEERCRED
      ▼                                                   │
  ┌─────────────────────────── glidex ────────────────────┴──┐
  │  Cedar on every call · audit · quotas · watch             │
  │  control plane ──► traits ──► in-tree impls │ external ───┘
  └───────────────────────────────────────────────────────────┘
```

| | Clients | Providers |
|---|---|---|
| Runs | Anywhere: a VM, a Kubernetes cluster, `glidex-apps` | On each node that uses it, as its own Unix user |
| Calls | glidex's public API | Nothing in glidex; glidex calls it |
| Identity | A service account (E3) | A registered Unix user (E5) |
| Limits | Cedar, quotas, its project | The protocol: it sees only the volumes, ports or VMs glidex hands it |
| Can break | What its rights allow, in its projects | The resources it serves (a provider's datastore), not glidex |

## 4. For clients

What a controller built on glidex needs, beyond what exists:

1. **26-apps.md A0:** labels and annotations with selectors on list and
   `Watch`, owners and finalizers, `user_data`, fixed and allowed
   addresses, disk hot-plug (#685).
2. **A resumable watch** (E10).
3. **The API from Go.** Cluster API's providers, the Kata
   cloud-api-adaptor's providers and most Kubernetes controllers are
   written in Go, so the glidex code in them (26-apps.md §9, §9.1) calls
   the API from Go. Whether glidex publishes a Go client for that, or
   those programs generate their own from the protos, is §9 question 5.
4. **Long operations** that can be followed by id and watched
   ([34-operations.md](34-operations.md)), for migrations and disk
   moves a controller starts.
5. **Metrics:** a Prometheus endpoint (13-metering.md lists it as later),
   for autoscalers and dashboards. Not needed by the first clients.

Applications on the apps layer get the rest from 26-apps.md: a generic
`AppInstance` for their state, a service account per instance, and the
Apps UI.

## 5. Providers

### 5.1 The protocol

- gRPC over a Unix socket, one per provider per node.
- `Hello` first: `protocol` (major.minor), `features` (strings), the
  provider's name and build. glidex records them on the node's row for
  that provider, as it records `hyperstor-vhost`'s today, and checks
  (§5.2) refuse a provider without a feature a request needs.
- Calls are idempotent and keyed by glidex's ids (a volume's id, a
  VM's), so glidex can retry after a crash on either side. Long calls
  return an operation to poll.
- Errors are gRPC codes with a reason glidex shows as is.
- Secrets a provider needs (a storage array's login) go to it by its own
  configuration, never through glidex's API or the protocol.

### 5.2 Storage (first)

The calls follow the `StorageDriver` trait, and CSI's names where they
match: `CreateVolume`, `DeleteVolume`, `CloneVolume`, `ExpandVolume`,
`CreateSnapshot`, `DeleteSnapshot` (controller side), and
`StageVolume`, `UnstageVolume`, `VolumeStats` (node side), where staging
answers a vhost-user-blk socket or a file or block path for the VMM.
Features name optional calls and properties (`snapshots`, `clone`,
`shared`, `live_migration`, `standby_hold`). A datastore of driver
`external` names its provider; placement uses the topology the provider
reports, as for `hyperstor`.

The CSI adapter (24-storage.md milestone S7), if its gate is ever met, is
a provider that bridges this protocol to CSI plugins, outside the
control plane, instead of code in `glidex-stord` (§9 question 3,
settled).

For images ([36-image-service.md](36-image-service.md)) the protocol has
two more calls:

- `ImportVolume` (controller side): a new volume filled from a byte
  stream glidex sends, sparse-aware, ending with the stream's length and
  sha256 for the provider to confirm. An image's copy on a block
  datastore is made this way.
- `StageFile` (node side): a volume's bytes written to a file in the
  node's image cache that glidex names, for what a hypervisor needs as
  a file (firmware, kernels, initramfs). glidex checks the file's sha256
  against the image's before it uses it.

### 5.3 Image sources (E12)

- `Resolve(ref)` answers what the reference names: size, the digest the
  source vouches for (if any), format (`qcow2`, `raw`, an OCI disk
  artifact), architecture and a display name.
- `Fetch(ref, offset)` streams the bytes from an offset, so a download
  resumes.
- A caller names the source and the reference when pulling
  (`POST /images {"source": {"provider": "oci", "ref": "…"}}`), which
  needs `useImageSource` on the provider's record.
- glidex treats everything as untrusted: it computes the digest itself,
  compares it with the one the source vouches for, and runs the same
  checks and conversion as for any download ([36-image-service.md](36-image-service.md) §6).
- Credentials for private registries belong to the provider's own
  configuration in v1 (an operator's mirror); credentials per tenant are
  36-image-service.md §12 question 3.

### 5.4 Security

- A provider sees only the calls for its own datastores; it can't call
  glidex.
- glidex treats a provider's answers as untrusted input: paths must be
  under the provider's directory or a socket it owns; sizes and ids are
  checked.
- A provider runs confined by its systemd unit (its own user, no new
  privileges, only the devices and paths it needs); the operator guide
  gives a template.
- A crashed or hung provider fails its own calls with a timeout;
  glidex's other datastores and the VMs already running are unaffected
  (a staged vhost-user socket outlives a provider restart only if the
  provider keeps it, a feature it reports).

## 6. Kubernetes and containers

Each is a client (E1) and is designed in 26-apps.md:

| What | How | Where |
|---|---|---|
| Kubernetes clusters on glidex VMs | Cluster API provider, management cluster, cloud controller, CSI driver | 26-apps.md §9, A3 |
| Pods as their own glidex VMs | Peer pods: Kata's remote hypervisor and the cloud-api-adaptor, with a glidex provider in the adaptor | 26-apps.md §9.1, A5 |
| Containers without Kubernetes | A container app: one small VM per container group | 26-apps.md §9.2, A6 |

In every case the VM is the boundary between tenants: glidex runs no
container runtime on its hosts.

## 7. Third-party controllers (sketch)

26-apps.md §6.4 defers out-of-process application controllers until
first-party applications have shaped the interface. The trust model
they will need, in the terms above:

- An operator registers a third-party `App` (its descriptor and the
  identity its controller runs as); nobody else can.
- The controller runs in a VM in a system project and authenticates by
  workload identity; it may impersonate only service accounts owned by
  instances of its own `App`.
- Its descriptor's `permissions` cap what any instance can do; a
  creator still needs those permissions (26-apps.md A4).
- Whether descriptors are signed, and by whom, is §9 question 4.

## 8. Security considerations

- No extension's native code or scripts run in a glidex process (E2);
  the trusted base stays glidex's own code and the operator's Cedar
  policies, and a later Wasm hook would be bounded by its sandboxing.
- Clients are confined by Cedar and quotas to their projects; tokens are
  short-lived and obtained by workload identity or federation (E3).
- Providers are named by operators per node, identified by uid, and
  see only their own resources (E5, §5.4).
- The core never calls out to an extension (E11).
- An extension's every change is in the audit log under its own
  identity.

## 9. Open questions

1. *Settled (2026-12-07):* **E2** leaves room for sandboxed Wasm hooks
   later, with their own design; no shared libraries or scripts.
2. *Settled (2026-12-07):* **storage first (E8)**.
3. *Settled (2026-12-07):* **the CSI adapter (24-storage.md milestone
   S7) is a provider**, if its gate is ever met, not code in
   `glidex-stord`.
4. **Third-party descriptors:** signed by their publisher and checked
   at registration, or trusted because an operator registered them.
5. **Go access to the API (under review).** Who needs it: the Cluster
   API provider (26-apps.md A3) and the glidex provider in the
   cloud-api-adaptor (A5), both Go by their ecosystems. The choices:
   - *Nothing published:* each program generates Go code from the
     protos itself (the protos need `go_package` options, a small
     change) and writes its own authentication.
   - *Generated stubs:* glidex's CI generates and publishes Go
     packages from the protos; still no authentication helpers.
   - *A client:* stubs plus what every caller otherwise rewrites:
     tokens from workload identity or federation and their refresh,
     the server's CA, retries, resuming a watch.
   - *REST only:* Go programs call the REST API with an HTTP client.

   Nothing needs this before A3, so it can be decided when the Cluster
   API provider is written.

## 10. Milestones

| # | Scope | Needs | Acceptance |
|---|---|---|---|
| **X0** API for controllers | Resumable `Watch` (E10); 26-apps.md A0 is its own milestone; Go access as §9 question 5 settles it | | Unit and cluster tests of resume inside and outside the window |
| **X1** provider framework and storage | `glidex.provider.storage.v1`, `Hello`, `provider` records and registration, the `external` storage driver, the conformance suite, an example provider (the `dir` driver run out of process) | | The suite passes against `dir`, `lvm`, `hyperstor` and the example; a VM boots from a disk on the example's datastore, and the disk is grown and deleted through it |
| **X2** third-party controllers | §7, with 26-apps.md A4 | 26-apps.md A3 | Its own design |
| **X3** hypervisor provider | E9 | X1 | Its own design |
| **X4** image sources | E12, §5.3; an example source for OCI disk artifacts | X1, 36-image-service.md IM1 | A VM boots from an image pulled through the example source; a source answering a wrong digest, a backing file or an oversized image is refused |

## 11. Status

| | |
|---|---|
| **Spec \| Code** | Nothing built. |
| **Tests** | None. |
| **Not yet** | Everything. Open: §9 questions 4 and 5; E12 not settled. |

## 12. Changes to other specs (on acceptance)

- **18-grpc.md:** `revision` and `since_revision` on `Watch`; the
  `glidex.provider.*` packages.
- **24-storage.md:** driver `external`; `ImportVolume` and `StageFile`
  for images. §12.2's note that the CSI
  adapter is a provider is in this PR.
- **11-security.md:** provider registration (`registerProvider`, for
  operators); `SO_PEERCRED` on provider sockets.
- **05-installer.md:** "no plugins" stays true of the installer; it
  creates `/run/glidex-providers/`.
- **26-apps.md:** A12 and §9.1–§9.2 (this PR).

## 13. References

- Kubernetes CSI, CNI and CRI: interfaces between an orchestrator and
  out-of-process implementations, versioned and with conformance tests
  (`csi-sanity`).
- Kubernetes' resource-version watch and its "too old" answer (E10).
