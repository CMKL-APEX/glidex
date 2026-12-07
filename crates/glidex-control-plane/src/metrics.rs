//! `GET /metrics` (spec/37-metrics.md): this server's health in the
//! OpenMetrics text format, for Prometheus.
//!
//! Gauges are read from state at render time (D7). Every server renders its
//! own state; the leader adds the cluster-wide series (D3). Labels are names
//! an operator chose for the cluster, never a tenant's (D6).

use crate::cluster::raft::ClusterNode;
use crate::state::VmManager;
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// The body's media type: what `prometheus_client`'s encoder writes.
pub const CONTENT_TYPE: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";

/// How long a rendered body is served again (D10).
pub const CACHE_FOR: Duration = Duration::from_secs(5);

/// The rendered body: the last one if it is recent enough, else a new one.
pub async fn body(m: &VmManager) -> Arc<String> {
    if let Some((at, b)) = m.metrics_body.lock().unwrap().as_ref()
        && at.elapsed() < CACHE_FOR
    {
        return b.clone();
    }
    let b = Arc::new(render(m).await);
    *m.metrics_body.lock().unwrap() = Some((Instant::now(), b.clone()));
    b
}

type Labels = Vec<(String, String)>;
/// A family's series: labels and value.
type Rows = Vec<(Labels, i64)>;

/// The series being written, all under `glidex_`.
struct Out {
    reg: Registry,
}

impl Out {
    fn new() -> Out {
        Out {
            reg: Registry::with_prefix("glidex"),
        }
    }

    fn gauge(&mut self, name: &str, help: &str, value: i64) {
        let g: Gauge = Gauge::default();
        g.set(value);
        self.reg.register(name, help.trim_end_matches('.'), g);
    }

    /// One series per label set; nothing is written for an empty `rows`.
    fn family(&mut self, name: &str, help: &str, rows: Vec<(Labels, i64)>) {
        if rows.is_empty() {
            return;
        }
        let f = Family::<Labels, Gauge>::default();
        for (labels, v) in rows {
            f.get_or_create(&labels).set(v);
        }
        // The encoder ends each help with a full stop of its own.
        self.reg.register(name, help.trim_end_matches('.'), f);
    }

    fn finish(self) -> String {
        let mut s = String::new();
        // Writing to a String can't fail.
        let _ = encode(&mut s, &self.reg);
        s
    }
}

fn label(k: &str, v: impl Into<String>) -> Labels {
    vec![(k.to_string(), v.into())]
}

/// A one-hot enum: a series per value, 1 for `current` (D13).
fn one_hot(key: &str, values: &[&str], current: &str) -> Vec<(Labels, i64)> {
    values
        .iter()
        .map(|v| (label(key, *v), i64::from(*v == current)))
        .collect()
}

fn n(v: impl TryInto<i64>) -> i64 {
    v.try_into().unwrap_or(i64::MAX)
}

/// Raft's server states, as `RaftMetrics.state` names them.
const RAFT_STATES: [&str; 5] = ["leader", "follower", "candidate", "learner", "shutdown"];

pub async fn render(m: &VmManager) -> String {
    let mut o = Out::new();
    o.family(
        "build_info",
        "This server's glidex version.",
        vec![(label("version", env!("CARGO_PKG_VERSION")), 1)],
    );
    own_state(m, &mut o).await;
    let cluster = m.cluster();
    if let Some(c) = &cluster
        && let Some(node) = c.node.as_ref()
    {
        raft(c, node, &mut o);
    }
    // The cluster-wide series: the leader's, or a standalone host's own (D3).
    if cluster.as_ref().is_none_or(|c| c.is_leader()) {
        cluster_wide(m, cluster.as_deref(), &mut o).await;
    }
    o.finish()
}

/// An enum's name as a label value: its variant, lowercased.
fn lower(v: impl std::fmt::Debug) -> String {
    format!("{v:?}").to_lowercase()
}

const VM_PHASES: [&str; 8] = [
    "stopped",
    "provisioning",
    "starting",
    "running",
    "paused",
    "stopping",
    "failed",
    "unknown",
];
/// The phases of a migration in progress (`Migration::in_progress`).
const MIGRATION_PHASES: [&str; 4] = ["preparing", "copying", "switching", "cancelling"];
const NODE_PHASES: [&str; 3] = ["active", "draining", "departing"];
const READY: [&str; 3] = ["true", "false", "unknown"];

