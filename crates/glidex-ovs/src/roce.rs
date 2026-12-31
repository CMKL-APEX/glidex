//! RoCE on uplinks (spec §8.7, decisions 24–28): this host's RoCE address on
//! the uplink's own interface, and a host route and a permanent neighbour
//! entry for each peer.
//!
//! An uplink on an OVS bridge has no usable RoCE address of its own: §8.5
//! moves the host's address to the bridge, where the RDMA device has no GID
//! for it, and OVS takes the ARP replies, so the kernel never learns the
//! peers' MACs. Everything netd adds carries protocol
//! [`PROTOCOL`] and is in its [`Placed`] record; it
//! changes or deletes only what has both. [`observe`] reads the host, [`plan`]
//! works out what to change (and the report) without touching anything, and
//! [`apply`] runs the plan.

use crate::OvsError;
use crate::dcb::{self, DcbSpec};
use crate::exec::{Cmd, Exec, Program};
use crate::names::validate_mac;
use crate::srcroute::{IpNet, PROTOCOL, PROTOCOL_NAME};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::net::IpAddr;

/// The name of [`PROTOCOL`] for addresses: iproute2 keeps it apart from the
/// routes' `rt_protos`.
pub const RT_ADDRPROTOS_FILE: &str = "/etc/iproute2/rt_addrprotos.d/glidex.conf";

/// An uplink's `roce` (spec §8.7.1). A field this netd doesn't know is
/// refused rather than dropped: the caller would think it applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoceSpec {
    /// This host's RoCE address: for RDMA only (spec §8.7.2).
    pub address: IpAddr,
    /// The subnet its RoCE peers are in; holds `address`.
    pub subnet: IpNet,
    /// Take over an address and permanent neighbour entries set by hand.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub adopt: bool,
    /// The NIC's PFC and trust (spec §8.7.4); none: left alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dcb: Option<DcbSpec>,
}

impl RoceSpec {
    pub fn validate(&self) -> Result<(), OvsError> {
        let a = self.address;
        if a.is_unspecified() || a.is_loopback() || a.is_multicast() {
            return Err(OvsError::invalid(format!(
                "{a} can't be a host's RoCE address"
            )));
        }
        if !self.subnet.contains(a) {
            return Err(OvsError::invalid(format!(
                "the RoCE address {a} is not in the RoCE subnet {}",
                self.subnet
            )));
        }
        self.dcb.as_ref().map_or(Ok(()), DcbSpec::validate)
    }

    /// Whether `peers` can be this uplink's (spec §8.7.3).
    pub fn check_peers(&self, peers: &[RocePeer]) -> Result<(), OvsError> {
        let mut seen = BTreeSet::new();
        for p in peers {
            validate_mac(&p.mac)?;
            if p.address == self.address {
                return Err(OvsError::invalid(format!(
                    "peer '{}' has this host's own RoCE address {}",
                    p.node, p.address
                )));
            }
            if !self.subnet.contains(p.address) {
                return Err(OvsError::invalid(format!(
                    "peer '{}': {} is not in the RoCE subnet {}",
                    p.node, p.address, self.subnet
                )));
            }
            if !seen.insert(p.address) {
                return Err(OvsError::invalid(format!(
                    "two RoCE peers have the address {}",
                    p.address
                )));
            }
        }
        Ok(())
    }
}

/// Another host's RoCE side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RocePeer {
    /// Its node id, for reports.
    pub node: String,
    pub address: IpAddr,
    pub mac: String,
}

/// What netd may have put on the host for one uplink. Written before the
/// host changes, so nothing it added is ever unrecorded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub addresses: BTreeSet<IpAddr>,
    /// Peers with a route or a neighbour entry.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub peers: BTreeSet<IpAddr>,
}

impl Placed {
    pub fn is_empty(&self) -> bool {
        self.addresses.is_empty() && self.peers.is_empty()
    }

