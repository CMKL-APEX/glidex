# Metrics

Status: **design settled** (D1–D4 chosen by the owner on 2026-12-07;
D5–D14, which follow from them and the code, accepted by the owner the
same day with this spec). MX1–MX3 built (§12); MX4's host check passed on the test cluster (§8.1), with a real Prometheus. Answers
[34-operations.md](34-operations.md) O6 and the Prometheus item of
[13-metering.md](13-metering.md) §16. Extends
[11-security.md](11-security.md) (a new action and role),
[14-clustering.md](14-clustering.md) (the leader, Raft, `STALLED`) and
[18-grpc.md](18-grpc.md) (an HTTP-only route).

glidex has no metrics endpoint today (34-operations.md §0 #8). Its health
is watched through API summaries that people read: `GET /system/reconcile`,
`GET /system/operations`, `cluster status` and its `STALLED` line, and
the UI's cards. A site that runs Prometheus can't scrape any of them.

This spec adds `GET /metrics` in Prometheus' text format on each server's
API, read with a service account's token, with gauges for Raft and the
controllers, operations, nodes and datastores, VMs, and OVN.

## 0. What exists (2026-12-07)

| # | Finding | Consequence |
|---|---|---|
| 1 | Raft's state is read as openraft's `RaftMetrics` (`cluster/manage.rs` `status_of`): state, term, leader, last log index, last applied, membership, and on the leader, each follower's matched index. `STALLED` is glidex-raftstore's `StallWatch` (14-clustering.md D30), exposed as `stalled_since`. | Raft gauges come from these without new collection. Replication lag is `last_log_index − matched`, on the leader only. |
| 2 | The reconcile queue reports `pending` and `in_flight` per process (`WorkQueue::stats`). It keeps no enqueue time and no per-kind count. | MX1 exports what it reports. Age and per-kind counts are later (§10). |
| 3 | Long operations have a summary by kind (`operations/summary.rs` `Summary`): running, ended in the last hour by result, the oldest running, and the slow ones with a reason. It reads the replicated table, so every server has the same summary. | Exported by the leader (D3). A slow operation's `target` names a resource, so it isn't a label (D6). |
| 4 | Nodes carry phase, readiness, capacity and allocatable in the replicated store. Live heartbeats are in the leader's memory (`Liveness`). Allocated CPU and memory per node are computed by the scheduler (`scheduler::loads`) and never stored. | Exported by the leader. The heartbeat age only exists there anyway. |
| 5 | Datastores have one row per node with `reachable`, `reason`, `total_bytes` and `free_bytes` (`datastore/record.rs` `NodeRow`), in the replicated store. | Exported by the leader. |
| 6 | OVN's northbound and southbound reachability and the tunnels' BFD state are probed on request only (`GET /cluster/ovn`, `GET /cluster/ovn/tunnels`): the leader asks each node's netd, with a 4 s timeout per node. Nothing is stored. Nothing reads OVN's own BFD or HA-chassis tables. | A scrape can't run those probes (D9): the leader probes on a timer and the scrape reads the last result. "BFD" here means the tunnels' BFD, not gateway HA sessions. |
| 7 | Successful reads aren't audited, and a token's `last_used_at` is written at most once per `touch_due` interval. | Scraping writes nothing to the store or the audit. |
| 8 | A service account whose project is in the cluster's operator tenant can hold a system role link (`add_system_binding`, `is_member`). 11-security.md §6 says a service account "has its own role links in that project", which is narrower than the code. | D5 records the code's behaviour as intended and corrects 11-security.md. |
| 9 | Tokens always expire: 90 days by default, at most `auth.tokens.max_days` (365 by default). | A scraper's token is rotated like any other (§6). |
| 10 | No metrics crate is in `Cargo.lock`. | D12. |
| 11 | Clients reach servers on :8841. Agents serve no API there. | Servers only (D2). An agent's own queue is later (§10). |

## 1. Goals and non-goals

Goals:

- A Prometheus scrape of each server shows the cluster's health: Raft
  and its stalls, the controllers' queue, long operations, nodes and
  their readiness, datastores, VM counts, and OVN.
- The numbers already behind gxctl and the UI, not new ones, so a
  dashboard and `gxctl cluster status` agree.
- Read-only, cheap, and served when the cluster has no quorum, which is
  when it matters most.

Non-goals:

- Usage and billing. Metering's ledger (13-metering.md) stays the
  source; no per-VM or per-project series here (D6).
- Per-VM guest metrics (CPU, disk, network of each VM).
- Alert rules and dashboards. They belong to the site's monitoring.
  `docs/public` gives examples (MX4).
- Pushing to a remote store (remote write, OpenTelemetry).

## 2. Decisions

| # | Decision |
|---|---|
| D1 | **Where.** Each server serves `GET /metrics` on its API listener (:8841, HTTPS, the API's own certificate). No new port. (Owner, 2026-12-07.) |
| D2 | **Who is scraped.** Servers only; Prometheus scrapes each server. Agents serve no API, and their state that matters (readiness, heartbeats, VMs, datastores) reaches the leader already. |
| D3 | **Scope across servers.** Every server exports its own state: its Raft view, its `STALLED`, its reconcile queue, its build. Only the current leader also exports the cluster-wide gauges (nodes, datastores, VMs, operations, OVN, replication), so a sum over servers doesn't count them three times. `glidex_raft_leader` says which server that is. (Owner, 2026-12-07.) |
| D4 | **Auth.** A bearer token of a service account. The route's action is a new `readMetrics` on `Host`, in a new permission group `host.metrics` held by a new role `role.monitoring`, and by `role.auditor` (which already reads everything `/metrics` shows). (Owner, 2026-12-07.) |
| D5 | **The scraper's identity.** A service account in a project of the cluster's operator tenant, linked to `role.monitoring` on the `Cluster` (every server) or on one `Host`. This is what `add_system_binding` allows today (§0 #8); 11-security.md §6 is corrected to say so. `role.monitoring` holds `readMetrics` only: it can't list VMs, read `/system/*` or call anything else. |
| D6 | **Labels.** Only names an operator chose for the cluster: `node` (a node's name), `datastore`, `kind` (an operation's kind, a datastore's driver), `phase`, `state`, `reason`, `result`. Never a VM's, disk's, project's, tenant's or user's name or id: the scraper isn't a tenant and must not learn their names. |
| D7 | **Gauges, mostly.** Most series are gauges read from state at scrape time. The few counters are counts glidex keeps already (§3). A server restart resets a counter, which Prometheus' `rate()` handles. |
| D8 | **No barrier, no forwarding.** `/metrics` is host-local and skips the read barrier, like `/health`. A server without a quorum still answers, with what its replica holds: a follower exports only its own state, and a leader that lost its quorum stops being leader, so nobody exports the cluster-wide gauges and `glidex_raft_leader` is 0 everywhere. That absence is the alert. |
| D9 | **Probes on a timer.** The leader probes OVN (members and tunnels, §0 #6) every 30 s in the background and keeps the last result. A scrape reads the result and its age (`glidex_ovn_probe_age_seconds`); it never runs a probe. A probe already running isn't started again. |
| D10 | **Cost bound.** A server keeps its last rendered body for 5 s. Several scrapers, or a fast one, get the same body. A scrape takes read locks only. |
| D11 | **REST only.** `/metrics` is HTTP by definition (Prometheus' format); it is added to 18-grpc.md's HTTP-only list, with no RPC. |
| D12 | **Format and library.** The OpenMetrics text format (`application/openmetrics-text; version=1.0.0`), which Prometheus 2.x and later read: it is what the `prometheus-client` crate's encoder writes, and the crate does the escaping and the `# HELP`/`# TYPE`/`# EOF` lines rather than code of ours. Added with `cargo audit`. |
| D13 | **Names.** `glidex_` prefix; units in the name (`_seconds`, `_bytes`, `_mib`); one-hot gauges for enums (`glidex_node_phase{node, phase} 1`). A name, once released, isn't changed: a rename is a new series and the old one is kept for a release. |
| D14 | **Off by default? No.** The route is always there; without a token linked to `readMetrics` it answers `401`/`403` like any other route. Nothing to turn on but the scraper's account. |

## 3. The series

Types are gauges unless marked **counter**. "Every server" series are D3's
own state; "leader" series appear only on the current leader.

### 3.1 Every server

| Series | Labels | From |
|---|---|---|
| `glidex_build_info` (1) | `version` | the binary's version |
| `glidex_raft_leader` | | 1 if this server is the leader (`Cluster::is_leader`) |
| `glidex_raft_state` (one-hot) | `state` (`leader`, `follower`, `candidate`, `learner`, `shutdown`) | `RaftMetrics.state` |
| `glidex_raft_term` | | `current_term` |
| `glidex_raft_last_log_index` | | `last_log_index` |
| `glidex_raft_last_applied_index` | | `last_applied` |
| `glidex_raft_has_leader` | | 1 if `current_leader` is set |
| `glidex_raft_stalled` | | 1 while `stalled_since` is set (D30) |
| `glidex_raft_stalled_seconds` | | now − `stalled_since`, 0 when not stalled |
| `glidex_reconcile_queue_pending` | | `WorkQueue::stats().0` |
| `glidex_reconcile_queue_in_flight` | | `WorkQueue::stats().1` |
| `glidex_reconcile_unknown_vms` | | the count of VMs in phase `Unknown` that `/system/reconcile` lists (a count, D6) |
| `glidex_netd_connected` | | 1 if `/system/reconcile`'s `netd` is `connected` |

A standalone host (no cluster) has no Raft series and exports the
leader's series itself.

### 3.2 Leader: Raft membership

| Series | Labels | From |
|---|---|---|
| `glidex_raft_voters` | | membership's voters |
| `glidex_raft_learners` | | membership's learners |
| `glidex_raft_replication_lag_entries` | `node` | `last_log_index − matched` per follower |

### 3.3 Leader: operations

| Series | Labels | From |
|---|---|---|
| `glidex_operations_running` | `kind` | `KindSummary.running` |
| `glidex_operations_oldest_running_seconds` | `kind` | `oldest_running_secs` (absent when none run) |
| `glidex_operations_ended_last_hour` | `kind`, `result` (`done`, `failed`, `cancelled`) | `ended_last_hour` |
| `glidex_operations_slow` | `kind`, `reason` (`retrying`, `near_deadline`) | the count of `Summary.slow` |

`ended_last_hour` is a window, not a counter: it falls as operations age
out of it.

### 3.4 Leader: nodes

| Series | Labels | From |
|---|---|---|
| `glidex_node_phase` (one-hot) | `node`, `phase` | `NodeStatus.phase`; tombstones (`Departed`, `Removed`, `Forgotten`) aren't exported |
| `glidex_node_ready` (one-hot) | `node`, `status` (`true`, `false`, `unknown`) | `NodeStatus.ready` |
| `glidex_node_heartbeat_age_seconds` | `node` | the leader's `Liveness` |
| `glidex_node_unschedulable` | `node` | `spec.unschedulable` |
| `glidex_node_capacity_cpus`, `glidex_node_capacity_memory_mib` | `node` | `status.capacity` |
| `glidex_node_allocatable_cpus`, `glidex_node_allocatable_memory_mib` | `node` | `status.allocatable` |
| `glidex_node_allocated_vcpus`, `glidex_node_allocated_memory_mib` | `node` | `scheduler::loads` over the placed VMs (the scheduler's own count, with a migration's reserved target) |
| `glidex_node_vms` | `node` | `Load.vms` |

### 3.5 Leader: datastores

| Series | Labels | From |
|---|---|---|
| `glidex_datastore_reachable` | `datastore`, `node`, `kind` | `NodeRow.reachable` |
| `glidex_datastore_total_bytes`, `glidex_datastore_free_bytes` | `datastore`, `node`, `kind` | `NodeRow` |
| `glidex_datastore_checked_age_seconds` | `datastore`, `node` | now − `checked_at` |

A shared datastore reports the same space from each node; a dashboard
takes `max by (datastore)`.

### 3.6 Leader: VMs

| Series | Labels | From |
|---|---|---|
| `glidex_vms` | `phase`, `node` (empty for an unplaced VM) | `VmManager`'s map, by `status.phase` and placement |
| `glidex_vms_pending` | | no placement, not being deleted (`place_pending`'s filter) |
| `glidex_vms_unschedulable` | | condition `Scheduled` false with reason `Unschedulable` |
| `glidex_migrations` | `phase` | `status.migrating()`, by `MigrationPhase` |

### 3.7 Leader: OVN

Only when OVN is enabled; from the last background probe (D9).

| Series | Labels | From |
|---|---|---|
| `glidex_ovn_enabled` | | `ovn_enabled()` (exported whether or not it is) |
| `glidex_ovn_probe_age_seconds` | | now − the last probe's end |
| `glidex_ovn_db_members` | `db` (`nb`, `sb`) | the members `ovn_overview` lists |
| `glidex_ovn_db_reachable_members` | `db` | those with `reachable` |
| `glidex_ovn_db_has_leader` | `db` | 1 if a member says it is leader |
| `glidex_ovn_tunnel_state` (one-hot) | `node`, `peer`, `state` (`present`, `bfd_down`, `error`, `missing`) | `ovn_tunnels`' derived state, and `missing` for a peer in its `missing` list (no tunnel at all); `peer` is the remote node's name. A tunnel to an address that is no node's is left out, as its only name would be the address (D6) |
| `glidex_ovn_node_probe_failed` | `node` | 1 if that node's netd didn't answer the probe |

## 4. The route

- `GET /metrics`, action `readMetrics` on `Ent::Host` (this server's
  `Host`, whose parent is the `Cluster`). Registered with `Routes::add`
  like any route; the handler calls `Caller::require`.
- Host-local (`gate::is_host_local`) and without the barrier
  (`gate::needs_no_barrier`), D8. Not relayable: a scrape names the
  server it wants by its address.
- Answers `200` with `Content-Type: application/openmetrics-text; version=1.0.0; charset=utf-8`.
  `401` without a token, `403` without `readMetrics`, both audited as
  denials like any route.
- `X-Glidex-Consistency` is ignored: the body is always the replica's own.

## 5. Cedar

In `policies/glidex.cedarschema`:

```cedar
action "host.metrics" in ["role.auditor", "role.monitoring"];
action "role.monitoring";
action readMetrics in ["host.metrics", "host-scoped"]
  appliesTo { principal: [User, Token], resource: [Host], context: Ctx };
```

and a `role.monitoring` template in `roles.cedar`, the same shape as the
others. `role.monitoring` joins `HOST_ROLES` and `PER_HOST_ROLES`
(`authz.rs`), so it can be linked on the `Cluster` or one `Host`.
`base.host-operator` applies as to every `host-scoped` action: the
principal must be in the operator tenant (D5).

11-security.md §7.2 gains the `host.metrics` row and §7.3 the
`monitoring` role; §6's service-account sentence is corrected (D5).

## 6. Setting up a scraper (the operator's steps)

1. A project in the operator tenant for monitoring (or an existing one).
2. A service account there, with no project role:
   `gxctl token create prometheus --service-account --project <project> --days 365`.
   The token is shown once; it goes to the scraper's host as a file
   (0600), never on a command line or in a dashboard.
3. `gxctl system-binding add monitoring token:<token-id>` (on the
   `Cluster`; `--node <name>` for one server).
4. In Prometheus: one job, the servers' API addresses as targets,
   `scheme: https`, `authorization: { credentials_file: <file> }`, and
   the cluster's API CA (or `insecure_skip_verify` only if the site
   accepts it).
5. Before the token expires: a new token, the file replaced, the old
   token deleted. `glidex_build_info` disappearing from a target, with
   the scrape's `up` at 0 and a `403`, is the sign it was missed.

`system-binding add` takes the new `monitoring` role in MX1; MX4's docs
give the full walk-through.

## 7. Security considerations

- What a scraper learns: the cluster's node and datastore names, its
  shape (capacity, counts) and its health. No tenant's names (D6), no
  secret, no address beyond what the target list already holds.
- `readMetrics` is a separate action so that a monitoring token doesn't
  carry `host.read`, which reads `/system/reconcile` with VM ids.
- The token is a bearer token: TLS on :8841 protects it in transit, and
  its file on the monitoring host is the secret to guard. It expires
  (§0 #9), and deleting it stops the scraping at once.
- A scrape is cheap (D10) but authenticated, so an anonymous caller can't
  make a server render anything.

## 8. Testing

- Unit: each family's rendering from a fixed state (names, labels,
  one-hot sums of 1, no VM or project names in the body). The text
  parses with a Prometheus text parser in the test.
- API: `401` without a token, `403` with a token lacking the role, `200`
  with `role.monitoring`, `403` for `role.monitoring` on
  `/system/reconcile`; `/metrics` answered without a quorum.
- Cluster tests: on three servers, only the leader has the cluster-wide
  series; after a leadership transfer, the new one does; a follower's
  `glidex_raft_last_applied_index` follows the leader's; a stopped
  agent's `glidex_node_ready{status="false"}` becomes 1.
- Cost: the 5 s cache (two scrapes in a row render once).
- Host check (MX4): the test cluster scraped by a real Prometheus; the
  series present on each server; a leadership transfer moves the
  cluster-wide series; the binding removed stops the scrape with `403`,
  the token revoked with `401`.

### 8.1 Host check (MX4)

2026-12-07, 22:45–22:49 +07, glidex `715a5d66` (main at #810) on the
three-server test cluster with one agent (every node at feature level 6;
OVN on, three NB and three SB servers; one server draining). Scraped
with `curl` from one of the servers, as a temporary service account of
a project in the operator tenant; the account, its token and the
project were deleted afterwards. The full log is in glidex-apex.

| # | Check | Result |
|---|---|---|
| H1 | `/metrics` on each server without a token; with the service account's token before any binding | **Pass:** `401` on all three; `403` on all three. |
| H2 | `gxctl system-binding add monitoring token:<id>`, then each server | **Pass:** `200` on all three. Only the leader has the cluster-wide series (12 `node_ready` series for 4 nodes, 32 `vms` series, 16 datastore rows, OVN on, 48 tunnel series, replication lag of its 2 followers); each follower has only its own build, Raft view and queue. |
| H3 | The leader's values against the cluster | **Pass:** 12 running and 4 stopped VMs, none pending, unschedulable or migrating, as the rollout counted; each node's phase (one draining) and readiness as `gxctl nodes` shows; 3 voters, lag 0; no operations series, as `GET /system/operations` had no kinds in the last hour; NB and SB 3 of 3 reachable, each with a leader, as `GET /cluster/ovn` says. Labels only `datastore`, `db`, `kind`, `node`, `peer`, `phase`, `state`, `status`, `version`: no VM, project or tenant names. |
| H4 | Tunnels against `GET /cluster/ovn/tunnels` | **Pass, with a limit:** the API lists 16 tunnels, all present; `/metrics` has 12, all `present`. The other 4, one per node, lead to a chassis that is no node's (a DPU's, `<node>-dpu`, 31-dpu.md): left out by §3.7, as its only label would be an address (§10). |
| H5 | `gxctl cluster transfer-leader` to another server, scraped 10 s and 40 s after; then back | **Pass:** 10 s after each move, the new leader had the cluster-wide series and the old one none; the new leader's OVN probe was already 9 s old (D9: its loop runs every 30 s). Raft back on the first leader, term 1058. |
| H6 | Two scrapes of one server 1 s apart, and one 6 s later (D10) | **Pass:** the first two bodies identical, the third new. |
| H7 | The monitoring token on other routes | **Pass:** `403` on `/system/reconcile`, `/system/operations`, `/nodes`, `/cluster/status`, `/audit`, `/usage`; `/vms` and `/disks` answer `200` with empty lists (list routes filter by permission). |
| H8 | The binding removed, then the token revoked | **Pass** for the binding: `403` on all three servers. The scrape after the revoke was **not run** (the check's script removed its header file with the token); a revoked token's `401` is `security_tests::tokens_are_capped_by_their_links_and_owner`. |
| H9 | A real Prometheus scraping the cluster | **Pass** (2026-12-07 23:11 +07): Prometheus 2.45.3 on a VM of the cluster scrapes the three servers every 30 s, all `up`, as a service account of the operator tenant with `monitoring` (its token written straight to a 0400 file, never shown), TLS without verification (the site's choice over pinning each server's certificate). 42 series names; only the leader has `glidex_raft_leader 1` (243 lines there, 17 on each follower); the starter alerts and `up == 0` loaded, none firing. A target label named `node` clashes with the series' own `node` (Prometheus renames ours `exported_node`): the site named it `server`. |

## 9. Open questions

None blocking. Answered: O6 of 34-operations.md by D1–D4.

## 10. Later

- An agent's own state (its reconcile queue, netd) through the leader,
  or an API on agents.
- The reconcile queue's oldest age and per-kind counts (needs an enqueue
  time in `WorkQueue`).
- Request counts and latencies per route (histograms), Raft append
  latency.
- Metering's cumulative counters (13-metering.md §16), aggregated per
  node only.
- OVN's gateway HA-chassis BFD sessions from the southbound database.
- hyperstor's own metrics are scraped from hyperstor; glidex doesn't
  relay them.
- Tunnels to a DPU's chassis (`<node>-dpu`): §3.7 leaves out a tunnel
  whose peer is no node; labelling it by the DPU's chassis name would
  cover them (§8.1 H4).

## 11. Milestones

| Milestone | Content | Status |
|---|---|---|
| MX0 | This spec | done |
| MX1 | The route, auth (`readMetrics`, `host.metrics`, `role.monitoring`), the 5 s cache, `prometheus-client`; §3.1 and §3.2 (Raft, queue, build, membership, replication); 11-security.md and 18-grpc.md changes | done |
| MX2 | §3.3–§3.6: operations, nodes, datastores, VMs (leader only, D3) | done |
| MX3 | §3.7: the leader's OVN probe on a timer and its series | done |
| MX4 | Docs (`operator-guide`: setting up a scraper, the series, example alerts and a dashboard's queries); the host check (§8) | done: host check H1–H9 passed (2026-12-07; H8's scrape after the revoke not run) |

## 12. Status

| | |
|---|---|
| Spec \| Code | MX3: every server's loop (`controller` `server_role_tasks`) runs `metrics::probe_ovn` every 30 s; on the leader with OVN on it stores `ovn_overview`'s and `ovn_tunnels`' answers on `VmManager.ovn_probe`, elsewhere it clears them; `metrics::ovn` turns the last answers into §3.7's series. MX2: §3.3–§3.6 in `metrics.rs` (`cluster_wide`), on the leader or a standalone host; a standalone host's own id (`local`) names it where there is no node record; the help text left to the encoder's full stop. MX1: `GET /metrics` (`api/metrics.rs`), `readMetrics` in `host.metrics` held by `role.monitoring` and `role.auditor`, host-local without the barrier (`gate::is_host_local`), the 5 s cache on `VmManager` and the render (`metrics.rs`); §3.1 and §3.2. Operator docs: `operator-guide/metrics.md`. |
| Tests | `metrics::tests` (one-hot families, empty families left out, the `# EOF` end; §3.7 from a fixed probe: members, reachable, leader per database, a node that didn't answer, a tunnel present and one missing, a tunnel to no node left out, no address in the body; only `glidex_ovn_enabled` when OVN is off or not probed yet; D10's cache: a second scrape gets the first body although a node was added, one after `CACHE_FOR` shows the node); `tenancy_tests::metrics_are_read_with_the_monitoring_role_and_it_reads_nothing_else` (`401` without a token, `403` before the link, `200` and the OpenMetrics body after `POST /system/bindings` of `role.monitoring` to a service account of the operator tenant; that token refused on `/system/*`, `/audit`, `/usage`, `/nodes`, `/cluster/status`; a system admin reads it); `cluster_tests::every_server_exports_its_raft_view_and_the_leader_the_cluster` (three servers: each its own state, its series read as whole lines so a help text can't answer for them, only the leader the voters and two followers' lag; with a VM placed, only the leader its nodes' readiness, the VM counted by phase and node, and no server the VM's name); `cluster_tests::a_server_without_a_quorum_exports_its_own_view_and_its_stall` (D8 and D30: a follower whose two peers stopped answers each `GET /metrics` within 5 s with `glidex_raft_has_leader 0`, no cluster-wide series, and, after 10 election timeouts, `glidex_raft_stalled 1` and a stalled time; `glidex_raft_stalled 0` before the stop, while `GET /projects` is refused with `503` after it); `operation_tests::system_operations_counts_by_kind_and_lists_the_ones_that_need_a_look` (§3.3's counts with no operation id); `datastore_tests::local_is_built_in_and_disks_go_to_the_default` (§3.5 for `local`). |
| Not yet | H8's scrape with a revoked token (§8.1). MX3's probe ran against a real OVN in H3–H5. |