/// §3.3–§3.6: operations, nodes, datastores and VMs.
async fn cluster_wide(m: &VmManager, cluster: Option<&crate::cluster::Cluster>, o: &mut Out) {
    operations(m, o);
    let nodes: Vec<_> = m
        .nodes()
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| !n.status.phase.is_tombstone())
        .collect();
    // A standalone host has no node records: its id (`local`) names it.
    let name_of = |id: &str| {
        Some(
            nodes
                .iter()
                .find(|n| n.meta.id == id)
                .map_or_else(|| id.to_string(), |n| n.spec.name.clone()),
        )
    };
    let vms = m.list_vms().await;
    nodes_series(m, cluster, &nodes, o).await;
    datastores(m, &name_of, o);
    vm_series(&vms, &name_of, o);
}

fn operations(m: &VmManager, o: &mut Out) {
    let Ok(s) = crate::service::operation::summary(m) else {
        return;
    };
    let mut running = Vec::new();
    let mut oldest = Vec::new();
    let mut ended = Vec::new();
    for (kind, k) in &s.kinds {
        running.push((label("kind", kind.clone()), n(k.running)));
        if let Some(secs) = k.oldest_running_secs {
            oldest.push((label("kind", kind.clone()), n(secs)));
        }
        for (result, count) in [
            ("done", k.ended_last_hour.done),
            ("failed", k.ended_last_hour.failed),
            ("cancelled", k.ended_last_hour.cancelled),
        ] {
            ended.push((
                vec![
                    ("kind".to_string(), kind.clone()),
                    ("result".to_string(), result.to_string()),
                ],
                n(count),
            ));
        }
    }
    let mut slow: std::collections::BTreeMap<(String, String), i64> = Default::default();
    for x in &s.slow {
        *slow
            .entry((x.kind.clone(), x.reason.as_str().to_string()))
            .or_default() += 1;
    }
    o.family(
        "operations_running",
        "Long operations running, by kind.",
        running,
    );
    o.family(
        "operations_oldest_running_seconds",
        "Age of the oldest running operation, by kind.",
        oldest,
    );
    o.family(
        "operations_ended_last_hour",
        "Operations that ended in the last hour, by kind and result (a window, not a counter).",
        ended,
    );
    o.family(
        "operations_slow",
        "Slow operations, by kind and reason.",
        slow.into_iter()
            .map(|((kind, reason), c)| {
                (
                    vec![("kind".to_string(), kind), ("reason".to_string(), reason)],
                    c,
                )
            })
            .collect(),
    );
}

async fn nodes_series(
    m: &VmManager,
    cluster: Option<&crate::cluster::Cluster>,
    nodes: &[crate::node::Node],
    o: &mut Out,
) {
    let loads: std::collections::HashMap<String, crate::scheduler::Load> = {
        let vms = m.vms.read().await;
        m.node_loads(&vms)
            .into_iter()
            .map(|(n, l)| (n.meta.id, l))
            .collect()
    };
    let mut phase = Vec::new();
    let mut ready = Vec::new();
    let mut heartbeat = Vec::new();
    let mut each: [(&str, &str, Rows); 8] = [
        (
            "node_unschedulable",
            "1 if the node takes no new VMs.",
            Vec::new(),
        ),
        ("node_capacity_cpus", "The node's CPUs.", Vec::new()),
        ("node_capacity_memory_mib", "The node's memory.", Vec::new()),
        (
            "node_allocatable_cpus",
            "CPUs the node offers to VMs.",
            Vec::new(),
        ),
        (
            "node_allocatable_memory_mib",
            "Memory the node offers to VMs.",
            Vec::new(),
        ),
        (
            "node_allocated_vcpus",
            "vCPUs of the VMs placed on the node.",
            Vec::new(),
        ),
        (
            "node_allocated_memory_mib",
            "Memory of the VMs placed on the node.",
            Vec::new(),
        ),
        ("node_vms", "VMs placed on the node.", Vec::new()),
    ];
    for node in nodes {
        let name = node.spec.name.clone();
        let l = |extra: (&str, &str)| {
            vec![
                ("node".to_string(), name.clone()),
                (extra.0.to_string(), extra.1.to_string()),
            ]
        };
        let p = lower(node.status.phase);
        phase.extend(
            NODE_PHASES
                .iter()
                .map(|v| (l(("phase", v)), i64::from(*v == p))),
        );
        let r = lower(node.status.ready);
        ready.extend(READY.iter().map(|v| (l(("status", v)), i64::from(*v == r))));
        if let Some(c) = cluster {
            heartbeat.push((
                label("node", name.clone()),
                n(c.liveness.silent_for(&node.meta.id).as_secs()),
            ));
        }
        let load = loads.get(&node.meta.id).cloned().unwrap_or_default();
        let values = [
            i64::from(node.spec.unschedulable),
            n(node.status.capacity.cpus),
            n(node.status.capacity.memory_mib),
            n(node.status.allocatable.cpus),
            n(node.status.allocatable.memory_mib),
            n(load.vcpus),
            n(load.mem_mib),
            n(load.vms),
        ];
        for (series, v) in each.iter_mut().zip(values) {
            series.2.push((label("node", name.clone()), v));
        }
    }
    o.family("node_phase", "The node's phase (one-hot).", phase);
    o.family("node_ready", "The node's readiness (one-hot).", ready);
    o.family(
        "node_heartbeat_age_seconds",
        "Since the leader last heard from the node.",
        heartbeat,
    );
    for (name, help, rows) in each {
        o.family(name, help, rows);
    }
}

