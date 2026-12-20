//! Moving Raft leadership to another voter (spec/14-clustering.md D38).
//!
//! openraft 0.9 has no leadership transfer, and a voter refuses to vote
//! while it has heard from a leader within the lease
//! (`election_timeout_max`). Any append renews that lease: a write's, a
//! heartbeat, the round of a ReadIndex check. So the leader stops all three,
//! waits the lease out, and asks the target to stand: the target, with an
//! up-to-date log, wins before any other voter's own election timer fires.

use super::net::Target;
use super::raft::{ClusterNode, RaftId};
use super::runtime::{Cluster, ClusterError};
use crate::node::NodeStore;
use bytes::Bytes;
use glidex_raftstore::openraft::async_runtime::WatchReceiver;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Peer route a leader calls on the voter that is to take over.
pub const ELECT_PATH: &str = "/cluster/v1/elect";

/// Past the lease, so a vote isn't refused for being a few milliseconds early.
const LEASE_MARGIN: Duration = Duration::from_millis(200);

/// How long a ReadIndex check waits for a transfer here: the lease, the
/// election, and a margin.
pub fn settle_limit(node: &ClusterNode) -> Duration {
    Duration::from_millis(node.raft.config().election_timeout_max) * 3
}

fn other(e: impl std::fmt::Display) -> ClusterError {
    ClusterError::Other(e.to_string())
}

/// The voter to hand over to: `asked`, or, with none, the other voter that
/// has replicated the most (the lowest id on a tie). `matched` is what the
/// leader knows each voter has replicated.
pub fn pick_target(
    me: RaftId,
    voters: &[RaftId],
    matched: &BTreeMap<RaftId, u64>,
    asked: Option<RaftId>,
) -> Result<RaftId, String> {
    if let Some(t) = asked {
        if t == me {
            return Err("that node already leads".into());
        }
        if !voters.contains(&t) {
            return Err("that node is not a voter".into());
        }
        return Ok(t);
    }
    voters
        .iter()
        .copied()
        .filter(|v| *v != me)
        .max_by_key(|v| (matched.get(v).copied().unwrap_or(0), std::cmp::Reverse(*v)))
        .ok_or_else(|| "there is no other voter to take over".into())
}

/// Move leadership from this server, which must lead, to `to` (a node name
/// or id) or to the best other voter. Returns `{"from", "to"}` (names).
pub async fn transfer_leader(c: &Arc<Cluster>, to: Option<&str>) -> Result<Value, ClusterError> {
    let node = c
        .node
        .clone()
        .ok_or_else(|| other("this node is not a server"))?;
    if !node.is_leader() {
        return Err(other("this is not the leader"));
    }
    let nodes = NodeStore::new(c.db.clone()).list().map_err(other)?;
    let name_of = |id: RaftId| {
        nodes
            .iter()
            .find(|n| n.status.raft_id == Some(id))
            .map(|n| n.spec.name.clone())
            .unwrap_or_else(|| id.to_string())
    };
    let asked = match to {
        Some(name) => {
            let n = nodes
                .iter()
                .find(|n| n.spec.name == name || n.meta.id == name)
                .ok_or_else(|| other(format!("no node {name}")))?;
            Some(
                n.status
                    .raft_id
                    .ok_or_else(|| other(format!("{name} is not a server")))?,
            )
        }
        None => None,
    };
    let voters: Vec<RaftId> = node.voters().into_iter().collect();
    // Checked again under the pause, with what each voter has replicated.
    pick_target(node.id, &voters, &BTreeMap::new(), asked).map_err(other)?;
    if c.transfer.send_replace(true) {
        return Err(other("a leadership transfer is already running"));
    }
    let config = node.raft.config();
    let lease = Duration::from_millis(config.election_timeout_max);
    // New API writes now wait at the gate; let those already running end.
    let drained = Instant::now() + lease;
    while c.leader_writes.load(std::sync::atomic::Ordering::SeqCst) > 0 && Instant::now() < drained
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let rt = tokio::runtime::Handle::current();
    let (cl, n) = (c.clone(), node.clone());
    let moved = tokio::task::spawn_blocking(move || {
        // The write lane, without a transaction: writes wait, applies go on.
        cl.db.quiesce(|| {
            rt.block_on(async {
                let r = hand_over(&cl, &n, &voters, asked, lease).await;
                n.raft.runtime_config().heartbeat(true);
                r
            })
        })
    })
    .await
    .map_err(other);
    c.transfer.send_replace(false);
    let target = moved??;
    Ok(json!({ "from": name_of(node.id), "to": name_of(target) }))
}

