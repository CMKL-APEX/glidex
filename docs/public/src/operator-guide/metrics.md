# Metrics

Each server serves `GET /metrics` on its API port (8841, HTTPS) in the
OpenMetrics text format, which Prometheus reads. It shows the server's
own Raft state and controllers' queue. On a cluster, the leader also
shows the cluster as a whole: the Raft membership and each follower's
lag, long operations, nodes, datastores, VM counts and OVN. A standalone
host shows those itself, except Raft and OVN.

Series carry only names you chose for the cluster: node and datastore
names, and kinds and phases. They never carry a VM's, project's,
tenant's or user's name or id.

## Setting up a scraper

A scraper reads `/metrics` with the token of a service account that has
the `monitoring` role. That role reads `/metrics` and nothing else.

1. Make a project in the `admin` tenant for monitoring, or use one you
   have:

   ```bash
   gxctl project create monitoring --tenant admin
   ```

2. Make a service account there, with no project role:

   ```bash
   gxctl token create prometheus --service-account --project monitoring --days 365
   ```

   The token is shown once. Put it in a file on the Prometheus host,
   readable only by Prometheus (mode 0600). Don't pass it on a command
   line or paste it into a dashboard.

3. Give the service account the `monitoring` role on the cluster, by
   the token's id (`token create` prints it; `gxctl token list` shows
   it again):

   ```bash
   gxctl system-binding add monitoring token:<token-id>
   ```

   Add `--node <name>` to allow one server only.