fn datastores(m: &VmManager, name_of: &impl Fn(&str) -> Option<String>, o: &mut Out) {
    let db = m.database();
    let Ok(list) = crate::datastore::record::list(&db) else {
        return;
    };
    let now = crate::tenancy::now();
    let (mut reachable, mut total, mut free, mut checked) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for d in list {
        let kind = serde_json::to_value(&d.driver)
            .ok()
            .and_then(|v| v["kind"].as_str().map(str::to_string))
            .unwrap_or_default();
        for (node_id, row) in crate::datastore::record::rows(&db, &d.id).unwrap_or_default() {
            let Some(node) = name_of(&node_id) else {
                continue;
            };
            let full = vec![
                ("datastore".to_string(), d.name.clone()),
                ("node".to_string(), node.clone()),
                ("kind".to_string(), kind.clone()),
            ];
            reachable.push((full.clone(), i64::from(row.reachable)));
            total.push((full.clone(), n(row.total_bytes)));
            free.push((full, n(row.free_bytes)));
            checked.push((
                vec![
                    ("datastore".to_string(), d.name.clone()),
                    ("node".to_string(), node),
                ],
                n(now.saturating_sub(row.checked_at)),
            ));
        }
    }
    o.family(
        "datastore_reachable",
        "1 if the node reached the datastore at its last probe.",
        reachable,
    );
    o.family(
        "datastore_total_bytes",
        "The datastore's size, as the node sees it.",
        total,
    );
    o.family(
        "datastore_free_bytes",
        "The datastore's free space, as the node sees it.",
        free,
    );
    o.family(
        "datastore_checked_age_seconds",
        "Since the node last probed the datastore.",
        checked,
    );
}

fn vm_series(vms: &[crate::models::Vm], name_of: &impl Fn(&str) -> Option<String>, o: &mut Out) {
    use std::collections::BTreeMap;
    // Every phase on every node that has a VM, so a phase that empties
    // reads 0 rather than disappearing.
    let mut by: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let (mut pending, mut unschedulable) = (0i64, 0i64);
    let mut migrations: BTreeMap<String, i64> = MIGRATION_PHASES
        .iter()
        .map(|p| (p.to_string(), 0))
        .collect();
    for v in vms {
        let node = v
            .status
            .placement
            .as_ref()
            .and_then(|p| name_of(&p.node))
            .unwrap_or_default();
        *by.entry(node)
            .or_default()
            .entry(lower(v.status.phase))
            .or_default() += 1;
        if v.status.placement.is_none() && v.deletion_requested_at.is_none() {
            pending += 1;
        }
        if v.status.conditions.iter().any(|c| {
            c.kind == "Scheduled"
                && c.status == crate::models::Tristate::False
                && c.reason == "Unschedulable"
        }) {
            unschedulable += 1;
        }
        if let Some(mg) = v.status.migrating() {
            *migrations.entry(lower(mg.phase)).or_default() += 1;
        }
    }
    let rows = by
        .into_iter()
        .flat_map(|(node, counts)| {
            VM_PHASES.iter().map(move |p| {
                (
                    vec![
                        ("phase".to_string(), p.to_string()),
                        ("node".to_string(), node.clone()),
                    ],
                    counts.get(*p).copied().unwrap_or(0),
                )
            })
        })
        .collect();
    o.family(
        "vms",
        "VMs by phase and node (node empty for a VM not placed).",
        rows,
    );
    o.gauge(
        "vms_pending",
        "VMs waiting to be placed on a node.",
        pending,
    );
    o.gauge(
        "vms_unschedulable",
        "VMs the scheduler can't place.",
        unschedulable,
    );
    o.family(
        "migrations",
        "Migrations in progress, by phase.",
        migrations
            .into_iter()
            .map(|(p, c)| (label("phase", p), c))
            .collect(),
    );
}

