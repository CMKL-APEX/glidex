# Metrics

Each server serves `GET /metrics` on its API port (8841, HTTPS) in the
OpenMetrics text format, which Prometheus reads. It shows the server's
own Raft state and controllers' queue. On a cluster, the leader also
shows the Raft membership and each follower's lag.

Series carry only names you chose for the cluster (node names). They
never carry a VM's, project's, tenant's or user's name.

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

   `ca_file` is the CA of the API's certificate ([TLS](tls.md)).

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

A standalone host has no Raft series.

Alerts to start with:

- `max(glidex_raft_leader) == 0` for a minute: no server is leader.
- `glidex_raft_stalled == 1`: Raft is stalled on that server.
- `glidex_raft_replication_lag_entries > 1000` for five minutes: a
  follower is falling behind.
