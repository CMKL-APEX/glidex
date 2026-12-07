# Managed applications

Status: **draft** (proposal); nothing implemented. Builds on
[29-workload-identity.md](29-workload-identity.md), which comes first, and
extends [03-data-model.md](03-data-model.md), [11-security.md](11-security.md),
[09-networking.md](09-networking.md) and [07-web-ui.md](07-web-ui.md). §13 lists the
changes other documents need once this is accepted. How applications fit
among glidex's other extensions (API clients and providers) is in
[35-extensions.md](35-extensions.md).

Users ask for software installed **inside** glidex VMs and run for them:
a Kubernetes cluster first, PostgreSQL next, more later. Each of these is
a set of VMs, disks and networks plus software configured in the guests
and kept running: created, scaled, upgraded, backed up, deleted.

Glidex's core knows VMs, disks, images, networks, projects, quotas and
who may do what. It should not learn what a Kubernetes control plane or
a Postgres replica is: every application added to the core makes it
larger, slower to change and harder to secure, and each would need its
own UI pages. This document keeps the core generic and adds
applications as a **layer above it**:

- **The core** gains a few generic building blocks every application
  needs and that are useful without any (§4): labels, owners,
  user-data, fixed addresses, disk hot-plug, and two opaque resource
  kinds, `App` and `AppInstance`.
- **The apps service** (`glidex-apps`), a separate process like the web
  UI, runs each application's controller. A controller turns an
  instance's spec into VMs, disks and networks through the public API,
  as the instance's own service account, and reports status.
- **The web UI** gets one generic **Apps** area that renders every
  application from its descriptor: a create form from its JSON Schema,
  its status, outputs and actions. Adding an application adds no UI
  code.

## 1. Scope

- **In:** the layering (§2, §3); the core additions (§4); the `App`
  descriptor and `AppInstance` resource (§5); the apps service, its
  identity and controllers (§6); the Apps UI (§7); the first two
  applications: single-VM PostgreSQL as the pilot (§8) and Kubernetes
  (§9).
- **Later, designed for:** highly available PostgreSQL; applications
  built on the Kubernetes app (operators in its clusters); pods run as
  their own glidex VMs (peer pods, §9.1); a container app without
  Kubernetes (§9.2); third-party applications with out-of-process
  controllers (§6.4).