    pub fn union(&self, other: &Placed) -> Placed {
        Placed {
            addresses: &self.addresses | &other.addresses,
            peers: &self.peers | &other.peers,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Addr {
    ifname: String,
    ip: IpAddr,
    prefix: u8,
    noprefixroute: bool,
    ours: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Route {
    dst: IpAddr,
    dev: Option<String>,
    prefsrc: Option<IpAddr>,
    ours: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Neigh {
    ip: IpAddr,
    mac: Option<String>,
    permanent: bool,
    ours: bool,
}

/// The host as [`plan`] needs it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    addrs: Vec<Addr>,
    /// Routes to single addresses in table `main`.
    routes: Vec<Route>,
    /// Neighbour entries on the uplink's interface.
    neighs: Vec<Neigh>,
}

/// Whether an object's protocol is netd's. Without the names file an
/// address's shows in hex.
pub(crate) fn is_ours(v: &Value) -> bool {
    v.get("protocol")
        .and_then(Value::as_str)
        .is_some_and(|p| p == PROTOCOL_NAME || p == PROTOCOL.to_string() || p == "0x4d")
}

fn ip_of(v: &Value, key: &str) -> Option<IpAddr> {
    v.get(key)?.as_str()?.parse().ok()
}

/// `ip -j …`. Unreadable output is an error, not an empty host: netd would
/// miss a conflict and write over it.
fn ip_json(exec: &dyn Exec, args: &[&str]) -> Result<Vec<Value>, OvsError> {
    let cmd = Cmd::new(Program::IpAddrProto, args.iter().copied());
    let out = exec.check(&cmd)?;
    if out.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(Vec::new());
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| OvsError::Io(format!("{}: unreadable output: {e}", cmd.display())))
}

/// Every interface's addresses, the `main` table's host routes and
/// `ifname`'s neighbour entries.
pub fn observe(exec: &dyn Exec, ifname: &str) -> Result<Observed, OvsError> {
    let mut obs = Observed::default();
    for link in ip_json(exec, &["-j", "addr", "show"])? {
        let Some(name) = link.get("ifname").and_then(Value::as_str) else {
            continue;
        };
        for a in link
            .get("addr_info")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let (Some(ip), Some(prefix)) = (
                ip_of(a, "local"),
                a.get("prefixlen").and_then(Value::as_u64),
            ) {
                obs.addrs.push(Addr {
                    ifname: name.to_string(),
                    ip,
                    prefix: prefix as u8,
                    noprefixroute: a.get("noprefixroute").and_then(Value::as_bool) == Some(true),
                    ours: is_ours(a),
                });
            }
        }
    }
    for family in ["-4", "-6"] {
        for r in ip_json(exec, &[family, "-j", "route", "show", "table", "main"])? {
            // A single address prints without its prefix length.
            let Some(dst) = ip_of(&r, "dst") else {
                continue;
            };
            obs.routes.push(Route {
                dst,
                dev: r.get("dev").and_then(Value::as_str).map(str::to_string),
                prefsrc: ip_of(&r, "prefsrc"),
                ours: is_ours(&r),
            });
        }
        for n in ip_json(exec, &[family, "-j", "neigh", "show", "dev", ifname])? {
            let Some(ip) = ip_of(&n, "dst") else {
                continue;
            };
            obs.neighs.push(Neigh {
                ip,
                mac: n.get("lladdr").and_then(Value::as_str).map(str::to_string),
                permanent: n
                    .get("state")
                    .and_then(Value::as_array)
                    .is_some_and(|s| s.iter().any(|x| x.as_str() == Some("PERMANENT"))),
                ours: is_ours(&n),
            });
        }
    }
    Ok(obs)
}

impl Observed {
    /// An interface other than `ifname` that has `ip`.
    pub fn other_interface(&self, ip: IpAddr, ifname: &str) -> Option<&str> {
        self.addrs
            .iter()
            .find(|a| a.ip == ip && a.ifname != ifname)
            .map(|a| a.ifname.as_str())
    }
}

fn host_prefix(ip: IpAddr) -> u8 {
    if ip.is_ipv6() { 128 } else { 32 }
}

fn host_net(ip: IpAddr) -> String {
    format!("{ip}/{}", host_prefix(ip))
}

fn family(ip: IpAddr) -> &'static str {
    if ip.is_ipv6() { "-6" } else { "-4" }
}

/// One change to the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    DelNeigh {
        peer: IpAddr,
        dev: String,
    },
    DelRoute {
        peer: IpAddr,
        dev: String,
    },
    DelAddr {
        ip: IpAddr,
        dev: String,
    },
    /// Replace an address set by hand with netd's. Deleting one of two
    /// entries for the same address might take its GID away, so netd's goes
    /// on last; if that fails, the old one goes back.
    TakeAddr {
        ip: IpAddr,
        dev: String,
        /// Its entries now: prefix length, `noprefixroute`, netd's own.
        old: Vec<(u8, bool, bool)>,
    },
    AddAddr {
        ip: IpAddr,
        dev: String,
    },
    AddRoute {
        peer: IpAddr,
        dev: String,
        src: IpAddr,
    },
    AddNeigh {
        peer: IpAddr,
        mac: String,
        dev: String,
    },
}

fn ip_cmd<S: AsRef<str>>(args: &[S]) -> Cmd {
    Cmd::new(
        Program::IpAddrProto,
        args.iter().map(|a| a.as_ref().to_string()),
    )
}

fn add_addr(ip: IpAddr, dev: &str) -> Cmd {
    let mut args = vec!["addr", "replace"];
    let (net, proto) = (host_net(ip), PROTOCOL.to_string());
    args.extend([net.as_str(), "dev", dev, "noprefixroute"]);
    // Until IPv6's duplicate check ends, the kernel refuses routes from the
    // address; and OVS takes the answers, so the check can't find one.
    if ip.is_ipv6() {
        args.push("nodad");
    }
    args.extend(["proto", proto.as_str()]);
    ip_cmd(&args)
}

fn del_addr(ip: IpAddr, prefix: u8, dev: &str) -> Cmd {
    ip_cmd(&["addr", "del", &format!("{ip}/{prefix}"), "dev", dev])
}