4. Add a job to Prometheus with every server as a target:

   ```yaml
   scrape_configs:
     - job_name: glidex
       scheme: https
       metrics_path: /metrics
       authorization:
         credentials_file: /etc/prometheus/glidex-token
       tls_config:
         ca_file: /etc/prometheus/glidex-ca.pem
       static_configs:
         - targets: ["node-a.example.com:8841", "node-b.example.com:8841", "node-c.example.com:8841"]
   ```

   Don't add a target label named `node`: glidex's series have their own
   `node` label, and Prometheus would rename it `exported_node`. Use
   another name, such as `server`.

   `ca_file` is the CA of the API's certificate ([TLS](tls.md)). By
   default each server has its own self-signed certificate, so one
   `ca_file` can't cover them all: either install certificates from
   one CA on every server ([Your own certificate](tls.md#your-own-certificate)),
   or give each server a job of its own with that server's certificate
   as its `ca_file`.

Tokens expire (90 days by default, at most `auth.tokens.max_days`).
Before yours does, make a new one, replace the file, and delete the old
token. A scrape that answers `401` or `403` (`up` stays 1, but the
target shows the error) is the sign it was missed.

A server answers `/metrics` even when the cluster has no quorum. Each
server keeps its last answer for 5 seconds, so scraping more often
gets the same numbers.

## Series

Every server:

| Series | Meaning |
|---|---|
| `glidex_build_info{version}` | 1, labelled with the server's glidex version |
| `glidex_raft_leader` | 1 on the Raft leader |
| `glidex_raft_state{state}` | 1 for this server's Raft state (`leader`, `follower`, `candidate`, `learner`, `shutdown`) |
| `glidex_raft_term` | Raft term |
| `glidex_raft_last_log_index`, `glidex_raft_last_applied_index` | The last entry in this server's Raft log, and the last it applied |
| `glidex_raft_has_leader` | 1 if this server knows a leader |
| `glidex_raft_stalled`, `glidex_raft_stalled_seconds` | 1, and for how long, while Raft is stalled (the `STALLED` of `gxctl cluster status`) |
| `glidex_reconcile_queue_pending`, `glidex_reconcile_queue_in_flight` | The controllers' queue, as `GET /system/reconcile` shows it |
| `glidex_reconcile_unknown_vms` | VMs in phase `Unknown` |
| `glidex_netd_connected` | 1 if this server's netd answers with full access |

The leader only:

| Series | Meaning |
|---|---|
| `glidex_raft_voters`, `glidex_raft_learners` | The Raft membership |
| `glidex_raft_replication_lag_entries{node}` | Entries a follower has yet to take |
| `glidex_operations_running{kind}` | Long operations running |
| `glidex_operations_oldest_running_seconds{kind}` | Age of the oldest one running |
| `glidex_operations_ended_last_hour{kind,result}` | Ended in the last hour: `done`, `failed`, `cancelled` (a window, not a counter) |
| `glidex_operations_slow{kind,reason}` | Slow ones: `retrying` or `near_deadline` (`gxctl cluster status` lists them) |
| `glidex_node_phase{node,phase}` | 1 for the node's phase: `active`, `draining`, `departing` |
| `glidex_node_ready{node,status}` | 1 for the node's readiness: `true`, `false`, `unknown` |
| `glidex_node_heartbeat_age_seconds{node}` | Since the leader last heard from the node |
| `glidex_node_unschedulable{node}` | 1 if the node takes no new VMs |
| `glidex_node_capacity_cpus`, `glidex_node_capacity_memory_mib` | The node's CPUs and memory |
| `glidex_node_allocatable_cpus`, `glidex_node_allocatable_memory_mib` | What it offers to VMs |
| `glidex_node_allocated_vcpus`, `glidex_node_allocated_memory_mib`, `glidex_node_vms` | What the VMs placed on it take, as the scheduler counts it |
| `glidex_datastore_reachable{datastore,node,kind}` | 1 if the node reached the datastore at its last probe |
| `glidex_datastore_total_bytes`, `glidex_datastore_free_bytes` | Its size and free space, as that node sees it |
| `glidex_datastore_checked_age_seconds{datastore,node}` | Since that node's last probe |
| `glidex_vms{phase,node}` | VMs by phase on each node (`node=""` for a VM not placed) |
| `glidex_vms_pending`, `glidex_vms_unschedulable` | VMs waiting for a node, and those the scheduler can't place |
| `glidex_migrations{phase}` | Migrations in progress: `preparing`, `copying`, `switching`, `cancelling` |
| `glidex_ovn_enabled` | 1 if the cluster's networks run on OVN |
| `glidex_ovn_probe_age_seconds` | Since the leader's last OVN check, which it runs every 30 seconds |
| `glidex_ovn_db_members{db}`, `glidex_ovn_db_reachable_members{db}` | Servers of the `nb` and `sb` databases, and those that answered |
| `glidex_ovn_db_has_leader{db}` | 1 if a database server says it leads |
| `glidex_ovn_node_probe_failed{node}` | 1 if the node's netd didn't answer the check |
| `glidex_ovn_tunnel_state{node,peer,state}` | 1 for each node's tunnel to each other node: `present`, `bfd_down`, `error`, or `missing` (none at all) |

A family with nothing to count isn't written: no `glidex_operations_*`
series while no operation has run in the last hour. In a dashboard, add
`or vector(0)` to show 0 instead of no data.

A standalone host has no Raft series and no node series; its datastores
show `node="local"`. A shared datastore reports the same space from each
node: use `max by (datastore)`.

Alerts to start with:

- `max(glidex_raft_leader) == 0` for a minute: no server is leader.
- `glidex_raft_stalled == 1`: Raft is stalled on that server.
- `glidex_raft_replication_lag_entries > 1000` for five minutes: a
  follower is falling behind.
- `glidex_node_ready{status="true"} == 0` for five minutes: a node isn't
  ready.
- `glidex_datastore_reachable == 0`: a node can't reach a datastore.
- `glidex_operations_slow > 0` for 15 minutes: an operation needs a
  look.
- `glidex_datastore_free_bytes / glidex_datastore_total_bytes < 0.1`: a
  datastore is nearly full.
- `glidex_ovn_tunnel_state{state!="present"} == 1` for five minutes: a
  tunnel between two nodes is down or missing. Tunnels to a DPU's own
  chassis aren't in these series.
- `glidex_ovn_db_has_leader == 0`: an OVN database has no leader.