- **Out:** object storage (backups go to an S3-compatible store the
  tenant brings, §8); a marketplace or billing per application
  (instances' VMs are metered as VMs, 13-metering.md); load balancers
  (a 09-networking.md item, which the Kubernetes app will use once it
  exists).

## 2. Decisions

| # | Topic | Decision | Why |
|---|---|---|---|
| A1 | Layering | The core has **no application-specific code**. Applications live in `glidex-apps`, which uses only the public API (gRPC), and could run on another host. | The core stays small and generic; an application's bug can't break VMs; applications ship on their own schedule. |
| A2 | Instances are core resources | An application instance is an **`AppInstance`**: a generic, project-scoped core resource with an opaque `spec` and `status` (JSON), validated against its `App`'s JSON Schema. The core gives it what every resource has: Cedar, tenancy, audit, events and watch. | The CRD pattern: authorization, audit, quotas, the UI and gxctl work for every application without the apps service reimplementing them, and the core still knows nothing about what a spec means. |
| A3 | Descriptors | Each application is an **`App`** record: name, versions, JSON Schema of the spec, UI hints, status fields, outputs, actions, the permissions its instances need, and a resource estimate (§5.1). The apps service registers its applications' descriptors; operators enable them per cluster. | The UI and gxctl render any application from data. |
| A4 | Instance identity | Creating an instance creates a **service account owned by it** in its project, with the descriptor's permissions. The creator must hold those permissions (as when creating a token with roles), so an application never escalates. The apps service acts **as that service account**, through short-lived tokens it obtains by impersonation (A5); no instance secret is stored. | Every change an application makes is authorized, audited and quota-checked as that instance, within its project. |
| A5 | The apps service's own identity | `glidex-apps` runs as its own Unix user and is identified on `api.sock` by `SO_PEERCRED` (11-security.md D5), like the web UI. Its only rights are writing instances' `status`, registering descriptors, and **`impersonateServiceAccount`** on service accounts **owned by an `AppInstance`**, for 15 min tokens. Off-host it authenticates with workload identity (29-workload-identity.md). | No long-lived secret anywhere; a compromised apps service reaches only applications' projects, as those instances. |
| A6 | Owners and protection | Resources an instance creates carry an **owner** (`{kind: AppInstance, id}`) and the label `glidex.io/app-instance`. Deleting the instance deletes what it owns (a finalizer). Changing or deleting an owned resource directly needs **`overrideManaged`**, which base policies give only to project administrators; the UI shows *Managed by …* and locks the controls. | Users see what belongs to an application and don't break it by hand; an administrator can still repair it. |
| A7 | Guest configuration | Controllers configure guests with **`user_data`** (cloud-init, merged with the generated seed) and give guests **workload identity** for anything they must call. User-data never carries secrets. | Works with stock cloud images; no secret on a guest's disk or in a seed image. |
| A8 | Secrets for people | Credentials an application must show its users (a database password, a first kubeconfig) are **sealed outputs** of the instance: stored sealed with the directory's data key (19-tenancy.md §13), shown only with **`readAppSecrets`**, every read audited. Where a guest system can trust the directory instead (Kubernetes' OIDC authentication, after T6), it does, and there is no secret to show. | Few secrets, each read on purpose and recorded. |
| A9 | Quotas | An instance's VMs, disks and addresses count against its project's quotas like any others. The descriptor's estimate is checked before creating, so a create that can't fit is refused at once instead of failing halfway. | No new quota system. |
| A10 | First applications | **Single-VM PostgreSQL** first (§8): small, and it exercises every part. Then **Kubernetes** (§9). | Prove the layer on something simple before the hard one. |
| A11 | Kubernetes approach | A **Cluster API infrastructure provider** for glidex, run in a management cluster the apps service operates, with the kubeadm bootstrap and control-plane providers (§9). | Creation, upgrades, scaling and node repair come from the Kubernetes ecosystem's standard machinery (as OpenStack Magnum's Cluster API driver and Rancher do) instead of being rewritten here. Decided for now (§12); our own kubeadm controller stays the fallback if running a management cluster proves too costly. |
| A12 | No kinds defined at run time | `AppInstance` is the only generic resource. Nobody, operators included, defines new resource kinds at run time (Kubernetes' CustomResourceDefinitions); an application keeps its state in its instances' `spec` and `status`, and a descriptor's `schema_version` (§5.1) changes it. *Proposed (2026-11-28), not settled.* | A kind defined at run time would need Cedar actions and entity types added at run time, or policies loose enough to hide mistakes; could fill the replicated store that VMs depend on; and with several schema versions would need the core to call conversion code (35-extensions.md E11). Who wants arbitrary kinds has them in a Kubernetes cluster on glidex (§9). |
| A13 | Pods as VMs | Pods that must not share a kernel run as **their own glidex VMs** through **peer pods**: Kata Containers' remote hypervisor and the Confidential Containers cloud-api-adaptor, with a glidex provider in the adaptor (§9.1). Not virtual kubelet, which would rebuild pod networking, Services and `exec` itself; not Kata nested in the worker VMs, whose VMs glidex wouldn't see. *Direction chosen 2026-11-28; a prototype (A5) measures it before it is settled.* | Kubernetes keeps its own pod semantics (CNI, Services, NetworkPolicy, logs, exec, Secrets) because a worker node still owns the pod; each pod VM is a glidex VM with glidex's quotas, metering, audit and isolation. |

## 3. How the pieces fit

```
  user ── UI / gxctl / API ──► core: AppInstance (spec)        App (descriptor)
                                  │ watch                         ▲ register
                                  ▼                               │
                           glidex-apps  ── impersonates the instance's service account
                              │  controller for that App
                              ▼
                           core API: VMs, disks, networks (owned, labelled)
                              │  user_data + workload identity
                              ▼
                           guests: Postgres / Kubernetes nodes
                              │  status, outputs
                              ▼
                           AppInstance.status ──► UI
```

1. A user creates an instance (`POST /projects/{p}/app-instances`) with
   an `app`, a `version` and a `spec`. The core validates the spec
   against the descriptor's schema, checks quotas against the estimate,
   creates the instance and its service account, and records an event.
2. The apps service, watching `APP_INSTANCE`, sees it and runs that
   application's controller as the instance's service account.
3. The controller creates owned resources and reports progress in
   `status` (conditions, outputs). The UI shows it as it changes.
4. Changes to the spec (scale, upgrade) and actions (back up now) are
   reconciled the same way. Deleting the instance runs the controller's
   teardown, then the owner finalizer removes anything left.

## 4. Core additions

Each is generic and useful without applications.

| Addition | What | Notes |
|---|---|---|
| **Labels and annotations** | `labels` (`map<string,string>`, selectable) and `annotations` (not selectable) on VMs, disks, networks and app instances; `label_selector` on their list calls and on `Watch`. Keys `prefix/name`; the `glidex.io/` prefix is reserved. | Today only cluster nodes have labels. |
| **Owners** | `owner {kind, id}` on VMs, disks and networks; an owner finalizer deletes owned resources with their owner; `overrideManaged` (A6). | Generalizes the VM-owned root disk (10-images.md §7, `vm.owned-disk`). |
| **`user_data`** | A VM field (≤ 64 KiB) with cloud-init user-data, merged with the generated seed as a second MIME part, so credentials, growpart and networking still apply. Readable by whoever can read the VM: never a secret. | Today a custom seed needs a host path (`cloud_init_path`, `useHostPath`). |
| **Fixed addresses** | `ipv4` on a VM's network attachment: an IPAM reservation of that address (refused if taken or outside the network). | Stable endpoints for databases and control planes. |
| **Allowed addresses** | `allowed_addresses` on a NIC: extra addresses (and prefixes) the port may use, for in-guest failover (keepalived, kube-vip). OVN: port security's extra addresses; node networks: netd's filters. Needs only `useNetwork`; the API checks the list against the network and its other ports ([09](09-networking.md) decisions 20 and 23). | A highly available endpoint without load balancers. |
| **Disk hot-plug** | Attaching and detaching a data disk on a running VM takes effect at once. | Today it waits for the next start (06-rest-api.md); a Kubernetes storage driver needs it. |
| **`App` and `AppInstance`** | The two resource kinds of §5, their API, Cedar actions (§5.3) and the `APP`/`APP_INSTANCE` watch kinds. | Opaque to the core beyond schema validation. |

## 5. Resources

### 5.1 `App` (descriptor)

```json
{
  "name": "postgres",
  "display_name": "PostgreSQL",
  "description": "A PostgreSQL server on one VM, with backups.",
  "versions": [{ "version": "17", "default": true }, { "version": "16" }],
  "spec_schema": {
    "type": "object",
    "required": ["size"],
    "properties": {
      "size": { "enum": ["small", "medium", "large"], "default": "small" },
      "disk_gib": { "type": "integer", "minimum": 10, "default": 20 },
      "network": { "type": "string", "format": "glidex-network" },
      "backups": { "type": "object", "properties": {
        "s3_endpoint": { "type": "string", "format": "uri" },
        "bucket": { "type": "string" },
        "schedule": { "type": "string", "default": "daily" } } }
    }
  },
  "ui": { "order": ["size", "disk_gib", "network", "backups"],
          "size": { "labels": { "small": "1 vCPU, 2 GiB", "medium": "2 vCPU, 8 GiB", "large": "4 vCPU, 16 GiB" } } },
  "status_fields": [{ "path": "endpoint", "label": "Endpoint" }, { "path": "last_backup", "label": "Last backup" }],
  "outputs": [{ "name": "password", "sealed": true }, { "name": "connection_string" }],
  "actions": [{ "name": "backup", "label": "Back up now" },
              { "name": "restart", "label": "Restart", "confirm": true }],
  "permissions": ["vm.write", "network.use"],
  "estimate": { "vms": 1, "vcpus": "spec.size", "disk_gib": "spec.disk_gib" }
}
```

- `format` values `glidex-network`, `glidex-image`, `glidex-credential`
  and `glidex-disk` make the UI offer a picker of the project's
  resources.
- `permissions` are permission groups (11-security.md §7.2), scoped to the
  instance's project.
- An `App` is a cluster-wide record. `registerApp` (the apps service)
  creates and updates them; `enableApp` (operators) makes one available,
  per cluster and optionally per tenant.
- `schema_version` (an integer, default 1) is the version of
  `spec_schema`, apart from `versions`, which name the software an
  instance runs. Raising it is the apps service's job: its controller
  rewrites each instance's `spec` to the new schema (§6.3); the core
  never converts a spec (A12).
- **Limits:** an instance's `spec` and `status` are at most 64 KiB each,
  and a project's instances count against a quota `app_instances`
  (default 50), so no application can fill the replicated store.

### 5.2 `AppInstance`

```json
{
  "id": "…", "name": "orders-db", "project": "web",
  "app": "postgres", "version": "17",
  "spec": { "size": "medium", "disk_gib": 50, "network": "backend" },
  "service_account": "<token id>",
  "labels": { "team": "orders" },
  "status": {
    "phase": "Running",
    "conditions": [{ "kind": "Ready", "status": "CONDITION_STATUS_TRUE", "reason": "Accepting connections" }],
    "fields": { "endpoint": "10.20.0.15:5432", "last_backup": "2026-10-21T02:00:00Z" },
    "outputs": { "connection_string": "postgres://app@10.20.0.15:5432/app" },
    "observed_generation": 3
  },
  "generation": 3
}
```

- `spec` changes bump `generation`; the controller sets
  `observed_generation` when it has acted on one.
- `status` is written only by the apps service (`updateAppStatus`).
- Sealed outputs are never in `status`: `GET /app-instances/{id}/secrets`
  (`readAppSecrets`) returns them.
- An action is `POST /app-instances/{id}/actions/{name}` with parameters
  per the descriptor; it is recorded as an event and the controller
  acknowledges it in `status`.

### 5.3 Cedar actions

| Action | Resource | Group | Who, by default |
|---|---|---|---|
| `readApp` | `App` | (none) | Everyone admitted on the cluster, for enabled apps |
| `createAppInstance` | `Project` | `app.write` | Project members who could create the descriptor's resources |
| `readAppInstance`, `updateAppInstance`, `deleteAppInstance`, `runAppAction` | `AppInstance` | `app.read` / `app.write` | Project roles |
| `readAppSecrets` | `AppInstance` | `app.secrets` | Project administrators |
| `overrideManaged` | VM, disk, network | `app.override` | Project administrators |
| `registerApp`, `updateAppStatus`, `impersonateServiceAccount` | `App`, `AppInstance`, `Token` | `system.apps` | The apps service's principal only |
| `enableApp` | `Cluster` | `app.manage` | Operators |

## 6. The apps service

### 6.1 Process

`glidex-apps` is installed beside the control plane, as its own Unix user
in `glidex-users`. It talks to `api.sock`, list-then-watches `APP_INSTANCE`
(and, for each instance, its owned resources by label), and runs one
controller loop per instance, level-triggered and idempotent like the
core's controllers (12-reconciliation.md). Several copies may run; one holds
each instance's lease.

### 6.2 Controllers

A controller is code for one application, compiled into `glidex-apps`
(first-party applications). It gets the instance and a client already
acting as the instance's service account, and implements: reconcile
(make the world match the spec), actions, and teardown. It reports in
`status` and emits events on the instance.

### 6.3 Versions

An `App` version names what its instances run (Postgres 17, Kubernetes
1.34). Changing an instance's `version` is an upgrade, done by its
controller. A new `glidex-apps` release may add versions and must keep
reconciling existing instances' versions until they're upgraded.

A new `schema_version` of an `App` comes with its controller: the
controller rewrites each instance's `spec` from the old schema to the
new one (an update as the instance's service account, which bumps
`generation`), and the core accepts both versions until every instance
is rewritten. An instance records the `schema_version` its `spec` follows.

### 6.4 Later: third-party applications

Out-of-process controllers (a container or VM speaking a small gRPC
protocol to `glidex-apps`) would let others add applications. They need
a trust model (who may register, signed descriptors, sandboxing), so
they wait until two or three first-party applications have shaped the
interfaces.

## 7. Web UI

- **Apps** in the navigation: the enabled applications as cards, and
  the project's instances with their phase and `Ready` condition.
- **Create** renders the form from `spec_schema` and `ui`, with pickers
  for `glidex-*` formats, shows the estimate against the project's
  remaining quota, and creates the instance.
- **Instance page:** status fields, conditions, outputs (sealed ones
  behind *Show*, which asks `readAppSecrets`), actions as buttons, the
  owned resources (by owner) with links, events, and *Edit* for the spec
  (the same form).
- **Resource pages** of owned VMs, disks and networks show *Managed by
  orders-db (PostgreSQL)* and disable editing unless the user holds
  `overrideManaged`.
- gxctl mirrors this: `app list`, `app create <app> --set key=value`,
  `app get|edit|delete <instance>`, `app action <instance> <action>`,
  `app secrets <instance>`.

## 8. PostgreSQL (pilot)

- One VM from the catalog's Ubuntu image, a data disk (owned), a fixed
  address on the chosen network, `user_data` that installs PostgreSQL
  from the distribution, puts its data on the data disk and generates
  the password inside the guest.
- The guest reports readiness and its generated password to the
  controller over workload identity (a small endpoint of `glidex-apps`
  that accepts a VM identity token for the instance's VMs); the password
  becomes a sealed output.
- Backups (optional): `pgBackRest` to the tenant's S3-compatible store,
  which trusts the directory's issuer (MinIO and Ceph RGW accept web
  identity), so no S3 key is stored either; `backup` runs one now.
- Upgrades between major versions are out of the pilot; minor updates
  are the guest's package updates.

## 9. Kubernetes

- **Management cluster.** The apps service runs one small Kubernetes
  cluster (VMs in a system project) with Cluster API and the glidex
  infrastructure provider. Each instance is a `Cluster` there, in a
  namespace per instance; the provider acts as the instance's service
  account (A4, A5).
- **Provider** (`cluster-api-provider-glidex`): `GlidexCluster` (network,
  control-plane endpoint as an allowed address held by kube-vip) and
  `GlidexMachine` (a VM from an image with a matching kernel; user-data
  from the kubeadm bootstrap provider).
- **In each cluster:** a glidex cloud controller (node addresses and
  lifecycle; load balancers once networking has them) and a CSI driver
  (glidex disks as persistent volumes, needs disk hot-plug), both
  authenticating with workload identity; pods kept from the metadata
  endpoint (29-workload-identity.md §9).
- **People** reach the API server with a kubeconfig shown as a sealed
  output; after T6, the API server trusts the directory as its OIDC
  issuer and people use their own login.
- **Instance spec:** version, control-plane count (1 or 3), worker pools
  (size, count), network, pod and service CIDRs. Actions: upgrade
  (rolling, by Cluster API), scale.

### 9.1 Pods as glidex VMs (peer pods, A13)

An option of the Kubernetes app: pods of a runtime class run each in a
glidex VM of their own, for tenants' untrusted workloads, pods that need
their own kernel, or GPU pods. The parts, as the Confidential
Containers project builds them for other clouds (to verify against its
current release in A5):

- **Runtime class `kata-remote`.** A pod that names it is scheduled to an
  ordinary worker node, and kubelet runs it there through Kata's remote
  shim.
- **cloud-api-adaptor** runs on each worker (a DaemonSet). For each such
  pod it creates a **pod VM** through the cloud's API, and tunnels the
  pod's network namespace on the worker to the pod VM (VXLAN). A glidex
  provider in the adaptor makes the pod VM a glidex VM. The adaptor's
  providers are compiled into it, in Go; the glidex provider uses the Go
  API from Go (35-extensions.md §4, §9 question 5) and goes upstream if
  the project takes it.
- **The pod VM** boots an image with Kata's agent, which pulls the pod's
  container images and runs them. The Kubernetes app keeps this image
  per Kubernetes version, as a glidex image in its system project.

How glidex serves it:

- **Identity.** The adaptor acts as a service account the instance owns,
  `peer-pods`, with workload identity from the worker VMs; no token is
  stored. That account may create and delete VMs only in the instance's
  pod project (below), only from the pod VM images, only on the
  cluster's network (`readImage` and `useNetwork` on those alone), and
  nothing else.
- **Where pod VMs go.** In a project of their own that the instance
  owns, with its own quotas, so pods can't spend the capacity of the
  cluster's nodes or of the tenant's other VMs, and their usage is
  metered apart. Each pod VM is owned by the instance (A6) and labelled
  with the pod's namespace and uid; deleting the cluster deletes them,
  and a sweep in the controller deletes pod VMs whose pod is gone.
- **Sizes.** A pod's requests choose the VM's vCPUs and memory, rounded
  up to sizes the instance's spec allows; a pod that fits none is
  refused.
- **Networking.** The pod VM has one NIC on the cluster's network; the
  tunnel runs between it and the worker. Nothing else of the guest
  cluster's networking changes.
- **Workload identity in pods.** A pod VM's metadata endpoint answers
  for the pod VM, not for the cluster: the pod VM gets no service
  account unless the pod asks for one the instance allows.
- **Start time.** Pods expect seconds. A cold boot of a small image is
  the first target; parking (30-pylon.md) and warm forks of a booted
  template (33-agent-sandboxes.md) are the ways to go faster, measured
  in A5.

### 9.2 Containers without Kubernetes (later)

A **container app** for users who want to run an image, not a cluster:
an instance's spec names an OCI image, its command, environment, ports,
CPU and memory, replicas, network and volumes (glidex disks); its
controller makes one small VM per replica (a container group, like a
pod), owned by the instance, booting a small kernel image
(23-kernel-boot.md) whose init fetches the image and runs it. Logs are
the VM's console log. Its own design comes after A1; its first question
is where images are pulled from a registry (§12 question 8). As in §9.1
the VM is the boundary: glidex runs no container runtime on its hosts.

## 10. Security considerations

- Instances act only through their own service accounts, inside their
  projects, with permissions their creators already had (A4).
- The apps service holds no instance secret and can impersonate only
  instance-owned service accounts (A5); its other rights are writing
  status and registering descriptors.
- User-data is visible to anyone who can read the VM; controllers never
  put secrets there (A7).
- Sealed outputs are the only stored secrets; reading one is audited
  (A8).
- Owned resources are protected from accidental edits, not from their
  project's administrators (A6).
- The management cluster (§9) holds no tenant credentials: its provider
  impersonates per instance.
- Peer pods (§9.1): the adaptor's service account reaches only the pod
  project, the pod VM images and the cluster's network. The adaptor runs
  in the worker's host network and can fetch that account's tokens, as
  the cloud controller and CSI driver can theirs, so the cluster must
  keep users' pods off the host network (Pod Security `baseline` or
  stricter); the app sets this.
