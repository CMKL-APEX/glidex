# REST API

## Conventions

- **Base URL**: `https://host.example.org:8841`, with no path prefix
  (`https://host.example.org:8841/vms`). Locally, the same paths over the
  Unix socket `/run/glidex-cp/api.sock`.
- **JSON** in and out (`Content-Type: application/json`), except the
  console WebSocket, the console log (raw bytes), CSV exports, the
  cluster snapshot and `/watch` (server-sent events).
- **Ids and names**: VM paths take the VM's id. Disks, images,
  datastores, networks, projects and nodes take an id or a name (for nodes, a live
  node's name before a departed one's), tenants an id or a slug; a name
  that several visible resources share is `409 ambiguous`. `gxctl`
  resolves VM names for you.
- **Projects**: VMs, disks, guest credentials and project networks
  belong to a project. Creates take `project` (id or name) and default to
  your default project; lists take `?project=`. A project name is
  looked up among the projects you can see, and a project you can't see
  answers `404` exactly as one that doesn't exist.
- **Status codes**: `200` OK, `201` created, `202` accepted (the
  controller is still working on it), `204` no content (gone).

### Proto JSON

Every operation with an RPC twin takes and answers that RPC's message as
proto3 JSON. What that means for a client:

| Rule | Example |
|---|---|
| Field names are `snake_case`, as in the proto | `mem_size_mib`, `root_disk_size_gib` |
| Responses are wrapped in the message's fields | `{"vms": [...]}`, `{"vm": {...}}`, `{"vm": {...}, "settled": true}` |
| 64-bit integers are JSON strings | `"size_bytes": "21474836480"` |
| Enum values are full proto names, in requests too | `"hypervisor": "HYPERVISOR_QEMU"`, `"mode": "NETWORK_MODE_NAT"` |
| Times are RFC 3339 | `"created_at": "2026-10-17T08:00:00Z"` |
| Unset or default fields are left out, not `null` | an unlimited quota is absent |
| A body that isn't the message is refused | `422 invalid`: an unknown field, a wrong type, an unknown enum value |

Lowercase enum values (`"qemu"`, `"nat"`, `"running"`) are not accepted:
they are `422 invalid`. Path and query parameters fill the message's
fields of the same meaning (`?wait=60` is `wait_secs`, `If-Match` is
`expected_resource_version`).

Partial updates (`PATCH`) change the fields present, or those listed in
`update_mask`, a comma-separated string (`"description,quotas"`). A
VM's `PATCH` puts its fields under `change`:

```json
{
  "change": {"power": "POWER_STATE_RUNNING", "mem_size_mib": 4096},
  "update_mask": "power,mem_size_mib"
}
```

Without `update_mask`, the fields present in `change` are the ones
changed. `credential` in the mask but absent from `change` removes the
VM's credential.