/// The handover proper, with writes paused: returns the new leader.
async fn hand_over(
    c: &Cluster,
    node: &ClusterNode,
    voters: &[RaftId],
    asked: Option<RaftId>,
    lease: Duration,
) -> Result<RaftId, ClusterError> {
    // The target must hold everything the leader has, or its votes fail.
    let deadline = Instant::now() + lease;
    let target = loop {
        let m = node.raft.metrics().borrow_watched().clone();
        if m.current_leader != Some(node.id) {
            return Err(other("this server stopped leading before the transfer"));
        }
        let last = m.last_log_index.unwrap_or(0);
        let matched: BTreeMap<RaftId, u64> = m
            .replication
            .iter()
            .flatten()
            .map(|(id, l)| (*id, l.map(|l| l.index).unwrap_or(0)))
            .collect();
        let t = pick_target(node.id, voters, &matched, asked).map_err(other)?;
        if matched.get(&t).copied().unwrap_or(0) >= last {
            break t;
        }
        if Instant::now() >= deadline {
            return Err(other(format!(
                "the target has replicated up to {} of {last}; try again",
                matched.get(&t).copied().unwrap_or(0)
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let addr = node
        .raft
        .metrics()
        .borrow_watched()
        .membership_config
        .nodes()
        .find(|(id, _)| **id == target)
        .map(|(_, n)| n.addr.clone())
        .ok_or_else(|| other("no address for the target"))?;
    let target_node = NodeStore::new(c.db.clone())
        .list()
        .map_err(other)?
        .into_iter()
        .find(|n| n.status.raft_id == Some(target))
        .map(|n| n.meta.id)
        .ok_or_else(|| other("no node record for the target"))?;

    node.raft.runtime_config().heartbeat(false);
    tokio::time::sleep(lease + LEASE_MARGIN).await;
    let r = c
        .client
        .request(
            Target::node(target_node, &addr),
            hyper::Method::POST,
            ELECT_PATH,
            &[],
            Bytes::new(),
        )
        .await
        .map_err(other)?;
    if !r.status.is_success() {
        return Err(other(format!(
            "the target refused to stand: {}",
            String::from_utf8_lossy(&r.body)
        )));
    }
    // Its election takes a round trip; a voter whose own timer fired could
    // still win instead.
    let m = node
        .raft
        .wait(Some(lease))
        .metrics(
            |m| m.current_leader.is_some_and(|l| l != node.id),
            "another leader",
        )
        .await
        .map_err(|_| other("leadership didn't move: no other voter was elected in time"))?;
    let now = m.current_leader.unwrap_or(target);
    if now != target {
        return Err(other(format!(
            "leadership moved, but to raft id {now}, not the target"
        )));
    }
    Ok(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_target_is_the_one_asked_or_the_voter_furthest_on() {
        let matched = BTreeMap::from([(2, 40), (3, 41)]);
        assert_eq!(pick_target(1, &[1, 2, 3], &matched, None), Ok(3));
        assert_eq!(pick_target(1, &[1, 2, 3], &matched, Some(2)), Ok(2));
        // A tie goes to the lowest id.
        let tie = BTreeMap::from([(2, 41), (3, 41)]);
        assert_eq!(pick_target(1, &[1, 2, 3], &tie, None), Ok(2));
        assert_eq!(
            pick_target(1, &[1, 2, 3], &matched, Some(1)),
            Err("that node already leads".into())
        );
        assert_eq!(
            pick_target(1, &[1, 2, 3], &matched, Some(4)),
            Err("that node is not a voter".into())
        );
        assert_eq!(
            pick_target(1, &[1], &BTreeMap::new(), None),
            Err("there is no other voter to take over".into())
        );
    }
}