- Anything a pod VM needs that is secret (a registry's credentials, the
  adaptor's own configuration if it holds keys) reaches it by workload
  identity or over the tunnel, never in `user_data` (A7; §12 question 6).

## 11. Testing

- Core: labels and selectors, owners and the finalizer, `user_data`
  merging, fixed and allowed addresses, disk hot-plug, `App` and
  `AppInstance` API, schema validation, the Cedar actions.
- Apps service: a test application whose controller creates a VM and
  reports status, driven through create, edit, action and delete, with
  impersonation and audit checked.
- PostgreSQL: create, connect with the sealed password, back up to a
  MinIO trusting the test directory, delete leaves nothing.
- Kubernetes: create a 1 + 1 cluster, run a pod with a persistent
  volume, scale, upgrade one minor version, delete.
- UI e2e: create an instance from the generated form, see status and
  outputs, run an action, see *Managed by* on its VM.

## 12. Open questions

1. *Settled:* **Kubernetes through Cluster API (A11)**, for now, with a
   management cluster run by the apps service. A controller in
   `glidex-apps` driving kubeadm itself (no management cluster, upgrades
   and node repair written here) is the fallback, revisited if the
   management cluster's operation proves too costly in A3.
2. **Where `glidex-apps` runs in a cluster of servers:** on every server
   with a lease per instance (recommended), or on one.
3. **Who enables applications:** per cluster by operators (proposed),
   or also per tenant by directory owners.
4. **Object storage**: backups need an S3-compatible store; glidex has
   none. Bring-your-own for now; a managed one could itself be an
   application later.
5. **Kinds defined at run time (A12):** kept open by the owner on
   2026-12-07, until the first applications show whether one generic
   kind is enough. A12 stays proposed.
6. **What the cloud-api-adaptor puts in a pod VM's user-data** (its
   configuration, and in some setups keys or certificates for its
   tunnel): whatever is secret must move to workload identity or the
   tunnel for glidex (A7). Found out in A5.
