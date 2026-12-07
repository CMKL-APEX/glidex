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
        self.reg.register(name, help, g);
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
        self.reg.register(name, help, f);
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
    if let Some(c) = m.cluster()
        && let Some(node) = c.node.as_ref()
    {
        raft(&c, node, &mut o);
    }
    o.finish()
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