Plain JSON bodies of their own: `/health`, `/auth/methods`,
`/auth/login`, `/auth/logout`, `/auth/session`, the OIDC and connector
redirects, the [passkey ceremonies](#passkeys) (WebAuthn JSON),
`/system/reconcile` and `/system/operations`. The [SCIM endpoints](#scim-20-for-identity-providers)
speak SCIM 2.0 JSON instead, and the [token
exchange](#token-exchange-for-workloads) OAuth's form or JSON.

### Authentication

| Listener | Send |
|---|---|
| HTTPS `:8841` | `Authorization: Bearer <token>` |
| `api.sock` | Nothing; you are your Unix user |

A token from a [workload federation's
exchange](#token-exchange-for-workloads) is sent the same way.
Without a credential, protected endpoints answer `401 unauthenticated`.
A request from a browser `Origin` the site doesn't allow is
`403 origin_not_allowed` on writes and WebSocket upgrades; through the
web UI, the names the UI serves are allowed. See
[API overview](README.md#authentication).

### Errors

Errors are a `glidex.api.v1.Error`: a stable `error` code, a human
`message` and, for some codes, `details`. RPC errors carry the same
code ([RPC errors](rpc.md#errors)).

```json
{
  "error": "quota_exceeded",
  "message": "vms quota exceeded: limit 10, in use 10, requested 1",
  "details": {"quota": [{"resource": "vms", "limit": 10, "used": 10, "requested": 1}]}
}
```

Branch on `error`, never on `message`. Common codes:

| Status | `error` | Meaning |
|---|---|---|
| 400 | `bad_request`, `invalid_request`, `invalid_config`, `invalid_disk`, `invalid_image`, `invalid_datastore`, `invalid_network`, `invalid_credential`, `invalid_project`, `invalid_state`, `project_required`, `range_too_large` | The request is malformed or not valid here |
| 400 | `device_flow_unsupported` | A device login through a `google` connector that has no device client |
| 400 | `passkey_not_added` | Adding a passkey failed: the prompt expired, another user started it, or the passkey is already registered |
| 400 | `bad_target_node` | `X-Glidex-Target-Node` on a path that isn't about one host, naming an unknown or departed node, or sent to a host that can't act on other nodes (see [Host networking and PCI](#host-networking-and-pci)) |
| 401 | `unauthenticated` | No credential, or an invalid or expired token |
| 401 | `login_failed` | Wrong username or password |
| 401 | `reauth_required` | The operation needs a recent login; log in again |
| 401 | `passkey_refused` | A passkey sign-in was refused; the same answer for every reason (unknown passkey, wrong origin, expired prompt, disabled user), which is in the audit log |
| 403 | `forbidden` | Not allowed by your roles and the site's policies |
| 403 | `quota_exceeded`, `tenant_quota_exceeded` | Over a project quota, or the tenant's cap; `details.quota` lists what |
| 403 | `not_admitted`, `tenant_suspended` | The project's tenant isn't admitted on this site, or is suspended |
| 403 | `login_not_allowed`, `tls_required`, `ticket_required`, `origin_not_allowed`, `csrf_failed` | Login or browser rules refused the request |
| 403 | `agent_no_local_api` | A local request on a cluster agent, which has no API of its own: use a server |
| 404 | `passkeys_disabled` | A passkey ceremony while `auth.passkeys.enabled` is `false` |
| 404 | `not_found` | No such resource, or one you can't read |
| 409 | `conflict` | A name already taken, a resource in use or being deleted, a concurrent change. For a disk that moves to another datastore, `details.operation` is the id of the `move-disk` [operation](#long-operations) that follows the move (absent for a move without one) |
| 409 | `ambiguous` | A name matches several resources; use the id |
| 409 | `cannot_delete_self`, `last_admin`, `last_identity` | Deleting yourself, the last holder of `system-admin` or `directory-admin`, or a user's last sign-in method (or one that would leave a single passkey as the only one) |
| 409 | `too_many_passkeys` | The user already has 10 passkeys |
| 409 | `node_departed` | A per-host role on a node that has left the cluster |
| 409 | `migrating` | The VM is live-migrating: it can't be stopped, paused, changed, placed, started on another node, deleted or migrated elsewhere until the migration ends or is cancelled. `details.operation` is the id of the `migrate` [operation](#long-operations) that follows it (absent for a migration started before long operations) |
| 409 | `not_migrating` | A migration cancel for a VM with no migration in progress |
| 409 | `managed_by_connector` | The user or team is managed by a SCIM connector or a directory sync: change it at the IdP (see [Users an IdP manages](../operator-guide/access-control.md#users-an-idp-manages)) |
| 409 | `not_provisioned` | A SCIM token for a connector that isn't `provisioning: scim` |
| 409 | `not_pulled`, `no_source`, `sync_running` | A directory sync of a connector that isn't `provisioning: pull`, of a kind Glidex can't pull from (only Google Workspace), or whose run is already going |
| 409 | `would_lock_out`, `confirmation_required`, `host_interface_in_use`, `not_clustered`, `ovn_not_installed`, `dpdk_not_running`, … | A precondition isn't met; the message says which |
| 412 | `precondition_failed` | `If-Match` didn't match; `details.resource_version` has the current one |
| 413 | `too_large` | The body is too large |
| 507 | `insufficient_storage` | A datastore without overcommit lacks the space for a new or moved disk; `details` has `free_bytes` and `needed_bytes` |
| 421 | `not_leader`, `use_a_server` | Ask a cluster server (clients retry another). `use_a_server` is also the answer to an API request through a cluster agent's web UI: `details.location` is a server's web UI address (or `null`), `details.servers` the servers |
| 422 | `invalid` | The body isn't the expected message (unknown field, wrong type, unknown enum value) |
| 422 | `invalid_policy`, `invalid_connector`, `unsupported_on_host` | Rejected policy text or connector settings; a feature this host can't do |
| 422 | `invalid_federation`, `issuer_unreachable` | Rejected workload federation settings (a rule without a pinned claim, a wildcard, a service account that isn't the tenant's, a TTL out of range, over 20 federations or 50 rules); an issuer whose discovery or keys can't be read |
| 429 | `rate_limited`, `slow_down` | Back off and retry (`slow_down`: also over 10 passkey sign-ins a minute from one client) |
| 502 | `netd_error`, `node_unreachable`, `idp_error` | A helper, node or identity provider failed |
| 503 | `cluster_unavailable`, `netd_unavailable`, `hypervisor_unavailable`, `tool_unavailable`, `too_many_watchers`, `unavailable` | Try again later, or fix the host |
| 500 | `internal`, `persistence_error`, `hypervisor_error`, `image_error` | Server-side failure; quote `x-request-id` |

### Waiting for the controller

VM and disk writes, and image and network deletes, record what you
want and return; controllers carry it out. By default such a write
answers at once: `202` with the resource (`201` for a create, `204` for
a delete with nothing left to do). Add `?wait=<secs>` (at most
300) to hold the answer until the controller has acted:

| Outcome | Answer |
|---|---|
| Done in time | `200` (`201` for a create) with `"settled": true` |
| The time ran out | `202` with `"settled": false` |
| The controller failed | The error it hit, e.g. `500 hypervisor_error`, with the VM in `details.vm` |
| The resource is gone (a delete) | `204` |

`?wait` applies to VM create, start, stop, pause, `PATCH`, delete,
device, disk and network attach/detach; disk create, resize, move and extend-root;
image delete; network delete. `gxctl` waits 60 s by default.

A VM's `state` is what the controller last saw and `desired_state`
what you asked for. Wait for its `Ready` condition to be `True`, not for
a `state`.

Start, stop, pause and `PATCH` of a VM take `If-Match: <resource_version>`:
the write is refused with `412 precondition_failed` if the VM changed
since you read it.

### Lists and paging

Lists return everything you may see in one answer, except:

- `GET /tenants`: `page_size`, `page_token`; the answer has
  `next_page_token`.
- `GET /audit`: `since`, `limit` (default 500, at most 5000),
  `project`, `user`, `directory`; newest first. `order_by` (`time`,
  `user`, `action`, `project`, `target`, `source`, `result`) and
  `ascending=true` sort otherwise; an order other than `time` sorts at
  most 20,000 matches and the answer has `truncated: true` past that.
  `page_token`; the answer has `next_page_token`, with the same filters.

### Live changes: `GET /watch`

A stream of server-sent events (`text/event-stream`) with the VMs,
disks, images and networks you may list:

- `?kinds=vms,disks,images,networks` (the default); also `nodes`,
  `imports`, `cluster`, `policy`, `datastores`.
- `?project=<p>` limits VMs and disks to one project.

The stream starts with an `added` event per object, then `synced`;
after that `added`, `modified` and `deleted` as things change. Each
event's data is `{"kind": "vm", "id": "…", "object": {…}}`, with the
object as its list answers it (no `object` on `deleted`). Authorization
is re-checked for every event. A comment line every 15 s keeps a quiet
stream open through proxies. The server ends a stream after 5 minutes
with `expired`; reconnect for a fresh snapshot (a browser `EventSource`
does this by itself). Too many open streams on a server give
`503 too_many_watchers`: poll instead. `WatchService.Watch` is the same
stream over RPC ([Streams](rpc.md#streams)).

### Console WebSocket

1. `GET /vms/{id}/console` says whether the console is available and
   gives the WebSocket path.
2. A browser with a session cookie first gets a ticket,
   `POST /vms/{id}/console/ticket`, and passes it as `?ticket=`. A
   ticket is good for 30 s and one connection: a reconnect needs a new
   one. Without it a session gets `403 ticket_required`. Token and
   Unix-socket clients don't need one.
3. `GET /vms/{id}/console/ws` upgrades to a WebSocket. An unknown VM, or
   one you can't read, is `404`; a VM on a node that can't be reached is
   `502 node_unreachable`, before the upgrade.

On the WebSocket:

- The server first replays the console log, then sends the guest's
  output live, as binary frames of raw serial bytes. Use
  `binaryType = "arraybuffer"`.
- Send keystrokes as binary or text frames (text is sent as its UTF-8
  bytes).
- There are no control messages: no resize, no framing beyond the
  bytes.
- If the console can't be reached after the upgrade, the server sends
  one text frame with the error, then closes.
- Any number of clients can share a console.

`VmService.Console` is the same console as a bidirectional RPC stream,
for clients that speak HTTP/2 ([Streams](rpc.md#streams)).

`GET /vms/{id}/console/log?tail_bytes=N` returns the end of the console
log as raw bytes (`application/octet-stream`, at most 1 MiB);
`previous=true` reads the rotated one. See
[Console](../user-guide/console.md).

### Cluster reads

In a cluster any server answers reads after catching up with the
leader. Send `x-glidex-consistency: local` to skip that wait and accept
a possibly stale answer. Writes sent to a follower are forwarded to the
leader.

## Examples

```bash
export GLIDEX_TOKEN=<token>
api() { curl --fail-with-body --cacert tls.crt -H "Authorization: Bearer $GLIDEX_TOKEN" "$@"; }

api https://host.example.org:8841/auth/whoami
api 'https://host.example.org:8841/vms?project=lab'

api -X POST https://host.example.org:8841/images \
  -H 'Content-Type: application/json' -d '{"catalog": "ubuntu-26.04"}'

api -X POST 'https://host.example.org:8841/vms?wait=60' \
  -H 'Content-Type: application/json' -d '{
  "name": "web-1", "project": "lab", "vcpu_count": 2, "mem_size_mib": 2048,
  "hypervisor": "HYPERVISOR_QEMU", "image": "ubuntu-26.04",
  "root_disk_size_gib": 20, "credential": "alice",
  "networks": [{"network": "lab-net"}]
}'

api -X POST 'https://host.example.org:8841/vms/<vm-id>/stop?graceful_timeout_secs=60&wait=90'
```

Change a VM, then get a token from a script:

```bash
api -X PATCH 'https://host.example.org:8841/vms/<vm-id>?wait=60' \
  -H 'Content-Type: application/json' \
  -d '{"change": {"vcpu_count": 4}, "update_mask": "vcpu_count"}'

curl --cacert tls.crt -X POST https://host.example.org:8841/auth/token \
  -H 'Content-Type: application/json' \
  -d '{"username": "alice", "password": "<password>", "token_name": "ci"}'
# {"issued": {"token": "<token>", "token_id": "…",
#   "expires_at": "2026-11-17T08:00:00Z", "user_id": "…", "display_name": "Alice"}}
```

On the host itself, no token is needed:

```bash
curl --unix-socket /run/glidex-cp/api.sock http://localhost/vms
```

## Endpoints

Grouped by area. Query parameters in parentheses are optional.
The RPC twin of each operation is in [RPC API](rpc.md#services).

### Service and login

| Method | Path | What it does |
|---|---|---|
| `GET` | `/health` | Liveness: `{"status": "ok"}`; no credential |
| `GET` | `/auth/methods` | Which login methods are on (PAM, OIDC, connectors; `passkeys` and `passkeys_rp_id`, the passkeys' domain or `null`); no credential |
| `GET` | `/auth/server-info` | The server's identity: version and build commit, cluster, certificate fingerprint; no credential |
| `POST` | `/auth/discover` | Which login connectors to offer for a tenant slug or email (`{hint, directory?}`): those of the directory asked for, else of the one the email's domain belongs to, else the host's own; the answer names that `directory` |
| `POST` | `/auth/invitation/passkey/start`, `/auth/invitation/passkey/finish` | Public: a passkey invitation's page registers the invitee's first passkey (`{invitation}`, then `{invitation, credential}`); finishing makes the user in the invitation's directory, takes the invitation and signs them in (`201` with the session's answer, as a login's) |
| `POST` | `/auth/login` | Password login for the browser: sets a session cookie |
| `POST` | `/auth/token` | Password login for tools: `{issued: {token, token_id, expires_at, user_id, display_name}}` |
| `GET` | `/auth/oidc/start`, `/auth/oidc/callback` | OIDC browser login (redirects); `?reauth=1` (or `true`) asks the IdP for a fresh login, for a recent-login step-up |
| `POST` | `/auth/oidc/device`, `/auth/oidc/device/poll` | OIDC device flow for CLIs: start, then poll: `202 {pending: true}` until the user is done, then `200 {issued: …}` |
| `GET` | `/auth/c/{id}/start`, `/auth/c/{id}/callback` | Browser login through connector `{id}`; `?reauth=1` as above |
| `POST` | `/auth/c/{id}/start` | Browser login that takes an invitation: `{invitation}` in the body, answers `{redirect}`; `404` for an invitation that isn't open or is for another connector; no credential |
| `POST` | `/auth/invitation` | What an invitation is for (tenant, connector, address, role, expiry): `{invitation: "<id>.<secret>"}`, from the link; `404` unless it is open; no credential |
| `POST` | `/auth/link/c/{id}/start` | Add a sign-in method through connector `{id}` to yourself (`{return_to}`); needs a recent login; answers `{redirect}`. The callback returns to `return_to` with `?linked=<id>` or `?link_error=taken\|not_allowed\|not_signed_in`; a provisioned connector (SCIM or directory sync) is always `not_allowed` |
| `POST` | `/auth/c/{id}/device`, `/auth/c/{id}/device/poll` | Device flow through connector `{id}`, answered the same way; `400 device_flow_unsupported` for a `google` connector without a device client |
| `POST` | `/auth/exchange` | Exchange a workload's JWT for a short-lived token, through a workload federation; no credential (see [Token exchange](#token-exchange-for-workloads)) |
| `POST` | `/auth/passkeys/login/start`, `/auth/passkeys/login/finish` | Passkey sign-in for the browser; no credential (see [Passkeys](#passkeys)) |
| `POST` | `/auth/passkeys/register/start`, `/auth/passkeys/register/finish` | Add a passkey to yourself, from a browser session (see [Passkeys](#passkeys)) |
| `GET` | `/auth/accounts` | The accounts this browser is signed in with, one per directory, and which is active; read from its cookies only, nothing stored on the server; no credential |
| `POST` | `/auth/accounts/switch` | Make another of the browser's accounts active (`{directory}`) |
| `POST` | `/auth/accounts/add` | Keep the active account in the browser's list, so the login page can sign in to another directory |
| `POST` | `/auth/accounts/remove` | Sign out of one of the browser's accounts and drop it from the list (`{directory}`) |
| `POST` | `/auth/accounts/logout-all` | End every session of the browser and drop the list |
| `GET` | `/auth/t/{trusted}/start`, `/auth/t/{trusted}/callback` | Web UI login at a trusted directory of another organization (redirects); the callback makes a session on this cluster for that directory's user; no credential |
| `POST` | `/auth/session` | A browser session cookie for the local user calling on `api.sock`: `{cookie_name, cookie, csrf}`, with the user's stored teams only; `403` for any other caller |
| `POST` | `/auth/logout` | End the current session |
| `GET` | `/auth/whoami` | Who you are: user, method, teams, roles, default project |
| `POST` | `/authz/check` | Would these actions be allowed? One answer per check |
| `POST` | `/authz/allowed` | Which actions you may take on each of some resources |

### VMs

| Method | Path | What it does |
|---|---|---|
| `GET` | `/vms` | List VMs (`?project=`) |
| `POST` | `/vms` | Create a VM (`?wait=`). Boots through `firmware`, or a kernel image (`kernel`, with `kernel_from_disk` to follow the guest's kernel); `generate_seed` overrides whether the cloud-init seed is generated; `initrd_path` goes with `kernel_image_path`; `gpus` (`{count, pool, nvlink}`) asks for GPUs from a device pool, NUMA-aligned, and with it `vcpu_count` and `mem_size_mib` may be left out to take the pool's per-device sizing (see [GPUs](../user-guide/vms.md#gpus)); `service_account` (a token id) gives the VM that service account's tokens from its metadata endpoint (see [Workload identity](../user-guide/vms.md#workload-identity)); `min_vcpus`, `max_vcpus` and `cpu_weight` make it elastic (see [Elastic CPU](../user-guide/vms.md#elastic-cpu)); `metadata_helper: false` leaves the guest metadata helper `glidex-meta` out of the generated seed (default: on; the VM carries it back as `metadata_helper`, see [Workload identity](../user-guide/vms.md#workload-identity)) |
| `POST` | `/scheduler/preview` | Where a VM would be placed, node by node; a node is refused when a requested PCI device, or another device in its IOMMU group, is used by a VM there. Takes the VM's hugepage, NUMA, CPU, `devices` and `gpus` settings; each node's fit has `page_kib`, `hugepages_mib_taken` / `_capacity`, `numa_node`, `cpus`, `numa_aligned`, `pool_devices` and, for `NUMA_POLICY_ALIGNED` over several NUMA nodes, `numa` (each node's share) |
| `GET` | `/vms/{id}` | Get a VM. While it live-migrates, and after a migration that failed, `migration` says `{target, phase, started_at, updated_at, downtime_ms, bytes, iteration, dirty_rate, reason, operation}`: while it copies, `bytes` is what the source has sent so far (the guest's memory, passes over pages dirtied again, and device state; it never goes back and can pass the VM's memory) and `iteration` the pass under way, from 1 (0 for a guest launched before glidex asked Cloud Hypervisor for its events), written by the source at most every 2 s; `dirty_rate` is 0 (Cloud Hypervisor doesn't report it); `operation` is the id of the [long operation](#long-operations) running on the VM, if any (a migration's) |
| `PATCH` | `/vms/{id}` | Change a VM's spec (`?wait=`, `If-Match`); `name` renames it, in any state (free in its project, else `409`; a root disk the VM made for itself is renamed with it; the guest's hostname follows at its next start); also `kernel`, `kernel_from_disk`, `hugepage_size`, `numa_policy`, `cpu_policy`, `devices`, `service_account`, `min_vcpus`, `max_vcpus` and `cpu_weight`. A change to `mem_size_mib` or `data_disks` of a running VM applies at its next start |
| `DELETE` | `/vms/{id}` | Delete a VM and its own root disk (`?keep_disk=true`, `?wait=`; `?purge_disks=true` skips the trash for its own disks, needing `purgeDisk` on each). `409 migrating` while it live-migrates, as for `stop`, `place`, `start`, `pause` and `PATCH`, with the migration's operation in `details.operation` |
| `POST` | `/vms/{id}/start` | Start, or resume a paused VM (`?wait=`). With `?node=N`, start a stopped VM on node `N`, placing it there first as `/place` does (needs `placeVm`) |
| `POST` | `/vms/{id}/place` | Place a stopped or lost VM again: on `node` (`{node}`, optional), or where the scheduler finds room; answers `{vm}`. See [Placing a stopped or lost VM again](../operator-guide/datastores.md#placing-a-stopped-or-lost-vm-again) |
| `POST` | `/vms/{id}/migrate` | `{check: true, node?}`: whether a running VM can live-migrate, moving nothing; answers `{vm, check: {reasons, targets: [{node, name, reasons}]}}`, empty `reasons` where it can. Without `check`: `{node?, downtime_ms?}` starts a live migration and answers `{vm, operation}`: the VM with its `migration`, and the `migrate` [operation](#long-operations) that follows it (absent while some server runs a release without long operations). The same start again (to the same node, or with none) answers the migration in progress and its operation; `409 migrating` for one to another node, with the operation in `details.operation`, or for a migration started before long operations; `400` with the check's reasons when it can't. Needs `migrateVm` |
| `POST` | `/vms/{id}/migrate/cancel` | Cancel a live migration before the guest has moved: `migration.phase` becomes `MIGRATION_PHASE_CANCELLING`, then `MIGRATION_PHASE_FAILED` with the reason. After the guest has moved, the VM is returned unchanged and the migration finishes. Answers `{vm, operation}`: a migration with a `migrate` [operation](#long-operations) is cancelled through it, as `POST /operations/{id}/cancel` does (the operation is answered, its cancel asked by you), and the request's audit entry names it in `details.operation`; one started before long operations has none, and is cancelled as before. Asking again changes nothing. `409 not_migrating` with no migration in progress. Needs `migrateVm` |
| `POST` | `/vms/{id}/nics/{index}/up` | Bring a NIC held down up: a fork's NICs start with their port plugged in but down (`down: true` in `nics`), so they carry nothing until brought up (agent sandboxes; spec/33-agent-sandboxes.md D14). Answers `{vm}`; its node brings the port up. A NIC already up is left as it is; `400` for a NIC the VM doesn't have. Needs `updateVm` |
| `POST` | `/vms/{id}/checkpoints` | Take a checkpoint of a running VM (agent sandboxes; spec/33-agent-sandboxes.md), with an optional body `{token_ttl}`, 300–3600 seconds: the longest its forks' (and their forks') identity and glidex tokens from the metadata endpoint live, shown back as `token_ttl` and on each fork as `fork_of.token_ttl` (`400` outside that range). `202` with `{checkpoint}`, `CHECKPOINT_PHASE_PENDING`. The VM's node has the VM's guest agent, when it runs, freeze the guest's filesystems (up to 5 s), pauses the VM, snapshots its memory and its hyperstor volumes, and resumes it; `phase` becomes `CHECKPOINT_PHASE_READY` (with `stall_ms`, how long the VM was paused, and `consistency`, `filesystem` when the filesystems were frozen for it, else `crash`) or `CHECKPOINT_PHASE_FAILED` (with `message`). `409` when the VM isn't running, isn't a Cloud Hypervisor or Pylon VM, passes through PCI devices, has a disk off hyperstor, or the cluster's servers don't all support checkpoints yet. Needs `checkpointVm` |
| `GET` | `/vms/{id}/checkpoints` | A VM's checkpoints, oldest first: `{checkpoints}`. Needs `readVm` |
| `GET` | `/checkpoints/{id}` | A checkpoint: `{checkpoint}`. Needs `readVm` on its VM |
| `DELETE` | `/checkpoints/{id}` | Delete a checkpoint: `202` with `{checkpoint}`, `deleting: true`; its node removes its files and its hyperstor snapshots, then the record. Needs `checkpointVm` on its VM. A VM with checkpoints can't be deleted (`409`, naming them), nor a checkpoint with forks (`409`, naming them) |
| `POST` | `/checkpoints/{id}/forks` | Fork a ready checkpoint: `{count}` (1 to 16) new VMs in its VM's project, `201` with `{vms}`. They are named `<root>-fork-<n>` with the next free numbers, where the root is the first VM of the lineage (a fork's forks are named under the same root), and run on the checkpoint's node. Each gets a clone of each of the checkpoint's disks, deleted with it, its NICs held down (`down: true`) and a seed of its own, and is restored from the checkpoint on its first launch (`restore_pending: true` until it runs). Each shows its lineage as `fork_of` (`checkpoint`, `vm`, `root`, and `token_ttl` when its checkpoint or its parent had one, the shorter). Project quotas apply; a family has at most 16 forks and a node 64. All or none: `409` when the checkpoint isn't ready, its VM's disks changed since, or a limit would be passed. Needs `forkCheckpoint` on its VM |
| `POST` | `/vms/{id}/stop` | Stop; `?graceful_timeout_secs=N` presses the power button first and waits up to `N` s (`?wait=`) |
| `POST` | `/vms/{id}/pause` | Pause (`?wait=`) |
| `GET` | `/vms/{id}/events` | The VM's last events |
| `POST` | `/vms/{id}/extract-kernel` | Extract the kernel on a stopped VM's root disk as a new kernel image the VM owns: `202 {image}`, extracting. See [Extract once](../user-guide/kernel-boot.md#extract-once) |
| `POST` | `/vms/{id}/devices` | Attach a PCI device (VFIO); hot-plugged if running |
| `DELETE` | `/vms/{id}/devices` | Detach a PCI device |
| `POST` | `/vms/{id}/disks` | Attach a data disk: `{disk}` (id, or a name in the VM's tenant); on a running VM at its next start (`?wait=`) |
| `DELETE` | `/vms/{id}/disks/{disk}` | Detach a data disk |
| `POST` | `/vms/{id}/networks` | Add a NIC on a network, after the others: `{network, mac?, queue_pairs?}` (a network id, or a name the VM's project may use); without `mac`, one derived from the VM's id that no other NIC has; on a running VM at its next start (`?wait=`) |
| `DELETE` | `/vms/{id}/networks/{network}` | Remove a NIC (`?mac=`: which one, when the VM has more than one on the network); on a running VM at its next start (`?wait=`) |
| `GET` | `/vms/{id}/console` | Console availability and WebSocket path |
| `POST` | `/vms/{id}/console/ticket` | Single-use console ticket for a browser session |
| `GET` | `/vms/{id}/console/ws` | Console WebSocket |
| `GET` | `/vms/{id}/console/log` | Console log tail, raw bytes (`?tail_bytes=`, `?previous=true`) |

A VM with a GPU request has `gpus` as asked, with `pool` filled in.
`numa_policy` takes `NUMA_POLICY_ALIGNED` (spread the VM over exactly
its devices' NUMA nodes); a VM aligned over more than one NUMA node has
`numa`, one entry per guest NUMA node: `node` (the host's), `vcpus`,
`memory_mib` and `devices`. `gpus` can't be changed with `PATCH`
(`400 invalid_config`). A kernel-boot VM's `kernel_args` default to
`console=ttyS0 root=/dev/vda reboot=k panic=1`, with `console=ttyAMA0`
for an aarch64 VM.

### Guest credentials

| Method | Path | What it does |
|---|---|---|
| `GET` | `/credentials` | List guest logins (no password hashes) |
| `POST` | `/credentials` | Create one: username, password and/or SSH keys |
| `GET` | `/credentials/{username}` | Get one |
| `PUT` | `/credentials/{username}` | Change the password and/or replace the SSH keys |
| `DELETE` | `/credentials/{username}` | Delete (`409` while a VM uses it) |

### Images

| Method | Path | What it does |
|---|---|---|
| `GET` | `/images/catalog` | Built-in cloud images for this host's architecture |
| `GET` | `/images/firmware-catalog` | Built-in UEFI firmware images |
| `GET` | `/images` | List images: the cluster's, and the project images you may read. `?project=` also lists the images shared with that project |
| `POST` | `/images` | Download and verify an image (`catalog`, `url` + `sha256`, or `firmware`); `202` for a new one, `200` with one already in flight. Answers `{image, created, operation}`: `operation` is the `import-image` [operation](#long-operations) that follows a download (a new one, or the running one of the download in flight, which the same pull again answers); absent while some server runs a release before feature level 5, and for a pull that downloads nothing (a host file's import, `kernel_from`). Kernel images: `kind: IMAGE_KIND_KERNEL` with `url`, `initrd_url`, `initrd_sha256` and `cmdline`; `kernel_path` and `initrd_path` (host files); `kernel_from` (extract from a disk image); `with_kernel` (also extract a pulled disk image's kernel). See [Kernel boot](../user-guide/kernel-boot.md#kernel-images) |
| `GET` | `/images/{id}` | Get an image and its download progress |
| `DELETE` | `/images/{id}` | Delete, or cancel a download (`?wait=`; `409` while a disk uses it, or a VM boots or keeps a kernel image). Deleting an image whose pull runs cancels the pull's operation, as you |
| `POST` | `/images/{id}/retry` | Download a failed image again, or run a failed kernel extraction again. Answers `{image, operation}`: a new `import-image` operation, or the running one when the download is in flight already; `409 conflict` with `details.operation` while the operation of the pull that failed hasn't ended yet (a moment) |
| `GET` | `/images/{id}/events` | The image's last events |
| `POST` | `/images/{id}/publish` | Publish a project image as a cluster image: `{"name": "<name>"}`, a name no image has (the project image's included, `409`) → `201` with the new image, `Ready`, its source `published` (`publishImage`, an image admin who can also read the project image). The bytes are the same; the project image stays |
| `PATCH` | `/images/{id}` | Share a project image with projects of its tenant: `{"shared_with": ["<project>", …]}` replaces the list (`shareImage`, a project editor). VMs and disks already made from it keep it. A cluster image can't be shared: everyone may use it already |
| `POST` | `/projects/{project}/images/uploads` | Start uploading a disk image into the project: `{name, size_bytes, sha256?, arch?}`, or a kernel image with `kind: IMAGE_KIND_KERNEL`, `initrd_size_bytes`, `initrd_sha256` and `cmdline` (the kernel's bytes, then the initramfs's) → `201` with the image (`IMAGE_STATE_UPLOADING`) and `max_range_bytes` (`createImage`, a project editor; counts against `image_gib`) |
| `PUT` | `/images/uploads/{id}` | A range of the upload, the body with `Content-Range: bytes <first>-<last>/<size or *>`, at most `max_range_bytes`; answers what has come (`received`, `received_bytes`) |
| `GET` | `/images/uploads/{id}` | What the upload has received |
| `POST` | `/images/uploads/{id}/finish` | End the upload: `409` while bytes are missing; else the image is checked and `ready`, or `failed` with the reason (a wrong sha256 too). An upload not finished within 24 h is deleted with its image; `DELETE /images/{id}` cancels one |
| `POST` | `/images/{id}/copies` | Cluster: keep a copy on a node (`{node}`) |
| `DELETE` | `/images/{id}/copies/{node}` | Cluster: drop a node's copy |

While its pull runs, an image names its long operation in `operation`
(a catalog pull's kernel image names its image's). A VM that would boot
a kernel or firmware image still downloading or being extracted is
`409 conflict`, with the pull's operation in `details.operation`.

### Disks

| Method | Path | What it does |
|---|---|---|
| `GET` | `/disks` | List disks |
| `POST` | `/disks` | Create a blank disk or one from an image (`?wait=`); `node` (name or id) binds it to a node now, an unknown node is `400 invalid_config`; `datastore` (name or id) puts it there instead of the default datastore. On an LVM-thin datastore a disk is raw: leave `format` out (`DISK_FORMAT_QCOW2` is `400 invalid_disk`); linked disks are thin snapshots |
| `GET` | `/disks/{id}` | Get a disk and its partition table |
| `DELETE` | `/disks/{id}` | Delete (`?purge=true`: skip the datastore's trash, for good; needs `purgeDisk`, the project owner's; `409` while attached; `409 conflict` while it moves, with its operation in `details.operation`). `204` once gone; `202` with the disk while it can't go yet, its `Ready` condition saying why (`DeleteFailed`: its storage couldn't be removed, and is tried again) |
| `POST` | `/disks/{id}/abandon` | Give up on a deleted disk whose storage couldn't be removed (`409` before that): drops the record and leaves the file or volume → `{storage, datastore, datastore_name}`. Needs `abandonDisk` |
| `POST` | `/disks/{id}/move` | Move a disk no running VM uses to another datastore: `{datastore, node, flatten, wait_secs}` (`wait_secs` or `?wait=`, at most 300); `200` once moved, else `202`. Answers `{disk, settled, operation}`: `operation` is the `move-disk` [operation](#long-operations) that follows the move (absent while some server runs a release without long operations, or when the node that moves the disk runs one before feature level 5). The same move again (the same datastore) while it runs answers it and its operation, `200`; a move elsewhere is `409 conflict` with the operation in `details.operation`. A move between two hyperstor clusters is `400 invalid_disk`, without an operation; one onto hyperstor is `409 conflict` until every node runs a release with it (feature level 10), and so is one off it (level 11), or of a disk a checkpoint holds; off it to a node's own storage, `node` names the node unless the disk's VM is placed on one; between two pools of one hyperstor cluster, hyperstor moves the volume. See [Moving a disk between datastores](../operator-guide/datastores.md#moving-a-disk-between-datastores) |
| `POST` | `/disks/{id}/resize` | Grow or shrink (`?wait=`); a disk on an LVM-thin datastore only grows (`400 invalid_disk`) |
| `POST` | `/disks/{id}/extend-root` | Grow the root partition, offline or at next boot (`?wait=`) |
| `GET` | `/disks/{id}/events` | The disk's last events |

A disk has `datastore` (an id, or `local`) and, while it moves,
`moving_to` and `operation`, the id of the move's long operation (when
it has one). While it moves, deleting, resizing, extending the root of,
attaching, extracting a kernel from or moving the disk elsewhere is
`409 conflict`, with the operation in `details.operation`, and a VM
using it waits to start (reason `DiskMoving`). A move onto or off an LVM-thin datastore always makes a
full copy, raw on LVM-thin. On a shared datastore it has no `node`; `worker` and
`worker_name` name the node that works on its file. `left_behind` lists old
copies that its moves left on other datastores and that aren't removed yet:
`datastore`, `node` on a node-local one, and `reason` once a try has failed.
While one is there, moving the disk back to that datastore is `409 conflict`.

### Datastores

See [Datastores](../operator-guide/datastores.md). `{id}` is an id or a
name.

| Method | Path | What it does |
|---|---|---|
| `GET` | `/datastores` | List datastores, with each node's status (everyone) |
| `POST` | `/datastores` | Register one: `name`, `driver` (`DATASTORE_DRIVER_DIR`, `DATASTORE_DRIVER_SHARED_DIR`, `DATASTORE_DRIVER_LVM` or `DATASTORE_DRIVER_HYPERSTOR`), `path` (or, for LVM, `volume_group` and `thin_pool` and no `path`; for hyperstor, `hyperstor_api`, `hyperstor_pool` and `hyperstor_token` and no `path`), optional `node_paths` (node → path; for LVM, node → that node's volume group), `nodes`, `default_for_disks`, `overcommit` (default on); `201`. A wrong combination is `400 invalid_datastore` |
| `GET` | `/datastores/{id}` | Get a datastore |
| `PATCH` | `/datastores/{id}` | Change `node_paths`, `nodes`, `default_for_disks` or `overcommit` |
| `DELETE` | `/datastores/{id}` | Delete a datastore no disk is on and, for LVM-thin, where no node keeps image volumes (`409` otherwise); `204` |
| `POST` | `/datastores/{id}/host-token` | A hyperstor `host` token for a node that runs VMs: `{node, ttl_seconds?}` (default an hour, at most a week) → `{token, node, host_name, api_address, expires_at}`. The token is shown once; the node joins hyperstor with it. Needs `createHyperstorHostToken` |

A datastore also has `topology` (`DATASTORE_TOPOLOGY_NODE_LOCAL` or
`DATASTORE_TOPOLOGY_SHARED`), `builtin` (`local`), `created_at`,
`disks` (how many are on it) and `node_status`: per node, `node`,
`node_name`, `reachable`, `reason` and `message` when it isn't, `path`,
`total_bytes`, `free_bytes`, `checked_at`, `warnings` and, for LVM-thin,
`image_volumes` (the ids of images that node keeps a volume of) and, for
hyperstor, `live_migration` (that node's `hyperstor-vhost` can hand a
running VM's disks over, as a live migration's source or target) and
`standby_hold` (it holds a standby disk's writes until the handover,
which a migration's target needs). An
LVM-thin datastore has `volume_group` and `thin_pool`, and an empty
`path`; its `free_bytes` are the thin pool's. See
[LVM-thin](../operator-guide/datastores.md#lvm-thin). An image's copy in a
shared datastore has `datastore` and `datastore_name` instead of a
`node`.

### Networks

| Method | Path | What it does |
|---|---|---|
| `GET` | `/networks` | List networks. Each says whether the asking project may use it (`usable`): `?project=` (id or name), else your default project; `?usable=true` lists only those |
| `POST` | `/networks` | Create a host or cluster network (NAT, isolated or bridged). A node network's `node` (id or name) defaults to the node that answers, the leader in a cluster; on another node, that node makes the bridge and its NAT, and the network is `PENDING` until it has (`subnet` and bridged networks aren't supported there) |
| `GET` | `/networks/{id}` | Get a network |
| `DELETE` | `/networks/{id}` | Delete (`?wait=`; `409` while a VM uses it) |
| `GET` | `/networks/{id}/events` | The network's last events |
| `GET` | `/networks/{id}/ovn` | A cluster network as OVN sees it: switch, ports, router |
| `PUT` | `/networks/{id}/host_api` | Open this host's API to a NAT network's guests, or close it: `{host_api: true\|false}` → `{network}` (host network administrators) |
| `PUT` | `/networks/{id}/backend` | Where a cluster network's NICs are switched from now on: `{backend: NETWORK_BACKEND_HOST\|NETWORK_BACKEND_DPU\|NETWORK_BACKEND_AUTO}` → `{network}` (host network administrators; spec/31-dpu.md §12.1) |
| `PUT` | `/networks/{id}/grants` | Which projects and tenants may use a host network (replaces the grants) |
| `POST` | `/networks/{id}/shares` | Offer a project network to another project |
| `DELETE` | `/networks/{id}/shares/{project}` | Withdraw a share |
| `POST` | `/projects/{id}/networks` | Create a project network |
| `PUT` | `/projects/{id}/networks/{network}/router` | Put a project network on one of the project's routers, or back on the shared edge |
| `GET` | `/projects/{id}/network-shares` | Shares offered to or accepted by a project |
| `POST` | `/projects/{id}/network-shares/{network}/accept` | Accept a share |
| `DELETE` | `/projects/{id}/network-shares/{network}` | Leave a share |
| `GET` | `/projects/{id}/routers` | A project's routers |
| `POST` | `/projects/{id}/routers` | Create a router |
| `GET` | `/projects/{id}/routers/{router}` | Get a router |
| `DELETE` | `/projects/{id}/routers/{router}` | Delete a router (`409` while a network is attached) |

### Host networking and PCI

These act on the host that answers them. On a cluster server, a request
with the header `X-Glidex-Target-Node: <node id>` acts on that node
instead: it is authorized on that node's host and run there. The same
header works for `/system/reconcile`, `/cluster/leave` and the
`glidex.host.v1` RPCs; anywhere else, for an unknown or departed node,
or on a host that isn't a server, it is `400 bad_target_node`. The web
UI's Host pages send it.

| Method | Path | What it does |
|---|---|---|
| `GET` | `/ovs/status` | Open vSwitch and networking helper status, and the subnets two or more ports share with their source routes (`source_routes`) |
| `POST` | `/ovs/install` | Install Open vSwitch (kernel or DPDK profile) |
| `POST` | `/ovs/dpdk-init` | Initialize DPDK in Open vSwitch |
| `GET` | `/ovs/bridges` | List glidex bridges |
| `POST` | `/ovs/bridges` | Create a bridge |
| `DELETE` | `/ovs/bridges/{name}` | Delete a bridge |
| `GET` | `/ovs/bridges/{name}/uplinks` | List a bridge's uplinks |
| `POST` | `/ovs/bridges/{name}/uplinks` | Add an uplink (kernel, AF_XDP or DPDK). For one that is there, a body that differs only in `roce` changes RoCE; without `roce` it turns RoCE off |
| `DELETE` | `/ovs/bridges/{name}/uplinks/{uplink}` | Remove an uplink, restoring the NIC |
| `POST` | `/ovs/bridges/{name}/uplinks/{uplink}/commit` | Keep a migrated host address (otherwise it is rolled back at the deadline) |
| `POST` | `/ovs/bridges/{name}/uplinks/{uplink}/reapply` | Set up again an uplink that was rolled back at start |
| `GET` | `/pci-devices` | List the host's PCI devices, with `numa_node`, `ready` and, when not ready, `not_ready` (the reasons) |
| `GET` | `/pci-pools` | Device pools: devices per node, holders, free counts, and `per_device_vcpus` / `per_device_memory_mib` when the pool sizes VMs per device; `?project=` the pools that project may use, free counts only; `discovered: true` on a pool formed from GPUs or accelerators no defined pool covers |
| `GET` | `/host/topology` | The host's NUMA nodes and PCIe tree, with device readiness and warnings |

### Usage and metrics

| Method | Path | What it does |
|---|---|---|
| `GET` | `/usage` | Usage records by hour, day or month, grouped by project, VM, disk, NIC or network (`format=csv` for CSV) |
| `GET` | `/metrics` | Prometheus (OpenMetrics) text: the server's Raft state and queue; on the leader, also operations, nodes, datastores, VM counts and OVN. Needs `readMetrics` (the `monitoring` role); see [Metrics](../operator-guide/metrics.md) |
| `GET` | `/projects/{id}/usage` | The same, for one project |
| `GET` | `/vms/{id}/usage` | The same, for one VM and its NICs |
| `GET` | `/disks/{id}/usage` | The same, for one disk |
| `GET` | `/usage/bandwidth` | Per billing month: average, 30-second peak, 95th percentile of network traffic |
| `GET` | `/usage/disk-io` | The same for disk I/O |
| `GET` | `/usage/compute` | The same for CPU and memory |
| `GET` | `/vms/{id}/bandwidth` | 5-minute bandwidth series for a VM (`from`, `to`, `p95=true`) |
| `GET` | `/vms/{id}/io` | 5-minute disk I/O series for a VM |
| `GET` | `/vms/{id}/compute` | 5-minute CPU and memory series for a VM |
| `GET` | `/disks/{id}/io` | 5-minute I/O series for a disk |
| `GET` | `/networks/{id}/bandwidth` | 5-minute bandwidth series for a network |
| `GET` | `/vms/{id}/stats` | A VM's current rates: CPU, memory, NICs, disks |
| `GET` | `/networks/{id}/stats` | A network's current rates |

### Projects and access

| Method | Path | What it does |
|---|---|---|
| `GET` | `/projects` | Projects you can see |
| `POST` | `/projects` | Create a project |
| `GET` | `/projects/{id}` | Get a project with its quotas and usage |
| `PATCH` | `/projects/{id}` | Change description or quotas |
| `DELETE` | `/projects/{id}` | Delete a project |
| `GET` | `/projects/{id}/bindings` | A project's role bindings |
| `POST` | `/projects/{id}/bindings` | Grant a role on the project to a user, team or token; a user may be given as `{"type": "User", "email": …}` (a verified address in your directory; none: `400 invalid`, several: `409 ambiguous`) |
| `DELETE` | `/projects/{id}/bindings/{link}` | Remove a binding |
| `GET` | `/system/bindings` | Host role bindings: the cluster's and every host's (`node`: one node's host only) |
| `POST` | `/system/bindings` | Grant a host role, cluster-wide or, with `node` (id or name), on one node's host (`role.auditor`, `role.net-admin`, `grant.host-paths`) |
| `DELETE` | `/system/bindings/{link}` | Remove a host role binding |
| `GET` | `/tokens` | Your API tokens (all, for administrators) |
| `POST` | `/tokens` | Create a token, personal or for a service account; the secret is returned once |
| `DELETE` | `/tokens/{id}` | Revoke a token |
| `GET` | `/users` | List users and their identities |
| `POST` | `/users` | Create a user: `{display_name, identities}`, or pre-add one by email before they sign in with `{pending: {email, connector, tenant, role}}` (an enabled `oidc`, `google` or `jumpcloud` connector that isn't provisioned; `role` `member`, `role.tenant-admin` or `role.tenant-auditor`, default `member`) |
| `PATCH` | `/users/{id}` | Change a user; for a user a SCIM connector manages (`managed_by`), its display name, and enabling it after its IdP disabled it, are `409 managed_by_connector` |
| `DELETE` | `/users/{id}` | Delete a user with its sign-in methods, sessions, personal tokens, team memberships, role bindings and tenant memberships; answers how many of each went. `409 managed_by_connector` for a managed user that is still enabled |
| `POST` | `/users/{id}/identities` | Link a login identity to a user (providers `pam`, `unix` or `oidc:<issuer>`) |
| `DELETE` | `/users/{id}/identities/{key}` | Remove a sign-in method, yours or (as an administrator) anyone's, never the last unless the user is disabled (`end_sessions`); a passkey's identity takes the passkey with it |
| `GET` | `/users/{id}/passkeys` | A user's passkeys: `{passkeys, rp_id}`; yours, or anyone's with `listUsers` |
| `PATCH` | `/users/{id}/passkeys/{passkey}` | Rename one of your passkeys (`{name}`, 1–64 printable characters); only its user may |
| `DELETE` | `/users/{id}/passkeys/{passkey}` | Remove a passkey, yours or (as an administrator) anyone's; `409 last_identity` if it would leave none, or a single passkey alone |
| `GET` | `/users/me` | Same as `GET /auth/whoami` |
| `PATCH` | `/users/me` | Change your own profile (e.g. `default_project`) |
| `GET` | `/users/me/ssh-keys` | Your SSH public keys, to prefill a guest credential: your local account's, or, without one here, those of a pulled connector's SSH key field; `source` says which (`local`, `connector:<id>`) |
| `GET` | `/teams` | List teams |
| `POST` | `/teams` | Create a team |
| `PATCH` | `/teams/{id}` | Change a team (`409 managed_by_connector` for a team a SCIM connector manages) |
| `DELETE` | `/teams/{id}` | Delete a team (`409 managed_by_connector` for a managed team) |
| `PUT` | `/teams/{id}/members/{user}` | Add a member |
| `DELETE` | `/teams/{id}/members/{user}` | Remove a member's manual membership; one a SCIM connector gave is `409 managed_by_connector` |
| `GET` | `/authz/policies` | List site Cedar policies |
| `GET` | `/authz/policies/{id}` | Get a policy |
| `GET` | `/authz/policies/{id}/versions` | A policy's history |
| `PUT` | `/authz/policies/{id}` | Create or replace a policy (with its current `version`) |
| `DELETE` | `/authz/policies/{id}` | Delete a policy |
| `POST` | `/authz/validate` | Check a policy without saving it |
| `POST` | `/authz/simulate` | Decide requests under the current policies plus proposed changes |
| `POST` | `/authz/reload` | Reload policies |
| `GET` | `/audit` | The audit log, newest first (`since`, `limit`, `project`, `user`, `order_by`, `ascending`, `page_token`; `directory`: a hosted directory's own log) |

### Tenants and login connectors

| Method | Path | What it does |
|---|---|---|
| `GET` | `/tenants` | Tenants you can see (`page_size`, `page_token`) |
| `POST` | `/tenants` | Create a tenant; with `first_admin: {email, connector, days}`, also invite its first `tenant-admin` (the link in `invitation_link`, once). A user who isn't a directory administrator creates one of their own where the directory allows it ([self-service](../user-guide/projects.md#a-tenant-of-your-own)): `slug` and `display_name` only, `403` where it doesn't, `409 tenant_limit` over its limits |
| `GET` | `/tenants/{id}` | Get a tenant |
| `PATCH` | `/tenants/{id}` | Change a tenant |
| `DELETE` | `/tenants/{id}` | Delete a tenant (`409 tenant_in_use` while it has projects); a self-service tenant's `tenant-admin` may delete it where the directory allows it. Needs a recent login |
| `POST` | `/tenants/{id}/suspend` | Suspend a tenant |
| `POST` | `/tenants/{id}/resume` | Resume a tenant |
| `POST` | `/tenants/{id}/approve` | Approve a pending self-service tenant (`directory.tenants`); until then its members can't create projects (`403 tenant_pending`) |
| `GET` | `/tenants/{id}/federations` | The tenant's [workload federations](../operator-guide/workload-federation.md) (CI issuers it trusts) |
| `POST` | `/tenants/{id}/federations` | Trust a CI or workload issuer: `{federation: {id, display_name, issuer, audience, enabled, rules: [{match, service_account, ttl_secs}]}}` → `201`. Needs a recent login. The issuer is read at once (`422 issuer_unreachable`); rules pin `repository`, `project_path` or `sub` with exact values and name service-account token ids of the tenant's projects (`422 invalid_federation`) |
| `GET` | `/tenants/{id}/federations/{federation}` | Get a federation |
| `PATCH` | `/tenants/{id}/federations/{federation}` | Change `display_name`, `issuer`, `audience`, `enabled` or `rules` (`{changes: {…}, update_mask?}`; `rules` replaces them all). Needs a recent login |
| `DELETE` | `/tenants/{id}/federations/{federation}` | Remove a federation; the tokens it gave stop working. Needs a recent login |
| `GET` | `/directory/keys` | The directory's issuer URL (`issuer`, `issuer_fixed`) and its token signing keys: `{keys: [{kid, alg, created_at, retired_at, published_until, active}]}`; never a private part |
| `POST` | `/directory/keys/rotate` | A new active signing key; the previous one stays published until its tokens expire. Needs a recent login |
| `GET` | `/directory/kubernetes-authentication?audience=<aud>` | What a Kubernetes API server needs to accept the directory's VM identity tokens: `{issuer, trust_domain, authentication_configuration, role_binding}`, the first an `AuthenticationConfiguration` (`apiserver.config.k8s.io/v1`) with the directory's `jwt` entry, the second an example `RoleBinding`, both YAML. `certificate_authority` (PEM) adds the issuer's CA; `tenant` and `project` (slugs, together) fill the binding. Any signed-in user; `400` without an audience, `409 no_issuer` without an issuer URL |
| `GET` | `/directory/vault-authentication?audience=<aud>&tenant=<t>&project=<p>` | What a Vault or OpenBao JWT auth mount needs to accept the directory's VM identity tokens, and a role for one project's VMs: `{issuer, trust_domain, config, role_name, role}`, `config` and `role` JSON bodies for `write auth/<mount>/config` and `write auth/<mount>/role/<role_name>`. The mount reads the keys by discovery; `certificate_authority` (PEM) adds the issuer's CA. `role` names the role (default `<tenant>-<project>`), `policies` its policies, comma-separated (default the role's name). Any signed-in user; `400` without an audience, a tenant or a project, `409 no_issuer` without an issuer URL |
| `GET` | `/directory/settings` | The caller's directory's settings: `{settings: {tenant_label: {singular, plural}, self_service: {enabled, creator_teams, max_per_user, max_total, approval_required, slug_prefix, admins_may_delete, auto_create}}}` (`directory.read`) |
| `PUT` | `/directory/settings` | Replace them (`{settings}`; an absent part takes its defaults: *Tenant*/*Tenants*, self-service off, 3 per user); teams by id or name, answered as ids (`directory.tenants`) |
| `GET` | `/directory/clusters` | Clusters of other organizations this directory trusts: `{clusters: [{id, name, api, whole, admit, tenants: [{id, slug, status}], created_at}]}`; `whole`: trusted as a whole, its tenants opting in without an offer, `admit` how the cluster treats them (`directory.read`) |
| `POST` | `/directory/clusters` | Redeem a cluster's directory offer: `{offer: "gxo_…", auto_opt_in?}` → `201 {cluster}`. The cluster trusts this directory as a whole from then on; a cluster already trusted through tenant offers keeps its tenants. A tenant offer is refused here (`400 offer_refused`): its tenant's administrator redeems it. Needs a recent login (`directory.tenants`) |
| `PATCH` | `/directory/clusters/{cluster}` | `{auto_opt_in}`: the directory opts each of its tenants in by itself, new ones too, and does so at once. Needs a recent login (`directory.tenants`) |
| `DELETE` | `/directory/clusters/{cluster}` | End this directory's trust with the cluster as a whole, every tenant's too; the cluster is told. Needs a recent login (`directory.tenants`) |
| `GET` | `/d/{directory}/.well-known/openid-configuration` | Public: the directory's OIDC discovery document (`issuer`, `jwks_uri`, ES256) |
| `GET` | `/d/{directory}/jwks.json` | Public: the directory's signing keys as a JWKS, cacheable for 5 minutes |
| `GET` | `/d/{directory}/authorize` | Public, OAuth 2.0: the code flow with PKCE (S256) for client `gxctl` and a loopback `redirect_uri` (`http://127.0.0.1:<port>/…`); approved by the browser's session, or the web UI logs in first |
| `POST` | `/d/{directory}/device_authorization` | Public, RFC 8628: `client_id=gxctl` → `{device_code, user_code, verification_uri, verification_uri_complete, expires_in, interval}`; the code is approved on the web UI's `/device` page |
| `POST` | `/d/{directory}/token` | Public, form-encoded: `grant_type` `authorization_code`, `refresh_token` or `urn:ietf:params:oauth:grant-type:device_code`, `client_id=gxctl`; `resource=urn:glidex:cluster:<id>` adds an access token for that cluster. Answers `{refresh_token, id_token, access_token?, expires_in?}`; a refresh token works once, and using an old one again ends its chain. Errors are OAuth's (`invalid_grant`, `invalid_target`, `authorization_pending`, `slow_down`, …) |
| `POST` | `/d/{directory}/revoke` | Public, RFC 7009: `token=<refresh token>` ends its chain and the access tokens it gave |
| `POST` | `/d/{directory}/device/inspect` | What a device code is for (`{user_code}`), for the web UI's `/device` page |
| `POST` | `/d/{directory}/device/answer` | Approve or refuse a device code (`{user_code, approve}`) |
| `GET` | `/tenants/{id}/members` | List explicit members |
| `POST` | `/tenants/{id}/members` | Add a member; a user by id or by `email`, as for project bindings |
| `DELETE` | `/tenants/{id}/members/{principal}` | Remove a member (`user:<id>` or `team:<id>`) |
| `GET` | `/tenants/{id}/bindings` | Tenant role bindings |
| `POST` | `/tenants/{id}/bindings` | Grant a tenant role; a user by id or by `email` |
| `DELETE` | `/tenants/{id}/bindings/{link}` | Remove a tenant role binding |
| `GET` | `/tenants/{id}/device-pools` | The tenant's pools on this cluster, with what they hold |
| `PUT` | `/tenants/{id}/device-pools` | Replace the tenant's pools: `{pools: [{name, from, max, projects}]}` |
| `GET` | `/tenants/{id}/invitations` | A tenant's invitations, never their secrets |
| `POST` | `/tenants/{id}/invitations` | Invite an email address (`{email, role, connector, days}`); the link is returned once |
| `DELETE` | `/invitations/{id}` | Revoke an invitation |
| `GET` | `/admissions` | Tenants admitted on this site, with their caps |
| `POST` | `/admissions/offers` | Offer an admission to a tenant of another directory: `{tenant, directory, cap?, days?}` → `201 {offer, token}`; the `gxo_…` token (shown once) is what that tenant's administrator redeems at their directory. Needs a recent login |
| `GET` | `/admissions/offers` | Open and redeemed offers (never their secrets) |
| `DELETE` | `/admissions/offers/{id}` | Revoke an offer. Needs a recent login |
| `GET` | `/admissions/directories` | The directories of other organizations this cluster trusts, with their admitted tenants |
| `PATCH` | `/admissions/directories/{id}` | How long a trusted directory's credentials stay good without its feed: `{max_staleness_minutes}` (at least 1; absent: the cluster's default, `trust.default_max_staleness_minutes`); `{id}` is its `trusted-…` id |
| `PUT` | `/admissions/directories/{id}/admission` | How a directory trusted as a whole has its tenants' opt-ins treated: `{admit?: ADMIT_SETTING_OPEN \| ADMIT_SETTING_APPROVAL, cap?}`; a new cap applies to later admissions only. `{id}` is its `trusted-…` id or its issuer |
| `POST` | `/admissions/directories/{id}/approve` | Admit a pending opt-in of one of its tenants, with the directory's default cap: `{tenant}` |
| `POST` | `/admissions/directories/{id}/reject` | Refuse a pending opt-in: `{tenant}` |
| `DELETE` | `/admissions/directories/{id}` | End the trust of a directory trusted as a whole: every tenant of it leaves, and the directory is told |
| `GET` | `/admissions/auto` | Automatic admission per hosted directory: `{auto_admissions: [{directory_id, mode, cap, follow_default, by, at}]}` |
| `PUT` | `/admissions/auto/{directory}` | Admit new tenants of a directory this cluster hosts by itself: `{mode: AUTO_ADMISSION_MODE_SELF_SERVICE \| AUTO_ADMISSION_MODE_ALL, cap, follow_default?}`; answers `{auto_admission, updated}`, `updated` being the admissions that took the new cap. Needs a recent login |
| `DELETE` | `/admissions/auto/{directory}` | Turn it off; admissions it made stay. Needs a recent login |
| `GET` | `/tenants/{id}/clusters` | The clusters of other organizations the tenant uses, each with `status` (`ADMITTED`, or `PENDING`/`REFUSED` for an opt-in without an offer) and `whole` (the directory trusts it as a whole); `?available=true` adds those the directory trusts as a whole that the tenant hasn't opted in to (`AVAILABLE`) |
| `POST` | `/tenants/{id}/clusters` | Redeem a cluster's offer: `{offer: "gxo_…"}` → `201 {cluster}`. This directory and the cluster trust each other for the tenant from then on. Or opt in to a cluster the directory trusts as a whole, with no offer: `{cluster: "<id>"}` → `201 {cluster}`, its `status` `ADMITTED` or `PENDING` by the cluster's setting; `403 opt_in_refused` when it refuses (asking again is allowed), `404` for a cluster not trusted as a whole. Needs a recent login |
| `DELETE` | `/tenants/{id}/clusters/{cluster}` | Stop using that cluster, or withdraw a pending opt-in; it is told. Needs a recent login |
| `GET` | `/directories` | The directories this host serves (`id`, `name`, `issuer`, `trust_domain`, `created_at`); the operator's, who sees nothing inside them |
| `POST` | `/directories` | `{id, name, owner, admin_email, days?, trust_domain?}` → `201 {directory, invitation_link}`: a directory, its owner tenant, and an invitation for its first administrator, who signs in with a passkey; the link is shown once. Needs a recent login |
| `DELETE` | `/directories/{id}` | Delete a directory nobody uses yet (no user, connector or project: else `409 directory_not_empty`); `local` stays. Needs a recent login |
| `GET` | `/directories/{id}/bindings` | Who holds the directory's roles (`role.directory-admin`, `role.directory-auditor`); `{id}` is `local` for a host's own. For its owner tenant's members with a directory role; anyone else gets `404` |
| `POST` | `/directories/{id}/bindings` | Give a directory role: `{role, principal}`, a user by id or by `email`, or a team, who must be a member of the directory's owner tenant (else `422 not_owner_member`). `directory-admin` only; needs a recent login |
| `DELETE` | `/directories/{id}/bindings/{link}` | Remove one; the directory's last `role.directory-admin` stays (`409 last_admin`). `directory-admin` only; needs a recent login |
| `PUT` | `/admissions/{tenant}` | Admit a tenant or change its cap |
| `DELETE` | `/admissions/{tenant}` | Remove an admission |
| `GET` | `/connectors` | List login connectors |
| `POST` | `/connectors` | Create a connector (`pam`, `oidc`, `google` or `jumpcloud` settings) |
| `GET` | `/connectors/{id}` | Get a connector (secrets show only whether they are set); a pulled one has `sync` (its settings) and `sync_status` (the last run) |
| `PATCH` | `/connectors/{id}` | Change a connector; `provisioning` (`none`; `scim` for `oidc` and `jumpcloud`, or `pull` for a Google Workspace connector, both with `jit` off), `group_mode` (`mapped`, or `auto` when provisioned) and `sync` (`interval_minutes`, `max_disable`, `admin_email`, `groups`, `ssh_keys_field`) are fields like the others |
| `DELETE` | `/connectors/{id}` | Delete a connector and its SCIM tokens; `?users=detach` keeps the users it provisions enabled (the default, `?users=disable`, disables them). Answers `200 {users, teams}`: how many it released |
| `PUT` | `/connectors/{id}/secrets/{field}` | Set a connector secret (write-only) |
| `POST` | `/connectors/{id}/test` | Test a connector step by step |
| `POST` | `/connectors/{id}/sync` | Run a pulled connector's sync now: `{status}`, with `state` (`SYNC_STATE_OK`, `_FAILED`, `_BLOCKED`), `started_at`, `finished_at`, `changes` (`created`, `adopted`, `updated`, `disabled`, `enabled`), `error`, `would_disable` and `last_applied_at`. `{confirm: true}` applies one the safety stop blocked, and needs a recent login |
| `GET` | `/connectors/{id}/scim-tokens` | A SCIM connector's tokens (never the tokens) and its endpoint path |
| `POST` | `/connectors/{id}/scim-tokens` | Make a SCIM token (`{name, days}`, 1–365 days, default 180; at most five live per connector): `201 {token, secret, path}`, the `gxs_` secret shown once. Needs a recent login; `409 not_provisioned` unless the connector is `provisioning: scim` |
| `DELETE` | `/connectors/{id}/scim-tokens/{token}` | Revoke a SCIM token |

### Trust between organizations

Clusters and directories of different organizations call these on each
other once an admission offer is redeemed. They take no user
credential: each request is signed with the peer's key. Every refusal
answers the same way; the reason is in the audit log. Clients don't
call them.

| Method | Path | What it does |
|---|---|---|
| `POST` | `/trust/v1/redeem` | At a cluster: a directory redeems an admission offer |
| `POST` | `/trust/v1/end` | At a cluster: a trusted directory ends a tenant's trust |
| `POST` | `/d/{directory}/trust/v1/end` | At a directory: a trusted cluster stops admitting one of its tenants |
| `POST` | `/d/{directory}/trust/v1/logout` | At a directory: a trusted cluster's session ended, so its login chain ends (`{cluster_id, sid}`); `204` |
| `POST` | `/d/{directory}/feed/v1` | At a directory: the snapshot for a cluster (`{cluster_id, revision}`): the tenants opted in to it, their projects, members and role links, and the directory's keys; `304` when the cluster's revision is current |
| `POST` | `/d/{directory}/feed/v1/report` | At a directory: a cluster's report on the tenants opted in to it (`{cluster_id, report, ui_callback}`) |

### SCIM 2.0, for identity providers

A connector with `provisioning: scim` serves a SCIM 2.0 endpoint for its
IdP (see [Provisioning with
SCIM](../operator-guide/authentication.md#provisioning-with-scim)):

- `https://host.example.org:8841/scim/v2/c/{id}` on the API, and
  `https://host.example.org:5173/api/scim/v2/c/{id}` through the web UI.
- The IdP sends one of the connector's tokens:
  `Authorization: Bearer gxs_<token>`. Nothing else opens it: not an API
  token, not a session, not another connector's SCIM token.
- Bodies and answers are `application/scim+json`; errors are SCIM error
  bodies (`{"schemas": [...], "status": "400", "scimType": "invalidFilter", "detail": "..."}`),
  not Glidex errors.

| Method | Path (under `/scim/v2/c/{id}`) | What it does |
|---|---|---|
| `GET` | `/ServiceProviderConfig`, `/Schemas`, `/ResourceTypes` | What the endpoint supports |
| `GET` | `/Users` | The connector's users (`filter`, `startIndex`, `count`) |
| `POST` | `/Users` | Create a user; adopts a user that logged in through the connector before it was provisioned, with the same user name or email |
| `GET`, `PUT`, `PATCH`, `DELETE` | `/Users/{uid}` | Read, replace, change, or remove a user |
| `GET` | `/Groups` | The connector's groups (`filter`, `startIndex`, `count`) |
| `POST` | `/Groups` | Create a group |
| `GET`, `PUT`, `PATCH`, `DELETE` | `/Groups/{gid}` | Read, replace, change (members too), or delete a group |

- **Filters**: `eq` only. Users by `userName`, `externalId`, `emails`
  (or `emails.value`) and `displayName`; groups by `displayName` and
  `externalId`.
- **Paging**: `startIndex` (from 1) and `count`, at most 200 a page
  (100 by default).
- **PATCH**: `add`, `replace` and `remove`, with or without a `path`, in
  the forms Entra, Okta and JumpCloud send: `active` (also as the string
  `"False"`), `userName`, `externalId`, `displayName`, `name.givenName`,
  `name.familyName`, `emails[type eq "work"].value`; a group's
  `displayName` and `members` (a list, or `members[value eq "<id>"]`).
  Attributes Glidex doesn't keep are ignored.
- **Not supported**: bulk, sorting, ETags, `/Me`, password changes.
- **Users**: `active: false` disables the user (sessions end, personal
  tokens are revoked, it leaves the IdP's teams); `active: true` enables
  it again only if the IdP disabled it, never after an administrator
  did. `DELETE /Users/{uid}` disables the user and ends its link to the
  IdP; the user and its history stay.
- **Groups**: with `group_mode: auto` each group is a managed team;
  with `mapped`, a group named in `group_teams` fills that team.

| Status | `scimType` | Meaning |
|---|---|---|
| 400 | `invalidFilter` | A filter other than those above |
| 400 | `invalidSyntax`, `invalidValue`, `noTarget` | A body that isn't JSON, a bad value, a `remove` without a path |
| 401 | | No token, or a wrong, expired or revoked one (the same answer each time) |
| 403 | | The connector is disabled or isn't `provisioning: scim` |
| 404 | | No such user or group of this connector |
| 409 | `uniqueness` | A `userName` or group the connector already has |
| 413 | | A body over 1 MiB |
| 429 | `tooMany` | Over 20 requests a second (with a short burst) per connector; retry after `Retry-After` seconds |

Every write is in the [audit log](../operator-guide/access-control.md#audit-log)
as `system:scim:<connector-id>`, never with the token.

### Token exchange, for workloads

`POST /auth/exchange` takes a workload's JWT (from GitHub Actions,
GitLab CI, Kubernetes or another OIDC issuer) and answers a Glidex token
acting as a service account, through one of a tenant's [workload
federations](../operator-guide/workload-federation.md). It needs no
other credential: the JWT is the credential. The shape is RFC 8693's,
as `application/x-www-form-urlencoded` or JSON:

| Field | Value |
|---|---|
| `grant_type` | `urn:ietf:params:oauth:grant-type:token-exchange` |
| `subject_token_type` | `urn:ietf:params:oauth:token-type:jwt` |
| `subject_token` | The workload's JWT (at most 16 KiB) |
| `federation` | `<tenant slug>/<federation id>` |

```bash
curl --fail-with-body --cacert tls.crt https://host.example.org:8841/auth/exchange \
  --data-urlencode grant_type=urn:ietf:params:oauth:grant-type:token-exchange \
  --data-urlencode subject_token_type=urn:ietf:params:oauth:token-type:jwt \
  --data-urlencode subject_token=<oidc-token> \
  --data-urlencode federation=acme/github
# {"access_token": "<token>", "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
#  "token_type": "Bearer", "expires_in": 900}
```

Answers carry `Cache-Control: no-store`. Errors are OAuth error bodies
(`{"error": "invalid_grant", "error_description": "..."}`), not Glidex
errors:

| Status | `error` | Meaning |
|---|---|---|
| 400 | `invalid_request` | A wrong `grant_type` or `subject_token_type`, no `subject_token`, or `federation` not `<tenant>/<id>`; a body that isn't a form or a JSON object |
| 400 | `invalid_grant` | The token can't be exchanged: the same answer for every reason (an unknown or disabled federation, a bad signature, a wrong issuer or audience, an expired or over-long token, no matching rule, a token already exchanged, a gone service account). The reason is in the audit log |
| 429 | `slow_down` | Over 30 exchanges a minute for this federation |

Each workload token is exchanged once. Every exchange is in the
[audit log](../operator-guide/access-control.md#audit-log) as
`exchangeToken` by `system:federation:<tenant>/<id>`, never with the
JWT.

### Passkeys

The web UI's passkey ceremonies are REST only, WebAuthn JSON in and out
(see [Passkeys](../operator-guide/authentication.md#passkeys)). Each
needs a browser `Origin` on an `https` page (or `http://localhost`)
under the passkeys' domain (`400 invalid` otherwise), and a start sets a
short-lived cookie its finish must send back.

| Step | Body | Answer |
|---|---|---|
| `POST /auth/passkeys/register/start` | `{name}` (empty: `Passkey`; up to 64 characters) | `PublicKeyCredentialCreationOptions`. From a browser session only (a token is `403`), after a recent login; at most 10 per user (`409 too_many_passkeys`) |
| `POST /auth/passkeys/register/finish` | The browser's credential (`PublicKeyCredential.toJSON()`) | `201 {passkey: {id, name}}`, or `400 passkey_not_added` |
| `POST /auth/passkeys/login/start` | none | `PublicKeyCredentialRequestOptions`, with user verification required |
| `POST /auth/passkeys/login/finish` | The browser's credential, likewise | `whoami` and a session cookie (method `passkey`, multi-factor), or `401 passkey_refused`; `429 slow_down` after 10 attempts a minute |

A passkey (`GET /users/{id}/passkeys`) has `id` (its credential id,
base64url), `name`, `algorithm` (`ES256`, `EdDSA` or `RS256`),
`backed_up` (synced by its provider), `created_at` and `last_used_at`.
With `auth.passkeys.enabled` off, the ceremonies are
`404 passkeys_disabled`.

### Cluster and nodes

Administrator operations; see [Clusters](../operator-guide/clusters.md).
`gxctl cluster …` and `gxctl node …` wrap them. A node's `{id}` is its
id or its name.

| Method | Path | What it does |
|---|---|---|
| `GET` | `/cluster/status` | Raft group, nodes, versions, CA rotation (`?ports=true`: port reachability). `raft.stalled_since` while the serving server's log applies nothing; `slow_operations` while long operations need a look ([above](#get-systemoperations)) |
| `POST` | `/cluster/init` | Turn this host into a cluster of one |
| `POST` | `/cluster/join` | Join this host to a cluster with a join token |
| `POST` | `/cluster/import` | Join with this host's VMs and disks (waits for approval) |
| `POST` | `/cluster/rejoin` | Come back as the same node with a rejoin token |
| `POST` | `/cluster/leave` | Go back to standalone after this node was removed |
| `POST` | `/cluster/dissolve` | The last node ends the cluster, keeping everything |
| `POST` | `/cluster/join-tokens` | Create a one-time join token |
| `POST` | `/cluster/promote` | Promote agents to servers |
| `POST` | `/cluster/transfer-leader` | Hand the Raft leadership to another voter (`{"node": …}`, optional) |
| `POST` | `/cluster/rotate-ca` | Rotate the cluster CA (`grace_secs`); the answer names the new signing CA, how many old CAs retire and when at the latest, and the `rotate-ca` [operation](#long-operations) that follows it in `operation`: a new one, or the one already running, which follows the new CA from then on |
| `POST` | `/cluster/rotate-secrets-key` | Rotate the key that protects connector secrets |
| `GET` | `/cluster/snapshot` | Download a snapshot of the replicated store (store it like the database) |
| `GET` | `/cluster/settings/ovn` | Whether cluster networks use OVN, and its settings |
| `PUT` | `/cluster/settings/ovn` | Turn OVN on or off and set the shared edge |
| `GET` | `/cluster/settings/pci` | The device pools and grants, and whether they come from the cluster setting or this server's file |
| `PUT` | `/cluster/settings/pci` | Replace the device pools and grants (`system-admin`) |
| `GET` | `/cluster/settings/images` | The images' home datastore (`home`, `home_name`; empty: none), `cache_idle_days` (7 unless set), who set them and when |
| `PUT` | `/cluster/settings/images` | Set the images' home, `{"home": "<datastore id or name>"}`, or clear it with `""` (`image-admin`): a `shared-dir` or `hyperstor` datastore, in a cluster. With `cache_idle_days` (1 to 3650), also the days after which an idle node copy goes; left out, it stays as it was |
| `GET` | `/cluster/settings/ovn/edge-defaults` | A suggested shared edge from what the nodes report |
| `GET` | `/cluster/ovn` | OVN as it is now: databases, chassis, gateways |
| `GET` | `/cluster/ovn/tunnels` | Each node's Geneve tunnels and their state |
| `GET` | `/nodes` | List nodes; a server's status has `ui_url`, the web UI address it publishes. `status.cpu`: the host's CPU and kernel, and `kvm_cpuid`, the CPUID registers its KVM offers that a migration compares; on aarch64, `arm`: the ID registers a VM's vCPU gets there, each with its value and the bits KVM lets a VMM change as hex strings, and the SVE vector lengths (absent until the node's `glidex-kvm-cpuid.service` has run); on x86_64, `tsc_khz`, the TSC rate KVM gives a vCPU. `status.versions.pylon`: Pylon's release, where it is installed. `status.features.scx_pylon`: whether `scx_pylon` is attached |
| `GET` | `/nodes/{id}` | Get a node |
| `GET` | `/nodes/{id}/topology` | A node's NUMA nodes and PCIe tree, read on that node |
| `GET` | `/nodes/{id}/dpus` | The node's DPUs: what it reports (`status`: state, VFs, chassis), whether it is `healthy`, and netd's live `probe` (or `probe_error`) |
| `GET` | `/nodes/{id}/dpus/{dpu}/ports` | The VM ports on that DPU, as its agent lists them |
| `POST` | `/nodes/{id}/devices/{address}/prepare` | Bind a device's IOMMU group to vfio-pci on its node; `?rescan=true` removes and rescans a device already on vfio-pci first, so the IOMMU sees ATS turned on since boot |
| `POST` | `/nodes/{id}/devices/{address}/sriov` | Set a physical function's SR-IOV virtual functions: `{"vfs": N}` (0 removes them) |
| `POST` | `/nodes/{id}/devices/{address}/release` | Put a prepared device back on its drivers |
| `POST` | `/nodes/{id}/devices/{address}/cordon` | No new VM gets the device |
| `POST` | `/nodes/{id}/devices/{address}/uncordon` | Give it to new VMs again |
| `POST` | `/nodes/{id}/drain` | Stop placing VMs on a node |
| `POST` | `/nodes/{id}/undrain` | Place VMs on it again |
| `POST` | `/nodes/{id}/evacuate` | Drain a node, if it isn't already, and move its running VMs off it, one live migration at a time: `202` with the `evacuate` [operation](#long-operations) in `operation` and the VMs it means to move in `children`, or `200` with the one already running. Takes `drainNode` on the node; a VM you may not migrate (`migrateVm`) is left from the start, and listed. Needs feature level 6 on every server, else `503 operations_unavailable` |
| `POST` | `/nodes/{id}/remove` | Remove an empty node |
| `POST` | `/nodes/{id}/forget` | Forget a node that is gone for good |
| `POST` | `/nodes/{id}/purge` | Drop a forgotten node's record |
| `POST` | `/nodes/{id}/rejoin-token` | Token for a node to rejoin as itself |
| `POST` | `/nodes/{id}/detach` | Detach a node with its resources, back to standalone (`map_networks`, `with_access`); the answer names the networks it maps or drops in `network_names` (id → name), and the `detach` [operation](#long-operations) that follows it in `operation`. Asked again while the node is frozen: the same plan and its running operation. With `abort`: cancel a detach (through its operation, which the answer's `operation` names); with `departed`: forget the departed node |
| `PUT` | `/nodes/{id}/ovn` | A node's `br-int` datapath and physical network mappings |
| `POST` | `/nodes/{id}/spare-image-files/delete` | Delete image files a node holds that nothing records |
| `GET` | `/departures` | Detaches in progress or done, with `network_names` as the detach saw them |
| `GET` | `/imports` | Import plans |
| `GET` | `/imports/{plan}` | One plan and what it brings |
| `POST` | `/imports/{plan}/approve` | Approve a plan with mappings (`dry_run` checks only) |
| `POST` | `/imports/{plan}/reject` | Reject a plan |

### Long operations

An action that outlives its request (a migration, a disk move, an image
import) is a long operation: a record you can find by id, list, follow
and cancel, kept a week after it ends. Each has a `kind`, a `target`
(`vm:7f…`, `cluster`), a `state` (`OPERATION_STATE_RUNNING`, `…_DONE`,
`…_FAILED`, `…_CANCELLED`), progress (`done` of `total`, in `unit`),
`phase`, `message`, its failed tries (`attempts`, `last_error`,
`next_try_unix`), `deadline_unix`, who started it (`created_by`,
`started_unix`), when it ended (`finished_unix`), the target's `project`
and `tenant`, and a cancel asked for (`cancel_requested_by`,
`cancel_requested_unix`). A failed try is retried after a wait that
doubles from 1 s up to 5 minutes; an operation past its deadline ends as
failed.

You see an operation if you can read its target; one you can't is
`404 not_found`, and lists leave it out. Cancelling one takes the action
that starts its kind, and is audited under that action. A cancel asks;
the operation ends as `…_CANCELLED` at its next step, after undoing what
its kind can. `gxctl op …` wraps these routes.

Kinds:

| Kind | Target | Started by | Progress | Cancel |
|---|---|---|---|---|
| `migrate` | `vm:<id>`; read with `readVm` | `POST /vms/{id}/migrate` (`migrateVm`) | `phase` is the migration's (`preparing`, `copying`, `switching`, `cancelling`); `done` of `total` is the memory sent of the VM's, in `bytes` (the VM's `migration.bytes`, capped at `total`; 0 until the copy starts), and `message` names the pass | Takes `migrateVm`. Before the guest has moved, the migration is cancelled and the operation ends `…_CANCELLED` once both nodes have let go; after, the migration finishes and the operation ends `…_DONE` |
| `move-disk` | `disk:<id>`; read with `readDisk` | `POST /disks/{id}/move` (`moveDisk`) | `phase` is `copying`, `pending` while it waits for its image on the destination, or `cancelling` once its cancel reached the node that copies; onto hyperstor from another kind of datastore also `preparing` while a server makes the volume, `checking` while the copy is read back, and `stopping` while the volume of a failed move is removed; `message` names the datastore and the node that copies. `done` of `total` is the bytes copied of the disk's size, in `bytes`: what the copy on the destination takes so far, recorded by the node that copies at most every 2 s, capped at `total` and never going back. A sparse disk's copy writes only its data, so `done` can end short of `total`. Between two hyperstor pools, `done` is what hyperstor's own move has gone through (it counts MiB), looked at every 2 s by the server that follows it | Takes `moveDisk`. Before the copy is in place on the destination, the node that copies stops it, deletes its partial copy, and the disk stays where it was: the operation ends `…_CANCELLED`. After, the move finishes and the operation ends `…_DONE`. Between two hyperstor pools, the cancel is hyperstor's `CancelOperation`, and its switch to the new pool is the point after which the move finishes |
| `import-image` | `image:<id>`; read with `readImage` | `POST /images` from the catalog, a URL or the firmware catalog, when it downloads; `POST /images/{id}/retry` (`pullImage`) | `phase` is `downloading`, `verifying`, `extracting` (a catalog pull's kernel, once the image is ready, or a kernel image's own extraction), or `deleting` once its image is being deleted; `done` of `total` is the bytes received of the download's size, in `bytes` (`total` 0 when the server didn't say). When a change of leader restarts the download from zero, `done` goes back, and `message` says `restarted on a new leader` | Takes `deleteImage` on the image, and is audited under it: the cancel deletes the image with its partial download, as `DELETE /images/{id}` does, and the operation ends `…_CANCELLED`. A delete refused (a disk waiting for the image) is the answer, and cancels nothing |
| `detach` | `node:<id>`; read with `readNode` | `POST /nodes/{id}/detach` (`detachNode`), once every server has feature level 6 | `phase` is `frozen` while the node takes its bundle (`message`: `waiting for <node> to take its bundle`); no progress count. It ends `…_DONE` at the commit, its message saying what left with the node, that it becomes a standalone host, and, for a server, that a CA rotation follows; `…_FAILED` when the plan's deadline aborted it (`<node> didn't take its bundle within N s`), or its plan is gone | Takes `detachNode` (on the cluster). Aborts the plan, as `{"abort": true}` does, and the node returns to `Active`: the operation ends `…_CANCELLED`. After the commit the abort is refused, and the operation ends `…_DONE` |
| `evacuate` | `node:<id>`; read with `readNode` | `POST /nodes/{id}/evacuate` (`drainNode`), once every server has feature level 6 | `phase` is `migrating`, then `cancelling` after a cancel; `done` of `total` is the VMs dealt with, of the running VMs it set out to move (unit `vms`), and `message` names the VMs migrating. It starts one `migrate` operation per VM, its children, as the person who started it, one at a time (`cluster.evacuate_parallel`), the scheduler choosing each target; a VM already migrating is followed as its child. `GET /operations/{id}` and `WatchOperation` answer each VM in `children`: its `operation`, its `outcome` (`waiting`, `starting`, `migrating`, `moved`, `left`, `cancelled`, `stopped`, `gone`) and why it was left. It ends `…_DONE` when every running VM has moved (or stopped, or was deleted, meanwhile), else `…_FAILED`, its message listing each VM left and why; stopped VMs still placed on the node are listed, not moved. Nothing is stopped, and the node stays draining | Takes `drainNode` on the node. Cancels each running child through its operation, as you: before its switch the VM stays, after it the VM finishes moving. It ends `…_CANCELLED` once they have ended, with the counts moved, left and not reached. Cancelling one child alone leaves that VM, and the evacuation carries on |
| `rotate-ca` | `cluster`; read with `readCluster` | `POST /cluster/rotate-ca` (`rotateCa`), and the leader's own rotations (after a server leaves, a year before the CA expires), as `system:ca`; once every server has feature level 6. A start while one runs is followed by the running one | `phase` is `renewing`; `done` of `total` is the nodes the new CA issued a certificate to, of every node (unit `nodes`), and `message` says when the old CA retires. When another rotation replaces it, it follows the newer CA: its progress goes back and its message says it started again (and why, when a server left). It ends `…_DONE` once the old CA retired, its message naming any node still on the old CA, which needs a rejoin token | Refused: `409 conflict`, `a CA rotation can't be cancelled`, with `details.operation` |

A `migrate` operation follows the VM's `migration` and ends with it:
`…_DONE` when the VM has moved, `…_FAILED` with the migration's reason,
`…_CANCELLED` when it failed after a cancel was asked (through the
operation or `POST /vms/{id}/migrate/cancel`, which cancels through the
operation). It has no deadline of its own: the migration's time limits
end it. While it runs, an action the migration refuses answers `409
migrating` with the operation's id in `details.operation`. Its cancel is
audited as the user who asked, under `migrateVm`; the migration's cancel
it then asks, and its end, as `system:migration`, with the operation id
and who started it.

A `move-disk` operation follows the disk's move and ends with it:
`…_DONE` when the disk is on the destination datastore, `…_FAILED` when
the move failed (the message says why, as the disk's `MoveFailed` event
does) or the disk was deleted with its VM before the move ended, and
`…_CANCELLED` when it ended elsewhere after a cancel was asked (the disk
has the event `MoveCancelled`). It has no deadline of its own, but a
move that waits for its image on the destination (phase `pending`) for
more than an hour fails, with the reason. While it
runs, the disk names it in `operation`, and what the move refuses
answers `409 conflict` with its id in `details.operation`. Its cancel is
audited as the user who asked, under `moveDisk`; the move's cancel it
then asks, and its end, as `system:disk-move`, with the operation id and
who started it. A move whose disk is moved by a node of a release before
feature level 5 runs without an operation, as before, and can't be
cancelled.

An `import-image` operation follows its image's `status` and ends with
it: `…_DONE` when the image is ready (for a catalog pull, once its kernel
has been extracted too, or has failed: then the message says so),
`…_FAILED` with the download's reason, and `…_CANCELLED` when the image
was deleted, through its cancel or `DELETE /images/{id}`. A retry of a
failed image is a new operation. It has no deadline of its own: the
download's own tries end it. Its cancel, or the delete, is audited as the
user who asked, under `deleteImage`; its end as `system:image-import`,
under `pullImage`, with the operation id and who started it. Pulls start
operations only once every server runs feature level 5; before, a pull
runs as before, without one.

In a cluster where some servers still run a release without long
operations, there are none: lists are empty, and starting one is `503
operations_unavailable`.

| Method | Path | What it does |
|---|---|---|
| `GET` | `/operations` | Operations you can see, newest first. Filters: `kind`, `target`, `state` (`running`, `done`, `failed`, `cancelled`), `project` (id or name) |
| `GET` | `/operations/{id}` | One operation; with `?wait=N`, held until it ends or `N` seconds pass (at most 300) |
| `POST` | `/operations/{id}/cancel` | Ask it to stop; answers it, still running until its runner ends it. One that has ended is answered as it is |
| `GET` | `/system/operations` | How operations go, and the ones that need a look (below; host administrators) |

#### `GET /system/operations`

How the cluster's operations go, for those who watch it. It takes
`readSystemStatus`, as `/system/reconcile` (a host administrator's), and
shows every operation, whatever its target. It is the cluster's, not one
host's: `X-Glidex-Target-Node` doesn't apply.

```json
{
  "enabled": true,
  "kinds": {
    "migrate": {
      "running": 2,
      "ended_last_hour": { "done": 5, "failed": 1, "cancelled": 0 },
      "oldest_running_secs": 340
    }
  },
  "slow": [
    { "id": "0123456789abcdef", "kind": "migrate", "target": "vm:7f…",
      "attempts": 3, "last_error": "…", "reason": "retrying", "age_secs": 340 }
  ]
}
```

- `kinds`: each kind with an operation running or ended in the last
  hour: how many run, how many ended in the last hour by how, and the
  oldest running one's age in seconds (absent when none runs).
- `slow`: the running operations that need a look, oldest first.
  `reason` is `retrying` once 3 tries or more have failed, or `near
  deadline` when less than a tenth of the time it was given is left (one
  that is both is `near deadline`). An operation with no deadline is
  never near it.
- `enabled` is `false`, and the rest empty, while some server of the
  cluster runs a release without long operations.

`cluster status` carries the slow ones too (`slow_operations`: their
`count`, and the oldest 5 with `id`, `kind`, `target`, `reason` and
`attempts`), which `gxctl cluster status` prints as `SLOW OPERATIONS`
and the Cluster page as a card.

### System

| Method | Path | What it does |
|---|---|---|
| `GET` | `/watch` | Live change events (server-sent events; above) |
| `GET` | `/system/reconcile` | Controller status: runner, networking helper, queue, unknown VMs (host administrators) |