impl Action {
    /// Its commands, in order.
    pub fn cmds(&self) -> Vec<Cmd> {
        let proto = PROTOCOL.to_string();
        match self {
            Action::DelNeigh { peer, dev } => vec![ip_cmd(&[
                family(*peer),
                "neigh",
                "del",
                &peer.to_string(),
                "dev",
                dev,
            ])],
            Action::DelRoute { peer, dev } => vec![ip_cmd(&[
                family(*peer),
                "route",
                "del",
                &host_net(*peer),
                "dev",
                dev,
                "proto",
                &proto,
            ])],
            Action::DelAddr { ip, dev } => vec![del_addr(*ip, host_prefix(*ip), dev)],
            Action::TakeAddr { ip, dev, old } => old
                .iter()
                .map(|(prefix, _, _)| del_addr(*ip, *prefix, dev))
                .chain([add_addr(*ip, dev)])
                .collect(),
            Action::AddAddr { ip, dev } => vec![add_addr(*ip, dev)],
            Action::AddRoute { peer, dev, src } => vec![ip_cmd(&[
                family(*peer),
                "route",
                "replace",
                &host_net(*peer),
                "dev",
                dev,
                "src",
                &src.to_string(),
                "proto",
                &proto,
            ])],
            Action::AddNeigh { peer, mac, dev } => vec![ip_cmd(&[
                family(*peer),
                "neigh",
                "replace",
                &peer.to_string(),
                "lladdr",
                mac,
                "dev",
                dev,
                "nud",
                "permanent",
                "proto",
                &proto,
            ])],
        }
    }