/// §3.1's queue and netd: every server's own.
async fn own_state(m: &VmManager, o: &mut Out) {
    let (pending, in_flight) = m.queue_stats();
    o.gauge(
        "reconcile_queue_pending",
        "Keys waiting in this server's controllers' queue.",
        n(pending),
    );
    o.gauge(
        "reconcile_queue_in_flight",
        "Keys this server's controllers are working on.",
        n(in_flight),
    );
    let unknown = m
        .list_vms()
        .await
        .iter()
        .filter(|v| v.status.phase == crate::models::VmPhase::Unknown)
        .count();
    o.gauge(
        "reconcile_unknown_vms",
        "VMs in phase Unknown, as GET /system/reconcile lists them.",
        n(unknown),
    );
    let netd = matches!(m.netd().probe(), (crate::network::NetdAccess::Full, Ok(_)));
    o.gauge(
        "netd_connected",
        "1 if this server's netd answers with full access.",
        i64::from(netd),
    );
}

/// §3.1's Raft series, and §3.2's on the leader.
fn raft(c: &crate::cluster::Cluster, node: &ClusterNode, o: &mut Out) {
    let mt = node.raft.metrics().borrow().clone();
    let leader = c.is_leader();
    o.gauge(
        "raft_leader",
        "1 if this server is the Raft leader.",
        i64::from(leader),
    );
    let state = format!("{:?}", mt.state).to_lowercase();
    o.family(
        "raft_state",
        "This server's Raft state (one-hot).",
        one_hot("state", &RAFT_STATES, &state),
    );
    o.gauge("raft_term", "This server's Raft term.", n(mt.current_term));
    o.gauge(
        "raft_last_log_index",
        "The last index in this server's Raft log.",
        n(mt.last_log_index.unwrap_or(0)),
    );
    o.gauge(
        "raft_last_applied_index",
        "The last index this server applied.",
        n(mt.last_applied.map(|l| l.index).unwrap_or(0)),
    );
    o.gauge(
        "raft_has_leader",
        "1 if this server knows a leader.",
        i64::from(mt.current_leader.is_some()),
    );
    let stalled = node
        .stalled_since()
        .map(|t| SystemTime::now().duration_since(t).unwrap_or_default());
    o.gauge(
        "raft_stalled",
        "1 while this server's Raft is stalled (spec/14-clustering.md D30).",
        i64::from(stalled.is_some()),
    );
    o.gauge(
        "raft_stalled_seconds",
        "How long this server's Raft has been stalled, 0 when it isn't.",
        n(stalled.map(|d| d.as_secs()).unwrap_or(0)),
    );
    if !leader {
        return;
    }
    o.gauge(
        "raft_voters",
        "Voters in the Raft membership.",
        n(node.voters().len()),
    );
    o.gauge(
        "raft_learners",
        "Learners in the Raft membership.",
        n(node.learners().len()),
    );
    let nodes = crate::node::NodeStore::new(c.db.clone())
        .list()
        .unwrap_or_default();
    let last = mt.last_log_index.unwrap_or(0);
    let lag = mt
        .replication
        .as_ref()
        .map(|r| {
            r.iter()
                .filter(|(id, _)| **id != node.id)
                .filter_map(|(id, matched)| {
                    let name = nodes
                        .iter()
                        .find(|n| n.status.raft_id == Some(*id))?
                        .spec
                        .name
                        .clone();
                    let matched = matched.as_ref().map(|l| l.index).unwrap_or(0);
                    Some((label("node", name), n(last.saturating_sub(matched))))
                })
                .collect()
        })
        .unwrap_or_default();
    o.family(
        "raft_replication_lag_entries",
        "Entries a follower has yet to match, on the leader.",
        lag,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_one_hot_family_has_one_series_at_1() {
        let mut o = Out::new();
        o.family(
            "raft_state",
            "help",
            one_hot("state", &RAFT_STATES, "follower"),
        );
        o.family("empty", "nothing to say", Vec::new());
        let body = o.finish();
        assert!(
            body.contains("glidex_raft_state{state=\"follower\"} 1"),
            "{body}"
        );
        assert_eq!(body.matches("glidex_raft_state{").count(), 5, "{body}");
        assert_eq!(body.matches("} 1\n").count(), 1, "{body}");
        assert!(!body.contains("glidex_empty"), "{body}");
        assert!(body.ends_with("# EOF\n"), "{body}");
    }
}
