//! RoCE peers (spec/09-networking.md §8.7.3): each node publishes its RoCE
//! addresses in `status.roce`, and gives its own netd the other nodes'
//! whenever they change. netd keeps the routes and neighbour entries.

use crate::network::NetError;
use crate::node::{Node, NodeRoce};
use crate::state::VmManager;
use glidex_netd::proto::{EnsureRocePeersArgs, Op, UplinkResult};
use glidex_ovs::roce::RocePeer;
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

/// How often a node looks for a change. It reads the store alone; netd is
/// called only when the peers changed or netd restarted.
pub(super) const EVERY: Duration = Duration::from_secs(5);

/// What netd was last sent, so it is sent only changes.
#[derive(Debug, Default)]
pub struct Sent {
    netd: Option<(u64, u64)>,
    /// By (bridge, uplink): the uplink's own side, and its peers.
    uplinks: BTreeMap<(String, String), (NodeRoce, Vec<RocePeer>)>,
    /// What is wrong now, each logged when it first shows.
    failing: Vec<String>,
}

/// The peers of `mine`, an uplink of node `me`: every other live node's
/// address in the same subnet. An address two hosts have can't be reached
/// reliably, and netd refuses a list with one, so it is left out of the
/// peers and in the second list.
fn peers_of(me: &str, mine: &NodeRoce, nodes: &[Node]) -> (Vec<RocePeer>, Vec<IpAddr>) {
    let mut by_address: BTreeMap<IpAddr, Vec<RocePeer>> = BTreeMap::new();
    let mut twice = Vec::new();
    for n in nodes
        .iter()
        .filter(|n| n.meta.id != me && !n.status.phase.is_tombstone())
    {
        for r in n
            .status
            .roce
            .iter()
            .filter(|r| r.subnet == mine.subnet && r.subnet.contains(r.address))
        {
            let Some(mac) = &r.mac else { continue };
            by_address.entry(r.address).or_default().push(RocePeer {
                node: n.meta.id.clone(),
                address: r.address,
                mac: mac.clone(),
            });
        }
    }
    let mut peers = Vec::new();
    for (address, mut at) in by_address {
        if at.len() == 1 && address != mine.address {
            peers.append(&mut at);
        } else {
            twice.push(address);
        }
    }
    (peers, twice)
}

impl VmManager {
    /// The name of another live node with the RoCE address `address`.
    pub(crate) fn roce_address_taken(&self, address: IpAddr) -> Option<String> {
        let me = self.local_node_id();
        self.nodes()
            .list()
            .ok()?
            .into_iter()
            .find(|n| {
                n.meta.id != me
                    && !n.status.phase.is_tombstone()
                    && n.status.roce.iter().any(|r| r.address == address)
            })
            .map(|n| n.spec.name)
    }

    /// An uplink changed: netd may have dropped its peers, so the next round
    /// sends them again. Waits for a round that is running, whose list could
    /// have reached netd before the change.
    pub(crate) fn forget_roce_sent(&self) {
        self.roce_sent.lock().unwrap().uplinks.clear();
    }