    /// Put back the addresses set by hand that [`Action::TakeAddr`] deleted.
    fn undo(&self) -> Vec<Cmd> {
        let Action::TakeAddr { ip, dev, old } = self else {
            return Vec::new();
        };
        old.iter()
            .filter(|(_, _, ours)| !ours)
            .map(|(prefix, noprefixroute, _)| {
                let mut args = vec![
                    "addr".to_string(),
                    "replace".into(),
                    format!("{ip}/{prefix}"),
                    "dev".into(),
                    dev.clone(),
                ];
                if *noprefixroute {
                    args.push("noprefixroute".into());
                }
                ip_cmd(&args)
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoceState {
    Ok,
    #[default]
    Missing,
    /// Something that isn't netd's is in the way; netd leaves it alone.
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerReport {
    pub node: String,
    pub address: IpAddr,
    pub mac: String,
    pub state: RoceState,
    /// Why it isn't `ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// An uplink's RoCE side as it is (spec §8.7.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoceReport {
    pub address: IpAddr,
    pub subnet: IpNet,
    pub state: RoceState,
    /// Why it isn't `ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The interface's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtu: Option<u32>,
    /// The index of the address's RoCE v2 GID; without one RoCE can't use
    /// the address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid_v2: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<PeerReport>,
    /// The physical ports' PFC and trust, with `dcb`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dcb: Vec<dcb::PortReport>,
}

impl RoceReport {
    /// What the host page and `gxctl` warn about.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        let why = |d: &Option<String>| d.clone().unwrap_or_default();
        match self.state {
            RoceState::Ok if self.gid_v2.is_none() => out.push(format!(
                "the RoCE address {} has no RoCE v2 GID: no RDMA device carries this interface",
                self.address
            )),
            RoceState::Ok => {}
            _ => out.push(format!(
                "the RoCE address {}: {}",
                self.address,
                why(&self.detail)
            )),
        }
        for p in self.peers.iter().filter(|p| p.state != RoceState::Ok) {
            out.push(format!(
                "RoCE peer {} ({}): {}",
                p.node,
                p.address,
                why(&p.detail)
            ));
        }
        out
    }
}

/// What to change, what netd then has on the host, and how it is now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub actions: Vec<Action>,
    pub placed: Placed,
    pub report: Option<RoceReport>,
}

/// The changes that bring `ifname` to `want` (none: RoCE is off, and only
/// what netd placed goes). `adopt` takes over what was set by hand; only a
/// request asks for it, never a repeated pass, so netd doesn't fight a
/// manager that puts its own back.
pub fn plan(
    ifname: &str,
    want: Option<(&RoceSpec, &[RocePeer])>,
    placed: &Placed,
    obs: &Observed,
    adopt: bool,
) -> Plan {
    let mut out = Plan::default();
    let dev = ifname.to_string();
    let wanted_peer = |ip: &IpAddr| want.is_some_and(|(_, ps)| ps.iter().any(|p| p.address == *ip));

    // Stale ones first: neighbour entries, routes, then the address they use.
    for peer in placed.peers.iter().filter(|p| !wanted_peer(p)) {
        if obs.neighs.iter().any(|n| n.ip == *peer && n.ours) {
            out.actions.push(Action::DelNeigh {
                peer: *peer,
                dev: dev.clone(),
            });
        }
        if obs
            .routes
            .iter()
            .any(|r| r.dst == *peer && r.ours && r.dev.as_deref() == Some(ifname))
        {
            out.actions.push(Action::DelRoute {
                peer: *peer,
                dev: dev.clone(),
            });
        }
    }
    for ip in &placed.addresses {
        if want.is_none_or(|(s, _)| s.address != *ip)
            && obs.addrs.iter().any(|a| {
                a.ifname == ifname && a.ip == *ip && a.prefix == host_prefix(*ip) && a.ours
            })
        {
            out.actions.push(Action::DelAddr {
                ip: *ip,
                dev: dev.clone(),
            });
        }
    }
    let Some((spec, peers)) = want else {
        return out;
    };

    // The address.
    let ip = spec.address;
    let here: Vec<&Addr> = obs
        .addrs
        .iter()
        .filter(|a| a.ip == ip && a.ifname == ifname)
        .collect();
    let elsewhere = obs.other_interface(ip, ifname);
    let by_hand = here.iter().any(|a| !a.ours);
    let right = here
        .iter()
        .any(|a| a.ours && a.prefix == host_prefix(ip) && a.noprefixroute);
    let (state, detail) = if let Some(other) = elsewhere {
        (RoceState::Conflict, Some(format!("it is also on {other}")))
    } else if by_hand {
        (
            RoceState::Conflict,
            Some(format!(
                "it was put on {ifname} by something else (netplan, or by hand); remove it there, or set it with adopt"
            )),
        )
    } else if right {
        (RoceState::Ok, None)
    } else {
        (RoceState::Missing, Some(format!("not on {ifname}")))
    };
    // Whether the peers' routes can use it as their source.
    let mut usable = elsewhere.is_none() && !here.is_empty();
    if elsewhere.is_none() {
        if by_hand && adopt {
            out.actions.push(Action::TakeAddr {
                ip,
                dev: dev.clone(),
                old: here
                    .iter()
                    .map(|a| (a.prefix, a.noprefixroute, a.ours))
                    .collect(),
            });
            out.placed.addresses.insert(ip);
        } else if !by_hand {
            if !right {
                out.actions.push(Action::AddAddr {
                    ip,
                    dev: dev.clone(),
                });
            }
            out.placed.addresses.insert(ip);
            usable = true;
        }
    }

    let mut report = RoceReport {
        address: ip,
        subnet: spec.subnet,
        state,
        detail,
        mac: None,
        mtu: None,
        gid_v2: None,
        peers: Vec::new(),
        dcb: Vec::new(),
    };
    for p in peers {
        let routes: Vec<&Route> = obs.routes.iter().filter(|r| r.dst == p.address).collect();
        let route_ok = routes
            .iter()
            .any(|r| r.ours && r.dev.as_deref() == Some(ifname) && r.prefsrc == Some(ip));
        let neigh = obs.neighs.iter().find(|n| n.ip == p.address);
        let neigh_ok = neigh.is_some_and(|n| {
            n.ours
                && n.permanent
                && n.mac
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case(&p.mac))
        });
        let route_conflict = routes.iter().any(|r| !r.ours);
        // Dynamic entries are the kernel's, left by ARP that failed through
        // OVS: not another manager's.
        let neigh_conflict = neigh.is_some_and(|n| n.permanent && !n.ours);
        let (state, detail) = if route_conflict {
            (
                RoceState::Conflict,
                Some("a route to it isn't glidex's".to_string()),
            )
        } else if neigh_conflict {
            (
                RoceState::Conflict,
                Some(format!(
                    "a permanent neighbour entry for it on {ifname} isn't glidex's"
                )),
            )
        } else if route_ok && neigh_ok {
            (RoceState::Ok, None)
        } else {
            let mut missing = Vec::new();
            if !route_ok {
                missing.push("route");
            }
            if !neigh_ok {
                missing.push("neighbour entry");
            }
            (
                RoceState::Missing,
                Some(format!("no {}", missing.join(" or "))),
            )
        };
        report.peers.push(PeerReport {
            node: p.node.clone(),
            address: p.address,
            mac: p.mac.clone(),
            state,
            detail,
        });
        if !usable || route_conflict || (neigh_conflict && !adopt) {
            // What netd placed for it before stays recorded.
            if placed.peers.contains(&p.address) {
                out.placed.peers.insert(p.address);
            }
            continue;
        }
        out.placed.peers.insert(p.address);
        if !route_ok {
            out.actions.push(Action::AddRoute {
                peer: p.address,
                dev: dev.clone(),
                src: ip,
            });
        }
        if !neigh_ok {
            out.actions.push(Action::AddNeigh {
                peer: p.address,
                mac: p.mac.clone(),
                dev: dev.clone(),
            });
        }
    }
    out.report = Some(report);
    out
}

/// What [`apply`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    /// The commands that ran.
    pub done: Vec<String>,
    /// The failures, as `command: error`.
    pub errors: Vec<String>,
}

impl Applied {
    /// It couldn't start.
    pub fn failed(e: OvsError) -> Self {
        Self {
            done: Vec::new(),
            errors: vec![e.to_string()],
        }
    }
}

/// iproute2 before address protocols refuses `proto` on an address.
fn explain(cmd: &Cmd, e: OvsError) -> String {
    let e = e.to_string();
    let hint = if e.contains("\"proto\" is a garbage") {
        " (this host's iproute2 can't mark addresses; RoCE uplinks need Ubuntu 26.04's, or the mlnx-iproute2 package of NVIDIA's drivers)"
    } else {
        ""
    };
    format!("{}: {e}{hint}", cmd.display())
}

/// Run a plan's actions, every one even when some fail.
pub fn apply(exec: &dyn Exec, actions: &[Action]) -> Applied {
    let mut out = Applied::default();
    for action in actions {
        for cmd in action.cmds() {
            match exec.check(&cmd) {
                Ok(_) => out.done.push(cmd.display()),
                Err(e) => {
                    out.errors.push(explain(&cmd, e));
                    for undo in action.undo() {
                        match exec.check(&undo) {
                            Ok(_) => out.done.push(undo.display()),
                            Err(e) => out.errors.push(explain(&undo, e)),
                        }
                    }
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{Output, RecordingExec};

    const M1: &str = "02:00:00:00:00:51";
    const M2: &str = "02:00:00:00:00:52";

    fn spec() -> RoceSpec {
        RoceSpec {
            address: "192.0.2.50".parse().unwrap(),
            subnet: "192.0.2.0/24".parse().unwrap(),
            adopt: false,
            dcb: None,
        }
    }

    fn peer(n: u8, mac: &str) -> RocePeer {
        RocePeer {
            node: format!("node-{n}"),
            address: format!("192.0.2.{n}").parse().unwrap(),
            mac: mac.into(),
        }
    }

    fn placed(addresses: &[&str], peers: &[&str]) -> Placed {
        let set = |v: &[&str]| v.iter().map(|s| s.parse().unwrap()).collect();
        Placed {
            addresses: set(addresses),
            peers: set(peers),
        }
    }

    /// iproute2 6.19's JSON (captured in a network namespace).
    const HOST_ADDR: &str =
        r#"{"family":"inet","local":"192.0.2.10","prefixlen":24,"scope":"global"}"#;
    const OUR_ADDR: &str = r#"{"family":"inet","local":"192.0.2.50","prefixlen":32,"scope":"global","noprefixroute":true,"protocol":"0x4d"}"#;
    const NETPLAN_ADDR: &str =
        r#"{"family":"inet","local":"192.0.2.50","prefixlen":24,"scope":"global"}"#;
    const OUR_ROUTE: &str = r#"{"dst":"192.0.2.51","dev":"br0","protocol":"glidex","scope":"link","prefsrc":"192.0.2.50","flags":[]}"#;
    const OUR_NEIGH: &str = r#"{"dst":"192.0.2.51","lladdr":"02:00:00:00:00:51","state":["PERMANENT"],"protocol":"glidex"}"#;

    fn host(br0: &str, ovs: &str, routes: &str, neighs: &str) -> RecordingExec {
        let exec = RecordingExec::new();
        exec.on(
            "ip -j addr show",
            Output::ok(format!(
                r#"[{{"ifname":"br0","addr_info":[{br0}]}},{{"ifname":"gxbr-up","addr_info":[{ovs}]}}]"#
            )),
        );
        exec.on(
            "ip -4 -j route show table main",
            Output::ok(format!("[{routes}]")),
        );
        exec.on(
            "ip -4 -j neigh show dev br0",
            Output::ok(format!("[{neighs}]")),
        );
        exec
    }

    fn cmds(p: &Plan) -> Vec<String> {
        p.actions
            .iter()
            .flat_map(|a| a.cmds())
            .map(|c| c.display())
            .collect()
    }

    fn planned(exec: &RecordingExec, peers: &[RocePeer], had: &Placed, adopt: bool) -> Plan {
        plan(
            "br0",
            Some((&spec(), peers)),
            had,
            &observe(exec, "br0").unwrap(),
            adopt,
        )
    }

    #[test]
    fn a_new_address_and_its_peers() {
        // The kernel's own failed and stale entries aren't conflicts.
        let exec = host(
            "",
            HOST_ADDR,
            "",
            r#"{"dst":"192.0.2.51","state":["FAILED"]},{"dst":"192.0.2.52","lladdr":"02:00:00:00:00:99","state":["STALE"]}"#,
        );
        let p = planned(
            &exec,
            &[peer(51, M1), peer(52, M2)],
            &Placed::default(),
            false,
        );
        assert_eq!(
            cmds(&p),
            [
                "ip addr replace 192.0.2.50/32 dev br0 noprefixroute proto 77",
                "ip -4 route replace 192.0.2.51/32 dev br0 src 192.0.2.50 proto 77",
                "ip -4 neigh replace 192.0.2.51 lladdr 02:00:00:00:00:51 dev br0 nud permanent proto 77",
                "ip -4 route replace 192.0.2.52/32 dev br0 src 192.0.2.50 proto 77",
                "ip -4 neigh replace 192.0.2.52 lladdr 02:00:00:00:00:52 dev br0 nud permanent proto 77",
            ]
        );
        assert_eq!(
            p.placed,
            placed(&["192.0.2.50"], &["192.0.2.51", "192.0.2.52"])
        );
        let r = p.report.unwrap();
        assert_eq!(r.state, RoceState::Missing);
        assert!(r.peers.iter().all(|p| p.state == RoceState::Missing));
    }

    #[test]
    fn nothing_to_do_when_it_is_all_there() {
        let had = placed(&["192.0.2.50"], &["192.0.2.51"]);
        for proto in ["0x4d", "77", "glidex"] {
            let ours = OUR_ADDR.replace("0x4d", proto);
            let exec = host(&ours, HOST_ADDR, OUR_ROUTE, OUR_NEIGH);
            let p = planned(&exec, &[peer(51, "02:00:00:00:00:51")], &had, false);
            assert_eq!(cmds(&p), Vec::<String>::new(), "protocol {proto}");
            assert_eq!(p.placed, had);
            let r = p.report.unwrap();
            assert_eq!(r.state, RoceState::Ok);
            assert_eq!(r.peers[0].state, RoceState::Ok);
            // Without a GID it still can't carry RoCE.
            assert_eq!(r.warnings().len(), 1);
        }
    }

    #[test]
    fn a_peers_new_mac_and_a_departed_peer() {
        let had = placed(&["192.0.2.50"], &["192.0.2.51", "192.0.2.52"]);
        let neighs = format!(
            "{OUR_NEIGH},{}",
            OUR_NEIGH.replace("192.0.2.51", "192.0.2.52")
        );
        let routes = format!(
            "{OUR_ROUTE},{}",
            OUR_ROUTE.replace("192.0.2.51", "192.0.2.52")
        );
        let exec = host(OUR_ADDR, HOST_ADDR, &routes, &neighs);
        let p = planned(&exec, &[peer(51, "02:00:00:00:00:aa")], &had, false);
        assert_eq!(
            cmds(&p),
            [
                "ip -4 neigh del 192.0.2.52 dev br0",
                "ip -4 route del 192.0.2.52/32 dev br0 proto 77",
                "ip -4 neigh replace 192.0.2.51 lladdr 02:00:00:00:00:aa dev br0 nud permanent proto 77",
            ]
        );
        assert_eq!(p.placed, placed(&["192.0.2.50"], &["192.0.2.51"]));
    }

    #[test]
    fn an_address_set_by_hand_is_a_conflict_until_adopted() {
        let exec = host(NETPLAN_ADDR, HOST_ADDR, "", "");
        let p = planned(&exec, &[peer(51, M1)], &Placed::default(), false);
        // The peers still work with it: only the address is left alone.
        assert_eq!(
            cmds(&p),
            [
                "ip -4 route replace 192.0.2.51/32 dev br0 src 192.0.2.50 proto 77",
                "ip -4 neigh replace 192.0.2.51 lladdr 02:00:00:00:00:51 dev br0 nud permanent proto 77",
            ]
        );
        assert!(p.placed.addresses.is_empty(), "not netd's to delete");
        assert_eq!(p.report.unwrap().state, RoceState::Conflict);

        let p = planned(&exec, &[], &Placed::default(), true);
        assert_eq!(
            cmds(&p),
            [
                "ip addr del 192.0.2.50/24 dev br0",
                "ip addr replace 192.0.2.50/32 dev br0 noprefixroute proto 77",
            ]
        );
        assert_eq!(p.placed, placed(&["192.0.2.50"], &[]));
    }

    #[test]
    fn a_failed_adoption_puts_the_old_address_back() {
        let exec = host(NETPLAN_ADDR, HOST_ADDR, "", "");
        // iproute2 6.1's answer.
        exec.on(
            "ip addr replace 192.0.2.50/32",
            Output {
                status: 255,
                stderr: b"Error: either \"local\" is duplicate, or \"proto\" is a garbage."
                    .to_vec(),
                ..Default::default()
            },
        );
        let p = planned(&exec, &[], &Placed::default(), true);
        exec.clear_calls();
        let done = apply(&exec, &p.actions);
        assert_eq!(
            exec.calls(),
            [
                "ip addr del 192.0.2.50/24 dev br0",
                "ip addr replace 192.0.2.50/32 dev br0 noprefixroute proto 77",
                "ip addr replace 192.0.2.50/24 dev br0",
            ]
        );
        assert_eq!(done.errors.len(), 1);
        assert!(done.errors[0].contains("mlnx-iproute2"), "{done:?}");
    }

    #[test]
    fn an_address_on_another_interface_stops_everything() {
        let exec = host("", NETPLAN_ADDR, "", "");
        for adopt in [false, true] {
            let p = planned(&exec, &[peer(51, M1)], &Placed::default(), adopt);
            assert_eq!(cmds(&p), Vec::<String>::new());
            assert!(p.placed.is_empty());
            let r = p.report.unwrap();
            assert_eq!(r.state, RoceState::Conflict);
            assert!(r.detail.unwrap().contains("gxbr-up"));
        }
    }

    #[test]
    fn another_managers_route_or_permanent_entry_is_a_conflict() {
        let hand = OUR_NEIGH.replace(r#","protocol":"glidex""#, "");
        let exec = host(OUR_ADDR, HOST_ADDR, "", &hand);
        let had = placed(&["192.0.2.50"], &[]);
        let p = planned(&exec, &[peer(51, M1)], &had, false);
        assert_eq!(cmds(&p), Vec::<String>::new());
        assert!(p.placed.peers.is_empty());
        assert_eq!(p.report.unwrap().peers[0].state, RoceState::Conflict);
        // Adopting takes the entry; `replace` marks it.
        let p = planned(&exec, &[peer(51, M1)], &had, true);
        assert_eq!(cmds(&p).len(), 2);

        // `ip route replace` would write over someone's route: never.
        let route = OUR_ROUTE.replace("glidex", "static");
        let exec = host(OUR_ADDR, HOST_ADDR, &route, "");
        for adopt in [false, true] {
            let p = planned(&exec, &[peer(51, M1)], &had, adopt);
            assert_eq!(cmds(&p), Vec::<String>::new());
            assert_eq!(p.report.unwrap().peers[0].state, RoceState::Conflict);
        }
    }

    #[test]
    fn turning_it_off_deletes_only_what_is_marked_and_recorded() {
        let hand = OUR_NEIGH
            .replace("192.0.2.51", "192.0.2.52")
            .replace(r#","protocol":"glidex""#, "");
        let unrecorded = OUR_NEIGH.replace("192.0.2.51", "192.0.2.53");
        let exec = host(
            &format!("{OUR_ADDR},{HOST_ADDR}"),
            "",
            OUR_ROUTE,
            &format!("{OUR_NEIGH},{hand},{unrecorded}"),
        );
        let had = placed(&["192.0.2.50"], &["192.0.2.51", "192.0.2.52"]);
        let obs = observe(&exec, "br0").unwrap();
        let p = plan("br0", None, &had, &obs, false);
        assert_eq!(
            cmds(&p),
            [
                "ip -4 neigh del 192.0.2.51 dev br0",
                "ip -4 route del 192.0.2.51/32 dev br0 proto 77",
                "ip addr del 192.0.2.50/32 dev br0",
            ]
        );
        assert!(p.placed.is_empty() && p.report.is_none());

        // An address someone put back unmarked stays.
        let exec = host(NETPLAN_ADDR, "", "", "");
        let obs = observe(&exec, "br0").unwrap();
        assert_eq!(cmds(&plan("br0", None, &had, &obs, false)).len(), 0);
    }

    #[test]
    fn a_changed_address_moves_the_routes() {
        let exec = host(OUR_ADDR, HOST_ADDR, OUR_ROUTE, OUR_NEIGH);
        let mut to = spec();
        to.address = "192.0.2.60".parse().unwrap();
        let had = placed(&["192.0.2.50"], &["192.0.2.51"]);
        let obs = observe(&exec, "br0").unwrap();
        let p = plan("br0", Some((&to, &[peer(51, M1)])), &had, &obs, false);
        assert_eq!(
            cmds(&p),
            [
                "ip addr del 192.0.2.50/32 dev br0",
                "ip addr replace 192.0.2.60/32 dev br0 noprefixroute proto 77",
                "ip -4 route replace 192.0.2.51/32 dev br0 src 192.0.2.60 proto 77",
            ]
        );
    }

    #[test]
    fn ipv6() {
        let exec = RecordingExec::new();
        exec.on(
            "ip -j addr show",
            Output::ok(r#"[{"ifname":"br0","addr_info":[]}]"#),
        );
        let s = RoceSpec {
            address: "2001:db8::50".parse().unwrap(),
            subnet: "2001:db8::/64".parse().unwrap(),
            adopt: false,
            dcb: None,
        };
        let peers = [RocePeer {
            node: "b".into(),
            address: "2001:db8::51".parse().unwrap(),
            mac: M1.into(),
        }];
        let obs = observe(&exec, "br0").unwrap();
        let p = plan("br0", Some((&s, &peers)), &Placed::default(), &obs, false);
        assert_eq!(
            cmds(&p),
            [
                "ip addr replace 2001:db8::50/128 dev br0 noprefixroute nodad proto 77",
                "ip -6 route replace 2001:db8::51/128 dev br0 src 2001:db8::50 proto 77",
                "ip -6 neigh replace 2001:db8::51 lladdr 02:00:00:00:00:51 dev br0 nud permanent proto 77",
            ]
        );
    }

    #[test]
    fn unreadable_output_is_an_error() {
        let exec = RecordingExec::new();
        exec.on("ip -j addr show", Output::ok("not json"));
        assert!(observe(&exec, "br0").is_err());
    }

    #[test]
    fn specs_and_peers_are_checked() {
        spec().validate().unwrap();
        for (a, net) in [
            ("198.51.100.5", "192.0.2.0/24"),
            ("2001:db8::5", "192.0.2.0/24"),
            ("127.0.0.1", "127.0.0.0/8"),
        ] {
            let s = RoceSpec {
                address: a.parse().unwrap(),
                subnet: net.parse().unwrap(),
                adopt: false,
                dcb: None,
            };
            assert_eq!(s.validate().unwrap_err().code(), "invalid_argument", "{a}");
        }
        spec().check_peers(&[peer(51, M1), peer(52, M2)]).unwrap();
        let mut far = peer(53, M1);
        far.address = "198.51.100.1".parse().unwrap();
        for bad in [
            vec![peer(50, M1)],
            vec![peer(51, "nope")],
            vec![peer(51, M1), peer(51, M2)],
            vec![far],
        ] {
            assert!(spec().check_peers(&bad).is_err(), "{bad:?}");
        }
        // A setting this netd doesn't know isn't dropped silently.
        assert!(
            serde_json::from_str::<RoceSpec>(
                r#"{"address":"192.0.2.50","subnet":"192.0.2.0/24","dcb":{}}"#
            )
            .is_err()
        );
    }

    /// Real addresses, routes and neighbour entries, inside a network
    /// namespace of its own: set up, a peer's MAC change, a link that goes
    /// down, adoption, and turning it off. Needs an iproute2 that marks
    /// addresses (Ubuntu 26.04's or NVIDIA's). As root:
    ///
    /// ```text
    /// unshare -n <test binary> --ignored roce_in_a_network_namespace
    /// ```
    #[test]
    #[ignore = "needs root, inside a network namespace"]
    fn roce_in_a_network_namespace() {
        let ns = |pid: &str| std::fs::read_link(format!("/proc/{pid}/ns/net")).ok();
        assert_ne!(
            ns("self"),
            ns("1"),
            "run this inside a network namespace, never on the host"
        );
        let exec = crate::SystemExec::default();
        let ip = |args: &[&str]| exec.check(&ip_cmd(args)).unwrap().stdout_str().to_string();
        ip(&["link", "add", "br0", "type", "veth", "peer", "name", "far"]);
        ip(&["link", "set", "far", "up"]);
        ip(&["link", "set", "br0", "up"]);
        ip(&["addr", "add", "192.0.2.10/24", "dev", "br0"]);
        // What must survive everything: another manager's.
        ip(&[
            "neigh",
            "replace",
            "192.0.2.99",
            "lladdr",
            M2,
            "dev",
            "br0",
            "nud",
            "permanent",
        ]);

        let v6 = RoceSpec {
            address: "2001:db8::50".parse().unwrap(),
            subnet: "2001:db8::/64".parse().unwrap(),
            adopt: false,
            dcb: None,
        };
        let v6_peers = [RocePeer {
            node: "six".into(),
            address: "2001:db8::51".parse().unwrap(),
            mac: M1.into(),
        }];
        // Runs a plan, then checks that a second one finds nothing to do.
        let settle = |spec: &RoceSpec, peers: &[RocePeer], had: &Placed, adopt: bool| {
            let want = Some((spec, peers));
            let p = plan("br0", want, had, &observe(&exec, "br0").unwrap(), adopt);
            assert_eq!(apply(&exec, &p.actions).errors, Vec::<String>::new());
            let again = plan(
                "br0",
                want,
                &p.placed,
                &observe(&exec, "br0").unwrap(),
                false,
            );
            assert_eq!(cmds(&again), Vec::<String>::new());
            let r = again.report.unwrap();
            assert_eq!(r.state, RoceState::Ok, "{r:?}");
            assert!(r.peers.iter().all(|p| p.state == RoceState::Ok), "{r:?}");
            p.placed
        };
        let had = settle(
            &spec(),
            &[peer(51, M1), peer(52, M2)],
            &Placed::default(),
            false,
        );
        let had6 = settle(&v6, &v6_peers, &Placed::default(), false);
        // The lookup RDMA makes for a peer lands on the uplink's interface.
        let got = ip(&["route", "get", "192.0.2.51"]);
        assert!(got.contains("dev br0 src 192.0.2.50"), "{got}");

        // A peer's new MAC, and one that left.
        let had = settle(&spec(), &[peer(51, "02:00:00:00:00:aa")], &had, false);
        assert!(!ip(&["neigh", "show", "dev", "br0"]).contains("192.0.2.52"));

        // A link that goes down takes routes, entries and the IPv6 address.
        ip(&["link", "set", "br0", "down"]);
        ip(&["link", "set", "br0", "up"]);
        let had = settle(&spec(), &[peer(51, M1)], &had, false);
        let had6 = settle(&v6, &v6_peers, &had6, false);

        // Off: everything of netd's goes, and nothing else.
        for had in [&had, &had6] {
            let p = plan("br0", None, had, &observe(&exec, "br0").unwrap(), false);
            assert_eq!(apply(&exec, &p.actions).errors, Vec::<String>::new());
        }
        let left = observe(&exec, "br0").unwrap();
        assert!(!left.addrs.iter().any(|a| a.ours), "{left:?}");
        assert!(!left.routes.iter().any(|r| r.ours), "{left:?}");
        assert!(!left.neighs.iter().any(|n| n.ours), "{left:?}");
        assert!(left.addrs.iter().any(|a| a.ip.to_string() == "192.0.2.10"));

        // The stopgap: a netplan address and an entry set by hand, adopted.
        ip(&["addr", "add", "192.0.2.50/24", "dev", "br0"]);
        ip(&[
            "neigh",
            "replace",
            "192.0.2.51",
            "lladdr",
            M1,
            "dev",
            "br0",
            "nud",
            "permanent",
        ]);
        settle(&spec(), &[peer(51, M1)], &Placed::default(), true);
        let addrs = ip(&["-br", "addr", "show", "dev", "br0"]);
        assert!(
            addrs.contains("192.0.2.50/32") && !addrs.contains("192.0.2.50/24"),
            "{addrs}"
        );
    }
}