7. **Pod VM start time and churn:** each pod VM is a VM lifecycle in the
   replicated store (21 writes, 33-agent-sandboxes.md §0.1), so a
   cluster that starts and stops many pods loads the leader. A5 measures
   start time and the rate a cluster sustains, and says whether pod VMs
   need parking or warm forks first.
8. **Container images for the container app (§9.2):** pulled inside each
   VM (simple, slow, every VM pulls), or by the core into glidex images
   (an OCI source in 10-images.md, cached per datastore).

## 13. Changes to other specs (on acceptance)

- **03-data-model.md:** labels, annotations and owners; `user_data`;
  `ipv4` and `allowed_addresses` on NICs; `App`, `AppInstance`.
- **11-security.md:** the actions of §5.3; the apps
  service's principal.
- **09-networking.md:** fixed addresses and allowed addresses on node and
  OVN networks.
- **10-images.md / 06-rest-api.md:** disk hot-plug on running VMs.
- **07-web-ui.md:** the Apps routes and *Managed by*.
- **01-cli.md:** `gxctl app`.
- **29-workload-identity.md:** `glidex.owner` in tokens (§4.2).
- **11-security.md §6.3:** the `app_instances` quota (§5.1).

## 14. Milestones

| # | Scope | Needs | Acceptance |
|---|---|---|---|
| **A0** core | Labels and selectors, owners and `overrideManaged`, `user_data`, fixed addresses, allowed addresses, disk hot-plug | | §11 core tests. |
| **A1** framework | `App`, `AppInstance`, their Cedar actions and watch kinds; `glidex-apps` with impersonation; the Apps UI and `gxctl app`; a test application | A0, WI1 | §11 apps service tests and UI e2e. |
| **A2** PostgreSQL | §8 | A1 | §11 PostgreSQL tests. |
| **A3** Kubernetes | §9: management cluster, provider, cloud controller, CSI driver | A1, WI1, WI2 | §11 Kubernetes tests. |
| **A4** more | Highly available PostgreSQL; applications on the Kubernetes app; third-party controllers (§6.4, 35-extensions.md §7) | A3 | Their own designs. |
| **A5** peer pods | §9.1: first a prototype on the test cluster, with the glidex provider in the cloud-api-adaptor, measuring a pod's start time, the rate of pod starts a cluster sustains, and what the adaptor puts in user-data (§12 questions 6, 7); then the option in the Kubernetes app | A3, Go access to the API (35-extensions.md §9 question 5) | A `kata-remote` pod runs in its own VM in the pod project, reaches a Service and is reached from another pod, `kubectl logs` and `exec` work, and deleting the pod deletes its VM; the measurements recorded. |
| **A6** container app | §9.2, its own design first | A1 | Its own design. |

Workload identity (WI0, WI1) comes before A1: every application uses it.

## 15. References

- Kubernetes CustomResourceDefinitions and owner references (the
  pattern of A2 and A6).
- Cluster API, its kubeadm providers, and infrastructure providers such
  as CAPO (OpenStack) and CAPV (vSphere); OpenStack Magnum's Cluster API
  driver.
- JSON Schema; schema-driven forms (react-jsonschema-form).
- cloud-init MIME multi-part user-data.
- Kata Containers' remote hypervisor and the Confidential Containers
  cloud-api-adaptor ("peer pods") (§9.1).
- pgBackRest; MinIO and Ceph RGW `AssumeRoleWithWebIdentity`.