    /// Send netd each RoCE uplink's peers where they changed, or netd
    /// restarted. Only in a cluster: a control plane on its own knows no
    /// other node, and must not empty the list of the one that does (a
    /// scratch instance next to it).
    pub(crate) fn roce_round(&self) {
        if self.cluster().is_none() {
            return;
        }
        let nodes = match self.nodes().list() {
            Ok(n) => n,
            Err(e) => return tracing::warn!("RoCE peers: {e}"),
        };
        let me = self.local_node_id();
        let mine = nodes
            .iter()
            .find(|n| n.meta.id == me)
            .map(|n| n.status.roce.clone())
            .unwrap_or_default();
        let mut sent = self.roce_sent.lock().unwrap();
        let netd = self.netd.socket_identity();
        if sent.netd != netd {
            sent.uplinks.clear();
            sent.netd = netd;
        }
        sent.uplinks
            .retain(|k, _| mine.iter().any(|m| (&m.bridge, &m.uplink) == (&k.0, &k.1)));
        if netd.is_none() {
            return;
        }
        let mut failing = Vec::new();
        for m in mine {
            let (peers, twice) = peers_of(&me, &m, &nodes);
            for a in twice {
                failing.push(format!(
                    "{a} is the RoCE address of two nodes; uplink '{}' leaves it out",
                    m.uplink
                ));
            }
            let key = (m.bridge.clone(), m.uplink.clone());
            let want = (m, peers);
            if sent.uplinks.get(&key) == Some(&want) {
                continue;
            }
            let r: Result<UplinkResult, NetError> =
                self.netd.call(Op::EnsureRocePeers(EnsureRocePeersArgs {
                    bridge: key.0.clone(),
                    uplink: key.1.clone(),
                    peers: want.1.clone(),
                }));
            match r {
                Ok(_) => {
                    tracing::info!(uplink = %key.1, peers = want.1.len(), "RoCE peers sent to netd");
                    sent.uplinks.insert(key, want);
                }
                Err(e) => failing.push(format!("RoCE peers of uplink '{}': {e}", key.1)),
            }
        }
        for f in failing.iter().filter(|f| !sent.failing.contains(*f)) {
            tracing::warn!("{f}");
        }
        sent.failing = failing;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{NodePhase, NodeRole, NodeSpec};
    use glidex_netd::proto::{BootRollback, UplinkPhase, UplinkRecord};
    use glidex_ovs::roce::{RoceReport, RoceSpec, RoceState};
    use glidex_ovs::uplink::{UplinkKind, UplinkSpec, UplinkState};

    fn roce(address: &str, mac: Option<&str>) -> NodeRoce {
        NodeRoce {
            bridge: "gxbr-up".into(),
            uplink: "br0".into(),
            address: address.parse().unwrap(),
            subnet: "192.0.2.0/24".parse().unwrap(),
            mac: mac.map(str::to_string),
            gid_v2: true,
            mtu: Some(9000),
        }
    }

    fn node(id: &str, roce: Vec<NodeRoce>) -> Node {
        let mut n = Node::new(
            id,
            NodeSpec {
                name: format!("node-{id}"),
                role: NodeRole::Agent,
                unschedulable: false,
                labels: Default::default(),
                br_int_datapath: Default::default(),
                bridge_mappings: Default::default(),
                drop_spare_files_before: None,
                cordoned_devices: Default::default(),
            },
        );
        n.status.roce = roce;
        n
    }

    fn ids(p: &[RocePeer]) -> Vec<&str> {
        p.iter().map(|p| p.node.as_str()).collect()
    }

    #[test]
    fn peers_are_the_other_live_nodes_in_the_subnet() {
        let mac = Some("02:00:00:00:00:01");
        let mine = roce("192.0.2.1", mac);
        let mut elsewhere = roce("198.51.100.9", mac);
        elsewhere.subnet = "198.51.100.0/24".parse().unwrap();
        let mut gone = node("gone", vec![roce("192.0.2.5", mac)]);
        gone.status.phase = NodePhase::Departed;
        let mut draining = node("draining", vec![roce("192.0.2.6", mac)]);
        draining.status.phase = NodePhase::Draining;
        let mut nodes = vec![
            node("me", vec![mine.clone()]),
            node("b", vec![roce("192.0.2.2", mac)]),
            // An older version publishes nothing.
            node("old", vec![]),
            node("no-mac", vec![roce("192.0.2.4", None)]),
            node("other-net", vec![elsewhere]),
            gone,
            draining,
        ];
        let (peers, twice) = peers_of("me", &mine, &nodes);
        assert_eq!(ids(&peers), ["b", "draining"]);
        assert!(twice.is_empty());

        // One address on two nodes, or on this one too, is left out; the
        // others stay.
        nodes.push(node("c", vec![roce("192.0.2.2", mac)]));
        nodes.push(node("d", vec![roce("192.0.2.1", mac)]));
        let (peers, twice) = peers_of("me", &mine, &nodes);
        assert_eq!(ids(&peers), ["draining"]);
        assert_eq!(
            twice,
            ["192.0.2.1", "192.0.2.2"].map(|a| a.parse::<IpAddr>().unwrap())
        );
    }

    #[test]
    fn a_failed_read_keeps_the_published_mac() {
        let spec = RoceSpec {
            address: "192.0.2.1".parse().unwrap(),
            subnet: "192.0.2.0/24".parse().unwrap(),
            adopt: false,
            dcb: None,
        };
        let mut u = UplinkResult {
            record: UplinkRecord {
                spec: UplinkSpec {
                    name: "br0".into(),
                    bridge: "gxbr-up".into(),
                    kind: UplinkKind::Kernel {
                        ifname: "br0".into(),
                    },
                    migrate_ip: false,
                    roce: Some(spec.clone()),
                },
                orig_driver: None,
                snapshot: None,
                pending: None,
                boot_rollback: None,
                accept_dhcp: false,
            },
            phase: UplinkPhase::Active,
            live: UplinkState::default(),
            classification: None,
            roce: Some(RoceReport {
                address: spec.address,
                subnet: spec.subnet,
                state: RoceState::Ok,
                detail: None,
                mac: Some("02:00:00:00:00:01".into()),
                mtu: Some(9000),
                gid_v2: Some(3),
                dcb: Vec::new(),
                peers: vec![],
            }),
        };
        let of =
            |u: &UplinkResult, before: &[NodeRoce]| NodeRoce::of(std::slice::from_ref(u), before);
        let first = of(&u, &[]);
        assert_eq!(first, [roce("192.0.2.1", Some("02:00:00:00:00:01"))]);
        // netd couldn't read the host this time.
        let report = u.roce.take();
        assert_eq!(of(&u, &first), first);
        // Another address is another entry: nothing is known of it yet.
        u.record.spec.roce.as_mut().unwrap().address = "192.0.2.9".parse().unwrap();
        assert_eq!(of(&u, &first)[0].mac, None);
        // Held off the bridge: no RoCE there.
        u.roce = report;
        u.record.boot_rollback = Some(BootRollback {
            at: 1,
            reason: "gateway".into(),
        });
        assert!(of(&u, &first).is_empty());
        // Records of an older version, and ones without RoCE, are unchanged.
        let v = serde_json::to_value(node("old", vec![])).unwrap();
        assert!(v["status"].get("roce").is_none());
        assert!(
            serde_json::from_value::<Node>(v)
                .unwrap()
                .status
                .roce
                .is_empty()
        );
    }
}
