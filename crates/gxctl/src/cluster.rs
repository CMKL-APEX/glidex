//! The cluster, its nodes and import plans (spec/14-clustering.md §5–§11) on
//! the generated `glidex.cluster.v1` clients, over the Connect protocol
//! (spec/18-grpc.md §9.1): `cluster …` and `node …`. Init, join and leave act
//! on the host gxctl is connected to (on an unclustered host: its local
//! socket). `cluster snapshot` (a binary download) stays on REST.

use crate::admin::positional;
use crate::client::{ApiClient, RpcTransport};
use crate::host::from_word;
use crate::tenancy::{err, rpc_err, usage};
use crate::vm::enum_word;
use crate::{flag_value, flag_values, format_unix_time, has_flag};
use buffa::{EnumValue, Enumeration};
use buffa_types::google::protobuf::Timestamp;
use colored::Colorize;
use glidex_api::proto::glidex::cluster::v1::*;
use hyper::Method;
use std::collections::BTreeMap;
use tabled::{Table, Tabled};
use zeroize::Zeroizing;

pub(crate) async fn rpc(client: &ApiClient) -> Result<ClusterServiceClient<RpcTransport>, String> {
    let t = client.rpc_transport().await.map_err(|e| e.message)?;
    Ok(ClusterServiceClient::new(t.clone(), t.config()))
}

pub(crate) async fn node_rpc(
    client: &ApiClient,
) -> Result<NodeServiceClient<RpcTransport>, String> {
    let t = client.rpc_transport().await.map_err(|e| e.message)?;
    Ok(NodeServiceClient::new(t.clone(), t.config()))
}

pub(crate) async fn import_rpc(
    client: &ApiClient,
) -> Result<ImportServiceClient<RpcTransport>, String> {
    let t = client.rpc_transport().await.map_err(|e| e.message)?;
    Ok(ImportServiceClient::new(t.clone(), t.config()))
}

/// A service client, or the error shown and the command returned.
macro_rules! svc {
    ($e:expr) => {
        match $e.await {
            Ok(s) => s,
            Err(e) => return err(e),
        }
    };
}

/// An answer, or the error shown and the command returned.
macro_rules! answer {
    ($e:expr) => {
        match $e.await {
            Ok(r) => r.into_owned(),
            Err(e) => return err(rpc_err(e)),
        }
    };
}

// ---- words --------------------------------------------------------------------

/// `server` / `agent`.
fn role_word(r: &EnumValue<NodeRole>) -> String {
    enum_word(r, "NODE_ROLE_")
}

/// The capitalized word gxctl prints for phases, readiness and Raft states
/// (`Active`, `True`, `Leader`).
fn title_word<E: Enumeration>(e: &EnumValue<E>, prefix: &str) -> String {
    let w = enum_word(e, prefix);
    let mut c = w.chars();
    match c.next() {
        Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
        None => String::new(),
    }
}

fn phase_word(p: &EnumValue<NodePhase>) -> String {
    title_word(p, "NODE_PHASE_")
}

fn ready_word(r: &EnumValue<glidex_api::proto::glidex::common::v1::ConditionStatus>) -> String {
    title_word(r, "CONDITION_STATUS_")
}

fn when(t: Option<&Timestamp>) -> String {
    t.map(|t| format_unix_time(t.seconds.max(0) as u64))
        .unwrap_or_else(|| "-".into())
}

fn num<T: std::fmt::Display>(n: Option<T>) -> String {
    n.map(|n| n.to_string()).unwrap_or_else(|| "-".into())
}

fn text(s: &Option<String>) -> &str {
    s.as_deref().unwrap_or("")
}

/// `--flag a=b`, repeatable, as a map.
fn pairs<M: FromIterator<(String, String)>>(args: &[&str], flag: &str) -> M {
    flag_values(args, flag)
        .into_iter()
        .filter_map(|v| v.split_once('='))
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// A proto message as its JSON.
fn json<T: serde::Serialize>(m: &T, pretty: bool) -> String {
    if pretty {
        serde_json::to_string_pretty(m).unwrap_or_default()
    } else {
        serde_json::to_string(m).unwrap_or_default()
    }
}

// ---- cluster ------------------------------------------------------------------

/// A token read from a 0600 file or stdin, never from argv.
fn read_token(args: &[&str]) -> Result<Zeroizing<String>, String> {
    use std::io::Read;
    let raw = match flag_value(args, "--token-file") {
        Some(p) => {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(p)
                .map_err(|e| format!("{p}: {e}"))?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                return Err(format!("{p} is readable by others; chmod 600 it"));
            }
            std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"))?
        }
        None => {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .map_err(|e| e.to_string())?;
            s
        }
    };
    let t = raw.trim().to_string();
    if t.is_empty() {
        return Err("no token given (pass --token-file <file> or pipe it on stdin)".into());
    }
    Ok(Zeroizing::new(t))
}

/// `--role server|agent` (default `default`).
fn role_flag(args: &[&str], default: &str) -> Result<NodeRole, String> {
    let word = flag_value(args, "--role").unwrap_or(default);
    from_word(word, "NODE_ROLE_")
        .ok_or_else(|| format!("unknown --role {word}: use server or agent"))
}

/// The body of `cluster join` (without `--import`).
fn join_request(args: &[&str], server: &str, token: &str) -> Result<JoinClusterRequest, String> {
    Ok(JoinClusterRequest {
        server: server.to_string(),
        token: token.to_string(),
        role: role_flag(args, "server")?.into(),
        advertise: flag_value(args, "--advertise").map(str::to_string),
        tunnel_ip: flag_value(args, "--tunnel-ip").map(str::to_string),
        name: flag_value(args, "--name").map(str::to_string),
        ..Default::default()
    })
}

/// The body of `cluster join --import`.
fn import_join_request(args: &[&str], server: &str, token: &str) -> ImportJoinRequest {
    ImportJoinRequest {
        server: server.to_string(),
        token: token.to_string(),
        advertise: flag_value(args, "--advertise").map(str::to_string),
        tunnel_ip: flag_value(args, "--tunnel-ip").map(str::to_string),
        name: flag_value(args, "--name").map(str::to_string),
        ..Default::default()
    }
}

/// The body of `cluster join-token [--role server|agent] [--ttl <hours>h] [--allow-import]`.
fn join_token_request(args: &[&str]) -> Result<CreateJoinTokenRequest, String> {
    Ok(CreateJoinTokenRequest {
        role: role_flag(args, "agent")?.into(),
        ttl_secs: flag_value(args, "--ttl").and_then(|t| {
            t.trim_end_matches('h')
                .parse::<u64>()
                .ok()
                .map(|h| h * 3600)
        }),
        allow_import: has_flag(args, "--allow-import"),
        ..Default::default()
    })
}

/// The `SLOW OPERATIONS` line (spec/34-operations.md D13): running
/// operations that need a look, when there are any.
fn slow_line(v: &GetClusterStatusResponse) -> Option<String> {
    let s = v.slow_operations.as_option().filter(|s| s.count > 0)?;
    let mut each: Vec<String> = s
        .operations
        .iter()
        .map(|o| {
            let tries = match o.attempts {
                0 => String::new(),
                1 => ", 1 try".into(),
                n => format!(", {n} tries"),
            };
            format!("{} {} {}: {}{tries}", o.id, o.kind, o.target, o.reason)
        })
        .collect();
    let more = (s.count as usize).saturating_sub(s.operations.len());
    if more > 0 {
        each.push(format!("{more} more"));
    }
    Some(format!(
        "  {} SLOW OPERATIONS {} ({}) — gxctl op get <id>",
        "!".yellow(),
        s.count,
        each.join("; ")
    ))
}

/// What `cluster status` prints.
fn status_lines(v: &GetClusterStatusResponse) -> Vec<String> {
    if v.clustered != Some(true) {
        let mut out = vec!["This host is standalone (not in a cluster).".to_string()];
        out.extend(slow_line(v));
        return out;
    }
    let name = text(&v.name);
    let mut out = vec![format!(
        "Cluster {}  node {} ({}, {})",
        text(&v.cluster_id),
        name,
        role_word(&v.role),
        text(&v.advertise)
    )];
    if let Some(r) = v.raft.as_option() {
        out.push(format!(
            "  Raft: {} term {}  leader: {}  applied {}  last log {}",
            title_word(&r.state, "RAFT_STATE_"),
            r.term,
            match r.leader.as_option() {
                None => "none".into(),
                Some(l) => format!("{} ({})", text(&l.name), text(&l.address)),
            },
            num(r.last_applied),
            num(r.last_log_index)
        ));
        if let Some(t) = r.stalled_since.as_option() {
            let waiting = r
                .last_log_index
                .unwrap_or(0)
                .saturating_sub(r.last_applied.unwrap_or(0));
            out.push(format!(
                "  {} STALLED since {}: nothing applied, {waiting} entries wait",
                "!".yellow(),
                when(Some(t))
            ));
        }
        for (kind, members) in [("voter", &r.voters), ("learner", &r.learners)] {
            for m in members {
                out.push(format!(
                    "    {kind:<8} {}  {}",
                    text(&m.name),
                    text(&m.address)
                ));
            }
        }
    }
    out.extend(slow_line(v));
    for n in &v.nodes {
        out.push(format!(
            "  node {:<16} {:<7} {:<10} {}  v{} level {}",
            n.name,
            role_word(&n.role),
            phase_word(&n.phase),
            text(&n.advertise),
            text(&n.version),
            num(n.feature_level)
        ));
    }
    out.push(format!("  Feature level: {}", num(v.feature_level)));
    if let Some(ca) = v.ca.as_option() {
        out.push(format!(
            "  CA rotation: signing {}…, {} old CA(s) still trusted",
            ca.signing.chars().take(12).collect::<String>(),
            ca.retiring.len()
        ));
    }
    let gaps: Vec<&PortCheck> = v
        .ports
        .iter()
        .filter(|p| p.reachable == Some(false))
        .collect();
    for p in &gaps {
        out.push(format!(
            "  {} port {}/{} on {} is not reachable from {}",
            "!".yellow(),
            p.port,
            p.proto,
            p.node,
            name
        ));
    }
    // `status` always asks for the port check.
    if gaps.is_empty() {
        out.push("  Ports: every checked port answers".into());
    }
    out
}

pub async fn cluster(client: &ApiClient, args: &[&str]) {
    match args.first().copied() {
        Some("init") => {
            if !has_flag(args, "--force") {
                return usage(
                    "Usage: cluster init [--advertise <ip:port>] [--tunnel-ip <ip>] --force\n  Turns this host into a cluster of one and re-keys its records. It keeps a backup but can't be undone.",
                );
            }
            let req = InitClusterRequest {
                advertise: flag_value(args, "--advertise").map(str::to_string),
                tunnel_ip: flag_value(args, "--tunnel-ip").map(str::to_string),
                force: true,
                ..Default::default()
            };
            let v = answer!(svc!(rpc(client)).init_cluster(req));
            println!(
                "{} cluster {} (this node: {})",
                "Created".green(),
                v.cluster_id,
                v.node_id
            );
            println!("  Backup:      {}", v.backup);
            println!("  CA SHA-256:  {}", v.ca_fingerprint);
        }
        Some("join") => {
            let Some(server) = flag_value(args, "--server") else {
                return usage(
                    "Usage: cluster join --server <ip:8842> [--role server|agent] [--advertise <ip:port>] [--name <name>] [--token-file <file>]\n  The token is read from the file or stdin, never from the command line.",
                );
            };
            let token = match read_token(args) {
                Ok(t) => t,
                Err(e) => return err(e),
            };
            if has_flag(args, "--import") {
                let req = import_join_request(args, server, &token);
                let v = answer!(svc!(rpc(client)).import_join(req));
                println!("{} {}", "Waiting:".green(), v.message);
                return;
            }
            let req = match join_request(args, server, &token) {
                Ok(r) => r,
                Err(e) => return err(e),
            };
            let v = answer!(svc!(rpc(client)).join_cluster(req));
            println!(
                "{} cluster {} as node {}",
                "Joined".green(),
                v.cluster_id,
                v.node_id
            );
        }
        Some("join-token") => {
            let req = match join_token_request(args) {
                Ok(r) => r,
                Err(e) => return err(e),
            };
            let v = answer!(svc!(rpc(client)).create_join_token(req));
            println!("{}", v.token);
            eprintln!(
                "Shown once. Valid {} s; for a {} node. Servers: {}",
                v.ttl_secs,
                role_word(&v.role),
                v.servers.join(", ")
            );
        }
        Some("ovn") => cluster_ovn(client, &args[1..]).await,
        Some("images") => cluster_images(client, &args[1..]).await,
        Some("status") | None => {
            let v = answer!(
                svc!(rpc(client)).get_cluster_status(GetClusterStatusRequest {
                    ports: true,
                    ..Default::default()
                })
            );
            for l in status_lines(&v) {
                println!("{}", l);
            }
        }
        Some("promote") => {
            let nodes: Vec<&str> = positional(&args[1..], &[]);
            if nodes.is_empty() {
                return usage("Usage: cluster promote <node>… [--force]");
            }
            let req = PromoteNodesRequest {
                nodes: nodes.iter().map(|n| n.to_string()).collect(),
                force: has_flag(args, "--force"),
                ..Default::default()
            };
            let v = answer!(svc!(rpc(client)).promote_nodes(req));
            println!("{} {} voters", "OK".green(), v.voters);
        }
        Some("transfer-leader") => {
            let nodes: Vec<&str> = positional(&args[1..], &[]);
            if nodes.len() > 1 {
                return usage("Usage: cluster transfer-leader [<node>]");
            }
            let req = TransferLeaderRequest {
                node: nodes.first().map(|n| n.to_string()).unwrap_or_default(),
                ..Default::default()
            };
            println!("Moving leadership; writes wait until it has moved (several seconds)…");
            let v = answer!(svc!(rpc(client)).transfer_leader(req));
            println!("{} {} leads now (was {})", "OK".green(), v.to, v.from);
        }
        Some("rejoin") => {
            let Some(server) = flag_value(args, "--server") else {
                return usage(
                    "Usage: cluster rejoin --server <ip:8842> [--node-id <id>] [--advertise <ip:port>] [--token-file <file>]\n  Comes back as the same node. The token is from `gxctl node rejoin-token` and is read from the file or stdin.",
                );
            };
            let token = match read_token(args) {
                Ok(t) => t,
                Err(e) => return err(e),
            };
            let req = RejoinClusterRequest {
                server: server.to_string(),
                token: token.to_string(),
                node_id: flag_value(args, "--node-id").map(str::to_string),
                advertise: flag_value(args, "--advertise").map(str::to_string),
                tunnel_ip: flag_value(args, "--tunnel-ip").map(str::to_string),
                ..Default::default()
            };
            let v = answer!(svc!(rpc(client)).rejoin_cluster(req));
            println!(
                "{} node {} (Raft state {})",
                "Rejoined".green(),
                v.node_id,
                if v.raft_fresh == Some(true) {
                    "started afresh"
                } else {
                    "kept"
                }
            );
        }
        Some("dissolve") => {
            if !has_flag(args, "--force") {
                return usage(
                    "Usage: cluster dissolve --force\n  The last node ends the cluster and becomes a standalone host with everything it held. Other nodes must have left. A final snapshot is kept.",
                );
            }
            let v = answer!(svc!(rpc(client)).dissolve_cluster(DissolveClusterRequest {
                force: true,
                ..Default::default()
            }));
            println!(
                "{} {} VM(s), {} disk(s) kept; snapshot {}. Restart the control plane to continue standalone.",
                "Dissolved:".green(),
                v.vms,
                v.disks,
                v.snapshot
            );
        }
        Some("leave") => {
            let v = answer!(svc!(rpc(client)).leave_cluster(LeaveClusterRequest::default()));
            println!("{} {}: {}", "Left".green(), v.left, v.restart);
        }
        Some("rotate-ca") => {
            let req = RotateCaRequest {
                grace_secs: flag_value(args, "--grace").and_then(|g| g.parse::<u64>().ok()),
                ..Default::default()
            };
            let v = answer!(svc!(rpc(client)).rotate_ca(req));
            match v.operation.as_option().cloned() {
                // Followed (spec/34-operations.md D37): a line per change,
                // then how it ended. It can't be cancelled (D38): Ctrl-C
                // stops following, not the rotation.
                Some(o) => {
                    println!("{}", rotate_start_line(&v, &o));
                    if !has_flag(args, "--no-wait") {
                        follow_rotation(client, &o.id).await;
                    }
                }
                // A server without OP4's operations: as before.
                None => println!(
                    "{} new CA {}; {} old CA(s) retire when every node renewed (or at {})",
                    "Rotating".green(),
                    v.signing_ca,
                    v.retiring,
                    when(v.retire_at.as_option())
                ),
            }
        }
        // A new key for the connector secrets' data keys (spec/19-tenancy.md §13).
        Some("rotate-secrets-key") => {
            let v =
                answer!(svc!(rpc(client)).rotate_secrets_key(RotateSecretsKeyRequest::default()));
            println!(
                "{} secrets key {} on {} server(s); {} data key(s) re-wrapped",
                "Rotated:".green(),
                v.kek_id,
                v.servers,
                v.rewrapped
            );
        }
        Some("snapshot") => {
            let Some(file) = args.get(1) else {
                return usage("Usage: cluster snapshot <file>");
            };
            match client
                .request_bytes(Method::GET, "/cluster/snapshot", None)
                .await
            {
                Ok(r) => {
                    use std::io::Write;
                    use std::os::unix::fs::OpenOptionsExt;
                    match std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(file)
                        .and_then(|mut f| f.write_all(&r.body))
                    {
                        Ok(()) => println!(
                            "{} {} ({} bytes, 0600: it holds credential and token hashes; store it like the database)",
                            "Wrote".green(),
                            file,
                            r.body.len()
                        ),
                        Err(e) => err(format!("{file}: {e}")),
                    }
                }
                Err(e) => err(e.message),
            }
        }
        Some(other) => usage(&format!(
            "Unknown cluster command '{other}'. Try: init, join, join-token, status, promote, transfer-leader, snapshot, rotate-ca, rotate-secrets-key, rejoin, leave, dissolve"
        )),
    }
}

// ---- nodes --------------------------------------------------------------------

/// A `nodes` row.
#[derive(Debug, Tabled, PartialEq)]
pub(crate) struct NodeRow {
    id: String,
    name: String,
    role: String,
    phase: String,
    ready: String,
    cpus: u32,
    memory_mib: u64,
}

impl From<&Node> for NodeRow {
    fn from(n: &Node) -> Self {
        let meta = n.meta.as_option().cloned().unwrap_or_default();
        let spec = n.spec.as_option().cloned().unwrap_or_default();
        let status = n.status.as_option().cloned().unwrap_or_default();
        let cap = status.capacity.as_option().cloned().unwrap_or_default();
        NodeRow {
            id: meta.id,
            name: spec.name,
            role: role_word(&spec.role),
            phase: phase_word(&status.phase),
            ready: ready_word(&status.ready),
            cpus: cap.cpus,
            memory_mib: cap.memory_mib,
        }
    }
}

pub(crate) async fn list_nodes(client: &ApiClient) -> Result<Vec<Node>, String> {
    node_rpc(client)
        .await?
        .list_nodes(ListNodesRequest::default())
        .await
        .map(|r| r.into_owned().nodes)
        .map_err(rpc_err)
}

/// The id of the node `key` (an id or a name) names.
fn find_node(nodes: &[Node], key: &str) -> Option<String> {
    nodes
        .iter()
        .filter_map(|n| n.meta.as_option().map(|m| (m, n.spec.as_option())))
        .find(|(m, s)| m.id == key || s.is_some_and(|s| s.name == key))
        .map(|(m, _)| m.id.clone())
}

// ---- OVN: a node's br-int and physical networks, the shared edge ----------

const NODE_OVN_USAGE: &str = "Usage: node ovn <node> [--map PHYSNET=BRIDGE]... [--unmap PHYSNET]... [--br-int auto|system|netdev]";

/// A node's own mappings after `--map` and `--unmap` (the others stay);
/// `None` when neither is given.
fn next_mappings<'a>(
    own: impl IntoIterator<Item = (&'a String, &'a String)>,
    args: &[&str],
) -> Result<Option<BTreeMap<String, String>>, String> {
    let maps = flag_values(args, "--map");
    let unmaps = flag_values(args, "--unmap");
    if maps.is_empty() && unmaps.is_empty() {
        return Ok(None);
    }
    let mut next: BTreeMap<String, String> = own
        .into_iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for p in unmaps {
        if next.remove(p).is_none() {
            return Err(format!(
                "--unmap {p}: the node has no mapping of its own for {p}"
            ));
        }
    }
    for m in maps {
        let Some((p, b)) = m
            .split_once('=')
            .filter(|(p, b)| !p.is_empty() && !b.is_empty())
        else {
            return Err(format!(
                "--map {m}: use PHYSNET=BRIDGE, e.g. uplink=gxbr-up"
            ));
        };
        next.insert(p.to_string(), b.to_string());
    }
    Ok(Some(next))
}

/// `a=x, b=y`, sorted; `-` for none.
fn mapping_words<'a>(m: impl IntoIterator<Item = (&'a String, &'a String)>) -> String {
    let sorted: BTreeMap<&String, &String> = m.into_iter().collect();
    if sorted.is_empty() {
        return "-".into();
    }
    sorted
        .iter()
        .map(|(p, b)| format!("{p}={b}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What `node ovn` prints: the br-int setting and what runs, the node's
/// own mappings and all it maps (its file's included).
fn node_ovn_lines(
    name: &str,
    setting: &EnumValue<BrIntDatapath>,
    current: Option<&str>,
    own: &str,
    all: &str,
) -> Vec<String> {
    let setting = match enum_word(setting, "BR_INT_DATAPATH_") {
        w if w.is_empty() || w == "unspecified" => "auto".to_string(),
        w => w,
    };
    vec![
        format!("{}", name.cyan()),
        format!(
            "  br-int datapath: {setting} (runs {})",
            current.unwrap_or("?")
        ),
        format!("  own mappings:    {own}"),
        format!("  maps (all):      {all}"),
    ]
}

/// `node ovn <node> [--map P=B]… [--unmap P]… [--br-int …]`: show a node's
/// OVN settings, or change only those named.
async fn node_ovn(client: &ApiClient, args: &[&str]) {
    let Some(key) = positional(args, &["--map", "--unmap", "--br-int"])
        .first()
        .copied()
    else {
        return usage(NODE_OVN_USAGE);
    };
    let nodes = match list_nodes(client).await {
        Ok(n) => n,
        Err(e) => return err(e),
    };
    let Some(node) = nodes.iter().find(|n| {
        n.meta.as_option().is_some_and(|m| m.id == key)
            || n.spec.as_option().is_some_and(|s| s.name == key)
    }) else {
        return err(format!("no node {key}"));
    };
    let id = node
        .meta
        .as_option()
        .map(|m| m.id.clone())
        .unwrap_or_default();
    let spec = node.spec.as_option().cloned().unwrap_or_default();
    let name = if spec.name.is_empty() {
        id.clone()
    } else {
        spec.name.clone()
    };
    let mappings = match next_mappings(&spec.bridge_mappings, args) {
        Ok(m) => m,
        Err(e) => return err(e),
    };
    let br_int = match flag_value(args, "--br-int") {
        None => None,
        Some(w) => match from_word::<BrIntDatapath>(w, "BR_INT_DATAPATH_") {
            Some(d) => Some(d),
            None => return err(format!("unknown --br-int {w}: use auto, system or netdev")),
        },
    };
    if mappings.is_none() && br_int.is_none() {
        let features = node
            .status
            .as_option()
            .and_then(|s| s.features.as_option())
            .cloned()
            .unwrap_or_default();
        for l in node_ovn_lines(
            &name,
            &spec.br_int_datapath,
            features.br_int_datapath.as_deref(),
            &mapping_words(&spec.bridge_mappings),
            &mapping_words(&features.physnets),
        ) {
            println!("{l}");
        }
        return;
    }
    let s = svc!(node_rpc(client));
    let set = mappings.is_some();
    let r = answer!(s.configure_node_ovn(ConfigureNodeOvnRequest {
        id,
        br_int_datapath: br_int.map(Into::into).unwrap_or_default(),
        bridge_mappings: mappings.unwrap_or_default().into_iter().collect(),
        set_bridge_mappings: set,
        ..Default::default()
    }));
    println!(
        "{} the node applies it within half a minute",
        "Saved:".green()
    );
    for l in node_ovn_lines(
        &name,
        &r.br_int_datapath,
        r.current.as_deref(),
        &mapping_words(&r.bridge_mappings),
        &mapping_words(&r.physnets),
    ) {
        println!("{l}");
    }
}

const CLUSTER_OVN_USAGE: &str = "Usage: cluster ovn | cluster ovn on|off | cluster ovn edge [--gateway-nodes N1,N2,...] [--physnet P] [--external-cidr CIDR] [--gateway IP] [--external-ip IP] [--external-pool CIDR | --no-external-pool] | cluster ovn edge --clear";

/// What `cluster ovn` prints.
fn ovn_settings_lines(v: &GetOvnSettingsResponse) -> Vec<String> {
    let source = enum_word(&v.source, "OVN_SETTINGS_SOURCE_");
    let Some(s) = v.settings.as_option() else {
        return vec![format!(
            "OVN: {}",
            if v.enabled == Some(true) { "on" } else { "off" }
        )];
    };
    let mut out = vec![format!(
        "OVN: {} (settings from {})",
        if s.enabled {
            "on".green().to_string()
        } else {
            "off".to_string()
        },
        if source == "file" {
            "a server's control-plane.json"
        } else {
            "the cluster"
        }
    )];
    if let Some(m) = s.underlay_mtu {
        out.push(format!("  underlay MTU:  {m}"));
    }
    if !s.dns_servers.is_empty() {
        out.push(format!("  DNS servers:   {}", s.dns_servers.join(", ")));
    }
    match s.edge.as_option() {
        None => out.push("  shared edge:   none".into()),
        Some(e) => {
            out.push("  shared edge:".into());
            out.push(format!("    physical network: {}", e.physnet));
            out.push(format!("    external network: {}", e.external_cidr));
            out.push(format!("    gateway:          {}", e.gateway));
            out.push(format!("    edge address:     {}", e.external_ip));
            if let Some(p) = &e.external_pool {
                out.push(format!("    VPC router pool:  {p}"));
            }
            out.push(format!(
                "    gateway nodes:    {} (by priority)",
                e.gateway_nodes.join(", ")
            ));
        }
    }
    out
}

/// The settings as they are now, to put back with one thing changed (the
/// PUT replaces all of them).
fn kept(now: &OvnSettings) -> PutOvnSettingsRequest {
    PutOvnSettingsRequest {
        enabled: now.enabled,
        underlay_mtu: now.underlay_mtu,
        nat_supernet: now.nat_supernet.clone(),
        edge: now.edge.clone(),
        snat_ct_zones: now.snat_ct_zones.clone(),
        dns_servers: now.dns_servers.clone(),
        ..Default::default()
    }
}

/// The settings `cluster ovn edge …` puts: what is there now, with only
/// the fields given changed, or with no shared edge for `--clear`.
fn edge_request(now: &OvnSettings, args: &[&str]) -> Result<PutOvnSettingsRequest, String> {
    if has_flag(args, "--clear") {
        if args.len() > 1 {
            return Err("--clear takes no other flags".into());
        }
        if now.edge.as_option().is_none() {
            return Err("there is no shared edge to clear".into());
        }
        return Ok(PutOvnSettingsRequest {
            edge: Default::default(),
            ..kept(now)
        });
    }
    let mut e = now.edge.as_option().cloned().unwrap_or_default();
    let mut changed = false;
    let mut set = |flag: &str, field: &mut String| {
        if let Some(v) = flag_value(args, flag) {
            *field = v.to_string();
            changed = true;
        }
    };
    set("--physnet", &mut e.physnet);
    set("--external-cidr", &mut e.external_cidr);
    set("--gateway", &mut e.gateway);
    set("--external-ip", &mut e.external_ip);
    if let Some(p) = flag_value(args, "--external-pool") {
        e.external_pool = Some(p.to_string());
        changed = true;
    }
    if has_flag(args, "--no-external-pool") {
        e.external_pool = None;
        changed = true;
    }
    if let Some(g) = flag_value(args, "--gateway-nodes") {
        e.gateway_nodes = g
            .split(',')
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(String::from)
            .collect();
        changed = true;
    }
    if !changed {
        return Err(CLUSTER_OVN_USAGE.into());
    }
    Ok(PutOvnSettingsRequest {
        edge: e.into(),
        ..kept(now)
    })
}

/// The settings `cluster ovn on|off` puts: everything else kept.
fn switch_request(now: &OvnSettings, on: bool) -> Result<PutOvnSettingsRequest, String> {
    if now.enabled == on {
        return Err(format!("OVN is already {}", if on { "on" } else { "off" }));
    }
    Ok(PutOvnSettingsRequest {
        enabled: on,
        ..kept(now)
    })
}

/// `cluster ovn` / `cluster ovn on|off` / `cluster ovn edge …`: show the
/// OVN settings, or turn OVN on or off, or change or clear the shared edge,
/// and keep everything else (the PUT replaces all of the settings, so they
/// are read first).
async fn cluster_ovn(client: &ApiClient, args: &[&str]) {
    let s = svc!(rpc(client));
    let now = answer!(s.get_ovn_settings(GetOvnSettingsRequest::default()));
    match args.first().copied() {
        None | Some("show") => {
            for l in ovn_settings_lines(&now) {
                println!("{l}");
            }
        }
        Some(word @ ("edge" | "on" | "off")) => {
            let current = now.settings.as_option().cloned().unwrap_or_default();
            let req = match word {
                "edge" => edge_request(&current, &args[1..]),
                _ if args.len() > 1 => Err(CLUSTER_OVN_USAGE.into()),
                w => switch_request(&current, w == "on"),
            };
            let req = match req {
                Ok(r) => r,
                Err(e) => return usage(&e),
            };
            if enum_word(&now.source, "OVN_SETTINGS_SOURCE_") == "file" {
                println!(
                    "{} the settings came from a server's control-plane.json; saving keeps them in the cluster from now on",
                    "Note:".dimmed()
                );
            }
            let r = answer!(s.put_ovn_settings(req));
            println!("{}", "Saved.".green());
            let view = GetOvnSettingsResponse {
                enabled: r.enabled,
                source: r.source,
                settings: r.settings,
                ..Default::default()
            };
            for l in ovn_settings_lines(&view) {
                println!("{l}");
            }
        }
        Some(_) => usage(CLUSTER_OVN_USAGE),
    }
}

const CLUSTER_IMAGES_USAGE: &str =
    "Usage: cluster images [--home <datastore> | --no-home] [--cache-idle-days N]";

/// What `cluster images` prints.
fn image_settings_lines(s: &ImageSettings) -> Vec<String> {
    let home = if s.home.is_empty() {
        "none: copies are filled from other nodes".to_string()
    } else if s.home_name.is_empty() || s.home_name == s.home {
        s.home.clone()
    } else {
        format!("{} ({})", s.home_name, s.home)
    };
    let mut out = vec![
        format!("Images' home: {home}"),
        format!(
            "Idle node copies go after: {} day{} (while the image is kept elsewhere)",
            s.cache_idle_days,
            if s.cache_idle_days == 1 { "" } else { "s" }
        ),
    ];
    if let Some(t) = s.updated_at.as_option() {
        out.push(format!(
            "  set by {} at {}",
            s.updated_by,
            format_unix_time(t.seconds.max(0) as u64)
        ));
    }
    out
}

/// The request `cluster images` makes, if it changes anything, and
/// whether it keeps the current home (only `--cache-idle-days` given: a
/// `PUT` names the home, so the current one is sent again).
fn image_settings_request(
    args: &[&str],
) -> Result<Option<(PutImageSettingsRequest, bool)>, String> {
    let days = match flag_value(args, "--cache-idle-days") {
        Some(d) => Some(
            d.trim()
                .parse::<u32>()
                .ok()
                .filter(|d| *d >= 1)
                .ok_or_else(|| {
                    format!(
                        "--cache-idle-days: a number of days, 1 or more\n{CLUSTER_IMAGES_USAGE}"
                    )
                })?,
        ),
        None if has_flag(args, "--cache-idle-days") => return Err(CLUSTER_IMAGES_USAGE.into()),
        None => None,
    };
    let req = |home: &str| PutImageSettingsRequest {
        home: home.to_string(),
        cache_idle_days: days,
        ..Default::default()
    };
    match (flag_value(args, "--home"), has_flag(args, "--no-home")) {
        (Some(_), true) => Err(CLUSTER_IMAGES_USAGE.into()),
        (Some(h), false) if !h.trim().is_empty() => Ok(Some((req(h.trim()), false))),
        (Some(_), false) => Err(CLUSTER_IMAGES_USAGE.into()),
        (None, true) => Ok(Some((req(""), false))),
        (None, false) if days.is_some() => Ok(Some((req(""), true))),
        (None, false) if args.is_empty() || args == ["show"] => Ok(None),
        (None, false) => Err(CLUSTER_IMAGES_USAGE.into()),
    }
}

/// `cluster images`: show or set the images' home
/// (spec/36-image-service.md I6).
async fn cluster_images(client: &ApiClient, args: &[&str]) {
    let s = svc!(rpc(client));
    let req = match image_settings_request(args) {
        Ok(r) => r,
        Err(e) => return usage(&e),
    };
    let now = match req {
        None => answer!(s.get_image_settings(GetImageSettingsRequest::default())).settings,
        Some((mut req, keep_home)) => {
            if keep_home {
                let cur =
                    answer!(s.get_image_settings(GetImageSettingsRequest::default())).settings;
                req.home = cur.as_option().map(|c| c.home.clone()).unwrap_or_default();
            }
            let r = answer!(s.put_image_settings(req));
            println!("{}", "Saved.".green());
            r.settings
        }
    };
    for l in image_settings_lines(now.as_option().unwrap_or(&ImageSettings::default())) {
        println!("{l}");
    }
}

/// What `node drain|undrain` prints.
fn drain_lines(node: &str, phase: &EnumValue<NodePhase>, r: Option<&NodeContents>) -> [String; 2] {
    let r = r.cloned().unwrap_or_default();
    [
        format!("{} {} is now {}", "OK".green(), node, phase_word(phase)),
        format!(
            "  still on it: {} VMs, {} disks, {} networks",
            r.vms.len(),
            r.disks.len(),
            r.networks.len()
        ),
    ]
}

/// The membership operations of `node remove|forget|purge|rejoin-token|detach <node> …`.
#[derive(Debug, PartialEq)]
enum MemberOp {
    Remove(RemoveNodeRequest),
    Forget(ForgetNodeRequest),
    Purge(PurgeNodeRequest),
    RejoinToken(CreateRejoinTokenRequest),
    /// The request, and whether to follow its operation (no `--no-wait`).
    Detach(DetachNodeRequest, bool),
    AbortDetach(AbortDetachRequest),
    ForgetDeparted(ForgetDepartedRequest),
}

/// The request of `node <op> <node> [flags]`; flags an operation doesn't
/// take are ignored. The node's name goes as it is: the server resolves
/// names too.
fn member_op(op: &str, id: &str, rest: &[&str]) -> Option<MemberOp> {
    let id = id.to_string();
    Some(match op {
        "remove" => MemberOp::Remove(RemoveNodeRequest {
            id,
            force: has_flag(rest, "--force"),
            ..Default::default()
        }),
        "forget" => MemberOp::Forget(ForgetNodeRequest {
            id,
            fenced: has_flag(rest, "--fenced"),
            force: has_flag(rest, "--force"),
            ..Default::default()
        }),
        "purge" => MemberOp::Purge(PurgeNodeRequest {
            id,
            ..Default::default()
        }),
        "rejoin-token" => MemberOp::RejoinToken(CreateRejoinTokenRequest {
            id,
            raft_intact: Some(!has_flag(rest, "--raft-lost")),
            ..Default::default()
        }),
        "detach" if has_flag(rest, "--abort") => MemberOp::AbortDetach(AbortDetachRequest {
            id,
            ..Default::default()
        }),
        "detach" if has_flag(rest, "--departed") => {
            MemberOp::ForgetDeparted(ForgetDepartedRequest {
                id,
                ..Default::default()
            })
        }
        "detach" => MemberOp::Detach(
            DetachNodeRequest {
                id,
                map_networks: pairs(rest, "--map-network"),
                with_access: has_flag(rest, "--with-access"),
                timeout_secs: flag_value(rest, "--timeout").and_then(|t| t.parse::<u64>().ok()),
                ..Default::default()
            },
            !has_flag(rest, "--no-wait"),
        ),
        _ => return None,
    })
}

/// Run a membership operation: `OK <the answer as JSON>`, or the rejoin
/// token on stdout with its note on stderr.
async fn run_member_op(client: &ApiClient, op: MemberOp) {
    let s = svc!(node_rpc(client));
    let out = match op {
        MemberOp::Remove(r) => json(&answer!(s.remove_node(r)), false),
        MemberOp::Forget(r) => json(&answer!(s.forget_node(r)), false),
        MemberOp::Purge(r) => json(&answer!(s.purge_node(r)), false),
        MemberOp::Detach(r, wait) => {
            let v = answer!(s.detach_node(r));
            match v.operation.as_option().cloned() {
                // Followed (spec/34-operations.md D36): what freezes, then a
                // line per change, then how it ended.
                Some(o) if wait => {
                    println!("{}", detach_start_line(&v, &o.id));
                    return follow_detach(client, &v.node, &o.id).await;
                }
                Some(o) => {
                    println!("{}", detach_start_line(&v, &o.id));
                    return;
                }
                // A server without OP4's operations: the answer, as before.
                None => json(&v, false),
            }
        }
        MemberOp::AbortDetach(r) => {
            let v = answer!(s.abort_detach(r));
            if let Some(o) = v.operation.as_option() {
                println!(
                    "{} the detach of {} (plan {}; operation {}, {})",
                    "Aborted:".yellow(),
                    v.node,
                    v.aborted,
                    o.id,
                    crate::op::state(o)
                );
                return;
            }
            json(&v, false)
        }
        MemberOp::ForgetDeparted(r) => json(&answer!(s.forget_departed(r)), false),
        MemberOp::RejoinToken(r) => {
            let v = answer!(s.create_rejoin_token(r));
            println!("{}", v.token);
            eprintln!(
                "Shown once, for node {} ({}). On the host, as root: glidex-install --rejoin <server:8842>, token on stdin.{}",
                v.node,
                v.node_id,
                if v.raft_intact == Some(false) {
                    " Its Raft state will be started afresh."
                } else {
                    ""
                }
            );
            return;
        }
    };
    println!("{} {}", "OK".green(), out);
}

/// What a CA rotation's start prints: the new CA, when the old ones retire
/// at the latest, and the operation that follows it, new or the running one
/// (which follows this new CA from now on, O19).
fn rotate_start_line(
    v: &RotateCaResponse,
    o: &glidex_api::proto::glidex::operation::v1::Operation,
) -> String {
    let fp = v.signing_ca.get(..12).unwrap_or(&v.signing_ca);
    format!(
        "{} new CA {fp}; {} old CA(s) retire when every node renewed, or at {} (operation {}; watch it with 'op watch {}')",
        "Rotating:".cyan(),
        v.retiring,
        when(v.retire_at.as_option()),
        o.id,
        o.id
    )
}

/// Follows a CA rotation through its `rotate-ca` operation
/// (`WatchOperation`) to its end; anything but done fails the command.
async fn follow_rotation(client: &ApiClient, op: &str) {
    let Some(o) = crate::op::follow(client, op, |o| format!("  {}", o.message)).await else {
        return;
    };
    println!("{}", rotate_end_line(&o));
    if crate::op::state(&o) != "done" {
        crate::tenancy::set_failed();
    }
}

/// What a CA rotation's end prints.
fn rotate_end_line(o: &glidex_api::proto::glidex::operation::v1::Operation) -> String {
    match crate::op::state(o).as_str() {
        "done" => format!("{} {}", "Rotated:".green(), o.message),
        _ => format!("{} the CA rotation: {}", "Error:".red(), o.message),
    }
}

/// What a detach's start prints: the node frozen, what its bundle holds,
/// the deadline, and the operation that follows it.
fn detach_start_line(v: &DetachNodeResponse, op: &str) -> String {
    let deadline = v
        .deadline
        .as_option()
        .map(|t| format_unix_time(t.seconds as u64))
        .unwrap_or_else(|| "-".into());
    format!(
        "{} {}: frozen with {} VM(s), {} disk(s) and {} image(s), until {} (plan {}; operation {}; watch it with 'op watch {}')",
        "Detaching:".cyan(),
        v.node,
        v.vms,
        v.disks,
        v.images,
        deadline,
        v.plan,
        op,
        op
    )
}

/// Follows a detach through its `detach` operation (`WatchOperation`), to
/// its end: done prints what left; cancelled or failed fail the command.
/// Ctrl-C stops following, not the detach.
async fn follow_detach(client: &ApiClient, node: &str, op: &str) {
    let Some(o) = crate::op::follow(client, op, |o| format!("  {}", o.message)).await else {
        return;
    };
    println!("{}", detach_end_line(node, &o));
    if crate::op::state(&o) != "done" {
        crate::tenancy::set_failed();
    }
}

/// What a detach's end prints.
fn detach_end_line(node: &str, o: &glidex_api::proto::glidex::operation::v1::Operation) -> String {
    match crate::op::state(o).as_str() {
        "done" => format!("{} {}", "Detached:".green(), o.message),
        "cancelled" => format!(
            "{} the detach of {node}: {}",
            "Cancelled:".yellow(),
            o.message
        ),
        _ => format!(
            "{} the detach of {node} failed: {}",
            "Error:".red(),
            o.message
        ),
    }
}

const EVACUATE_USAGE: &str = "Usage: node evacuate <node> [--no-wait] | node evacuate <node> --cancel\n  Drains the node and moves its running VMs off it, one live migration at a time. A VM that can't move is left running and listed, never stopped.";

/// `node evacuate <node> [--no-wait] [--cancel]` (spec/34-operations.md
/// O15): starts the node's `evacuate` operation and follows it to its end,
/// then lists each VM's outcome; `--cancel` cancels the running one.
async fn evacuate(client: &ApiClient, args: &[&str]) {
    let Some(key) = args.first().filter(|a| !a.starts_with("--")) else {
        return usage(EVACUATE_USAGE);
    };
    let nodes = match list_nodes(client).await {
        Ok(n) => n,
        Err(e) => return err(e),
    };
    let Some(id) = find_node(&nodes, key) else {
        return err(format!("no node {key}"));
    };
    if has_flag(args, "--cancel") {
        let op = match crate::op::running_on(client, "evacuate", &format!("node:{id}")).await {
            Ok(Some(op)) => op,
            Ok(None) => return err(format!("no evacuation of {key} is running")),
            Err(e) => return err(e),
        };
        match crate::op::cancel(client, &op).await {
            Ok(o) => println!(
                "{} the evacuation of {key}: its running migration stops, unless the VM has moved already (operation {}; watch it with 'op watch {}')",
                "Cancelling:".yellow(),
                o.id,
                o.id
            ),
            Err(e) => err(e),
        }
        return;
    }
    let s = svc!(node_rpc(client));
    let v = answer!(s.evacuate_node(EvacuateNodeRequest {
        id,
        ..Default::default()
    }));
    let Some(op) = v.operation.as_option().cloned() else {
        return err("the server answered no operation");
    };
    println!("{}", evacuate_start_line(&v, &op.id));
    if has_flag(args, "--no-wait") {
        return;
    }
    let Some(o) = crate::op::follow(client, &op.id, |o| format!("  {}", o.message)).await else {
        return;
    };
    if let Ok(children) = crate::op::children(client, &o.id).await {
        for c in &children {
            println!("{}", child_line(c));
        }
    }
    println!("{}", evacuate_end_line(&v.node, &o));
    if crate::op::state(&o) != "done" {
        crate::tenancy::set_failed();
    }
}

/// What an evacuation's start prints.
fn evacuate_start_line(v: &EvacuateNodeResponse, op: &str) -> String {
    let n = v.children.iter().filter(|c| c.outcome != "left").count();
    format!(
        "{} {}: draining, {n} running VM(s) to move (operation {op}; watch it with 'op watch {op}')",
        "Evacuating:".cyan(),
        v.node,
    )
}

/// One VM's outcome, after an evacuation.
fn child_line(c: &glidex_api::proto::glidex::operation::v1::OperationChild) -> String {
    if c.reason.is_empty() {
        format!("  {}: {}", c.name, c.outcome)
    } else {
        format!("  {}: {} ({})", c.name, c.outcome, c.reason)
    }
}

/// What an evacuation's end prints.
fn evacuate_end_line(
    node: &str,
    o: &glidex_api::proto::glidex::operation::v1::Operation,
) -> String {
    match crate::op::state(o).as_str() {
        "done" => format!("{} {}", "Evacuated:".green(), o.message),
        "cancelled" => format!(
            "{} the evacuation of {node}: {}",
            "Cancelled:".yellow(),
            o.message
        ),
        _ => format!("{} the evacuation of {node}: {}", "Error:".red(), o.message),
    }
}

/// A PCI class code's word (spec/22-host-topology.md §3.3).
fn class_word(class: &str) -> &'static str {
    let c = class.trim_start_matches("0x");
    if c.starts_with("03") {
        "gpu"
    } else if c.starts_with("0108") {
        "nvme"
    } else if c.starts_with("02") {
        "nic"
    } else if c.starts_with("12") || c.starts_with("0b40") {
        "accel"
    } else {
        "other"
    }
}

/// `node topology`: each NUMA node (CPUs, memory, hugepages) with the
/// devices a VM could be given on it, then the warnings; `--devices`: the
/// devices only, with where they sit in the PCIe tree.
pub(crate) fn topology_lines(
    t: &glidex_api::proto::glidex::host::v1::Topology,
    devices_only: bool,
) -> Vec<String> {
    use glidex_api::proto::glidex::host::v1::PciFunction;
    let dev = |d: &PciFunction| {
        let ready = if d.ready {
            "ready".green().to_string()
        } else {
            format!("{} ({})", "not ready".yellow(), d.not_ready.join("; "))
        };
        let mut l = format!(
            "{}  {:<5} {}:{}  {}",
            d.address,
            class_word(&d.class_id),
            d.vendor_id.trim_start_matches("0x"),
            d.device_id.trim_start_matches("0x"),
            d.driver.as_deref().unwrap_or("-")
        );
        if let Some(g) = &d.iommu_group {
            l.push_str(&format!("  group {g}"));
        }
        if devices_only {
            if let Some(n) = d.numa_node {
                l.push_str(&format!("  numa {n}"));
            }
            if let Some(r) = &d.root_port {
                l.push_str(&format!("  root {r}"));
            }
            if let Some(s) = &d.switch {
                l.push_str(&format!("  switch {s}"));
            }
            if let Some(link) = d.link.as_option() {
                l.push_str(&format!("  {} x{}", link.current_speed, link.current_width));
            }
            if let Some(v) = d.sriov.as_option() {
                l.push_str(&format!("  vfs {}/{}", v.enabled_vfs, v.total_vfs));
                if v.enabled_vfs > 0 {
                    l.push_str(&format!(
                        " ({} ready{})",
                        v.ready_vfs,
                        v.vf_driver
                            .as_deref()
                            .map(|d| format!(", on {d}"))
                            .unwrap_or_default()
                    ));
                }
            }
            if let Some(a) = d.aer.as_option()
                && (a.correctable + a.nonfatal + a.fatal) > 0
            {
                l.push_str(&format!(
                    "  aer {}/{}/{}",
                    a.correctable, a.nonfatal, a.fatal
                ));
            }
            if let Some(state) = d.power.as_option().and_then(|p| p.state.as_deref()) {
                l.push_str(&format!("  {state}"));
            }
            if d.kept_on {
                l.push_str("  kept at D0");
            }
            if let Some(ats) = &d.ats {
                l.push_str(&format!("  ats {ats}"));
            }
        }
        format!("{l}  {ready}")
    };
    let assignable: Vec<&PciFunction> = t.devices.iter().filter(|d| d.assignable).collect();
    let fabric: Vec<&PciFunction> = t.devices.iter().filter(|d| d.fabric).collect();
    // The NVLink fabric: shown, never offered to a VM.
    let fabric_line = |d: &PciFunction| {
        format!(
            "{}  nvswitch  {}:{}  {}{}{}  (NVLink fabric, not for VMs)",
            d.address,
            d.vendor_id.trim_start_matches("0x"),
            d.device_id.trim_start_matches("0x"),
            d.driver.as_deref().unwrap_or("no driver"),
            d.iommu_group
                .as_deref()
                .map(|g| format!("  group {g}"))
                .unwrap_or_default(),
            d.numa_node
                .map(|n| format!("  numa {n}"))
                .unwrap_or_default()
        )
    };
    let mut out = Vec::new();
    if devices_only {
        out.extend(assignable.iter().map(|d| dev(d)));
        out.extend(fabric.iter().map(|d| fabric_line(d)));
        // Switch-local P2P, one line per direction (spec/22 §5.2a).
        for p in &t.p2p {
            for (from, to, path) in [(&p.a, &p.b, &p.a_to_b), (&p.b, &p.a, &p.b_to_a)] {
                let Some(path) = path.as_option() else {
                    continue;
                };
                let route = match path.route.as_str() {
                    "direct" => "direct".green().to_string(),
                    "via_root" => "via root complex".yellow().to_string(),
                    other => other.to_string(),
                };
                let why = match &path.set_for {
                    Some(vm) => format!(" (set by glidex for {vm})"),
                    None if path.reason.is_empty() => String::new(),
                    None => format!(" ({})", path.reason),
                };
                out.push(format!(
                    "p2p {from} -> {to}  switch {}  {route}{why}",
                    p.switch
                ));
            }
        }
    } else {
        let s = t.summary.as_option().cloned().unwrap_or_default();
        for n in &s.numa_nodes {
            let cpus: Vec<u32> = n
                .cores
                .iter()
                .flat_map(|c| c.threads.iter().copied())
                .collect();
            let mut hp: Vec<String> = n
                .hugepages
                .iter()
                .map(|(kib, pages)| format!("{pages}×{kib}kB"))
                .collect();
            hp.sort();
            out.push(format!(
                "{} {}  {} cores, cpus {}  {} MiB{}",
                "numa".bold(),
                n.id,
                n.cores.len(),
                glidex_topology::numa::format_list(&cpus),
                n.memory_mib,
                if hp.is_empty() {
                    String::new()
                } else {
                    format!("  hugepages {}", hp.join(" "))
                }
            ));
            for d in assignable.iter().filter(|d| d.numa_node == Some(n.id)) {
                out.push(format!("  {}", dev(d)));
            }
        }
        let loose: Vec<&&PciFunction> = assignable
            .iter()
            .filter(|d| d.numa_node.is_none())
            .collect();
        if !loose.is_empty() {
            out.push(format!("{} (no NUMA node)", "numa".bold()));
            out.extend(loose.iter().map(|d| format!("  {}", dev(d))));
        }
        if !fabric.is_empty() {
            out.push(format!(
                "{} ({} NVSwitches)",
                "nvlink fabric".bold(),
                fabric.len()
            ));
            out.extend(fabric.iter().map(|d| format!("  {}", fabric_line(d))));
        }
        let mut reserved: Vec<(u32, String)> = s.reserved_cpus.clone().into_iter().collect();
        reserved.sort();
        if !reserved.is_empty() {
            let cpus: Vec<u32> = reserved.iter().map(|(c, _)| *c).collect();
            out.push(format!(
                "reserved cpus {}",
                glidex_topology::numa::format_list(&cpus)
            ));
        }
    }
    for w in &t.warnings {
        out.push(format!("{} {}: {}", "warning".yellow(), w.kind, w.detail));
    }
    out
}

/// `nodes`, `node <id>`, `node drain|undrain|evacuate|remove|forget|purge|rejoin-token|detach|import|topology …`
pub async fn node(client: &ApiClient, args: &[&str]) {
    match args.first().copied() {
        Some("ovn") => node_ovn(client, &args[1..]).await,
        Some(op @ ("drain" | "undrain")) => {
            let Some(key) = args.get(1) else {
                return usage(&format!("Usage: node {op} <node>"));
            };
            // Accept a node's name as well as its id.
            let nodes = match list_nodes(client).await {
                Ok(n) => n,
                Err(e) => return err(e),
            };
            let Some(id) = find_node(&nodes, key) else {
                return err(format!("no node {key}"));
            };
            let s = svc!(node_rpc(client));
            let lines = if op == "drain" {
                let v = answer!(s.drain_node(DrainNodeRequest {
                    id,
                    ..Default::default()
                }));
                drain_lines(&v.node, &v.phase, v.remaining.as_option())
            } else {
                let v = answer!(s.undrain_node(UndrainNodeRequest {
                    id,
                    ..Default::default()
                }));
                drain_lines(&v.node, &v.phase, v.remaining.as_option())
            };
            for l in lines {
                println!("{}", l);
            }
        }
        Some("evacuate") => evacuate(client, &args[1..]).await,
        Some("import") => imports(client, &args[1..]).await,
        Some("sriov") => {
            let (Some(node), Some(address), Some(Ok(vfs))) = (
                args.get(1),
                args.get(2),
                args.get(3).map(|n| n.parse::<u32>()),
            ) else {
                return usage("Usage: node sriov <node> <pf-address> <vfs>");
            };
            let s = svc!(node_rpc(client));
            let v = answer!(s.set_sriov_vfs(SetSriovVfsRequest {
                id: node.to_string(),
                address: address.to_string(),
                vfs,
                ..Default::default()
            }));
            println!(
                "{} {} has {}/{} virtual functions{}",
                "OK".green(),
                v.address,
                v.enabled,
                v.total,
                if v.vfs.is_empty() {
                    String::new()
                } else {
                    format!(": {}", v.vfs.join(", "))
                }
            );
        }
        Some(op @ ("prepare-device" | "release-device" | "cordon-device" | "uncordon-device")) => {
            let (Some(node), Some(address)) = (args.get(1), args.get(2)) else {
                return usage(&format!(
                    "Usage: node {op} <node> <pci-address>{}",
                    if op == "prepare-device" {
                        " [--rescan]"
                    } else {
                        ""
                    }
                ));
            };
            let (id, address) = (node.to_string(), address.to_string());
            let s = svc!(node_rpc(client));
            match op {
                "prepare-device" => {
                    let v = answer!(s.prepare_device(PrepareDeviceRequest {
                        id,
                        address,
                        rescan: has_flag(args, "--rescan"),
                        ..Default::default()
                    }));
                    println!(
                        "{} IOMMU group {} on vfio-pci: {}",
                        "OK".green(),
                        v.iommu_group,
                        v.members
                            .iter()
                            .map(|m| match &m.previous_driver {
                                Some(d) => format!("{} (was {d})", m.address),
                                None => m.address.clone(),
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                "release-device" => {
                    answer!(s.release_device(ReleaseDeviceRequest {
                        id,
                        address,
                        ..Default::default()
                    }));
                    println!("{} back on its drivers", "OK".green());
                }
                "cordon-device" => {
                    let v = answer!(s.cordon_device(CordonDeviceRequest {
                        id,
                        address,
                        ..Default::default()
                    }));
                    println!("{} cordoned: {}", "OK".green(), v.cordoned.join(", "));
                }
                _ => {
                    let v = answer!(s.uncordon_device(UncordonDeviceRequest {
                        id,
                        address,
                        ..Default::default()
                    }));
                    println!(
                        "{} cordoned: {}",
                        "OK".green(),
                        if v.cordoned.is_empty() {
                            "none".into()
                        } else {
                            v.cordoned.join(", ")
                        }
                    );
                }
            }
        }
        Some("topology") => {
            let Some(key) = args.get(1).filter(|a| !a.starts_with("--")) else {
                return usage("Usage: node topology <node> [--devices]");
            };
            let s = svc!(node_rpc(client));
            let v = answer!(s.get_node_topology(GetNodeTopologyRequest {
                id: key.to_string(),
                ..Default::default()
            }));
            let t = v.topology.as_option().cloned().unwrap_or_default();
            for l in topology_lines(&t, has_flag(args, "--devices")) {
                println!("{}", l);
            }
        }
        Some(op @ ("remove" | "forget" | "purge" | "rejoin-token" | "detach")) => {
            let Some(id) = args.get(1).filter(|a| !a.starts_with("--")) else {
                return usage(&format!(
                    "Usage: node {op} <node> [--force] [--fenced] [--raft-lost]"
                ));
            };
            if let Some(req) = member_op(op, id, &args[2..]) {
                run_member_op(client, req).await;
            }
        }
        Some(id) => {
            let v = answer!(svc!(node_rpc(client)).get_node(GetNodeRequest {
                id: id.to_string(),
                ..Default::default()
            }));
            println!(
                "{}",
                json(&v.node.as_option().cloned().unwrap_or_default(), true)
            );
        }
        None => match list_nodes(client).await {
            Ok(nodes) => {
                let rows: Vec<NodeRow> = nodes.iter().map(NodeRow::from).collect();
                println!("{}", Table::new(rows));
            }
            Err(e) => err(e),
        },
    }
}

// ---- imports ------------------------------------------------------------------

const IMPORT_USAGE: &str = "Usage: node import list | show <plan> | approve <plan> [--project src=existing|src=new:name] [--network a=b] [--credential proj/user=new] [--over-quota] [--dry-run] | reject <plan>";

/// `pending`, `committed`, `rejected`.
fn import_state(p: &ImportPlan) -> String {
    enum_word(&p.state, "IMPORT_STATE_")
}

/// A `node import list` row.
#[derive(Debug, Tabled, PartialEq)]
struct ImportRow {
    plan: String,
    node: String,
    state: String,
    vms: u32,
    disks: u32,
    networks: u32,
    problems: usize,
    expires: String,
}

impl From<&ImportPlan> for ImportRow {
    fn from(p: &ImportPlan) -> Self {
        let s = p.summary.as_option().cloned().unwrap_or_default();
        ImportRow {
            plan: p.plan.clone(),
            node: p.node.clone(),
            state: import_state(p),
            vms: s.vms,
            disks: s.disks,
            networks: s.networks,
            problems: p.problems.len(),
            expires: when(p.expires_at.as_option()),
        }
    }
}

fn sorted<'a>(
    m: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> Vec<(&'a String, &'a String)> {
    let mut v: Vec<_> = m.into_iter().collect();
    v.sort();
    v
}

/// What `node import show <plan>` prints.
fn plan_lines(p: &ImportPlan) -> Vec<String> {
    let s = p.summary.as_option().cloned().unwrap_or_default();
    let mut out = vec![
        format!("Plan:      {}", p.plan),
        format!("Node:      {} ({})", p.node, p.node_id),
        format!("Advertise: {}", p.advertise),
        format!("State:     {}", import_state(p)),
        format!(
            "Created:   {} by {}",
            when(p.created_at.as_option()),
            p.created_by
        ),
        format!("Expires:   {}", when(p.expires_at.as_option())),
        format!(
            "Brings:    {} VM(s), {} disk(s), {} image(s), {} network(s), {} credential(s), {} project(s)",
            s.vms, s.disks, s.images, s.networks, s.credentials, s.projects
        ),
    ];
    if !p.problems.is_empty() {
        out.push("Problems:".into());
        out.extend(p.problems.iter().map(|x| format!("  - {x}")));
    }
    if let Some(m) = p.mappings.as_option() {
        let mut lines = Vec::new();
        for (kind, map) in [
            ("project", &m.projects),
            ("network", &m.networks),
            ("credential", &m.credentials),
        ] {
            for (a, b) in sorted(map) {
                lines.push(format!("  {kind} {a} → {b}"));
            }
        }
        if m.over_quota {
            lines.push("  over quota: accepted".into());
        }
        if !lines.is_empty() {
            out.push("Mappings:".into());
            out.extend(lines);
        }
    }
    if let Some(src) = p.sources.as_option() {
        out.push("Sources:".into());
        for x in &src.projects {
            out.push(format!("  project    {} {}", x.id, text(&x.name)));
        }
        for x in &src.networks {
            out.push(format!(
                "  network    {} {} ({})",
                x.id,
                text(&x.name),
                text(&x.mode)
            ));
        }
        for x in &src.credentials {
            out.push(format!("  credential {}", x.key));
        }
        for x in &src.vms {
            out.push(format!(
                "  vm         {} {} (project {})",
                x.id,
                text(&x.name),
                text(&x.project)
            ));
        }
    }
    out
}

/// The body of `node import approve <plan> …`.
fn approve_request(plan: &str, rest: &[&str]) -> ApproveImportRequest {
    ApproveImportRequest {
        plan: plan.to_string(),
        projects: pairs(rest, "--project"),
        networks: pairs(rest, "--network"),
        credentials: pairs(rest, "--credential"),
        over_quota: has_flag(rest, "--over-quota"),
        dry_run: has_flag(rest, "--dry-run"),
        ..Default::default()
    }
}

/// `node import list | show | approve | reject`
async fn imports(client: &ApiClient, rest: &[&str]) {
    let sub = rest.first().copied().unwrap_or("list");
    let plan = rest.get(1).copied().filter(|a| !a.starts_with("--"));
    match (sub, plan) {
        ("list", _) => {
            let v = answer!(svc!(import_rpc(client)).list_imports(ListImportsRequest::default()));
            if v.plans.is_empty() {
                println!("No import plans.");
            } else {
                let rows: Vec<ImportRow> = v.plans.iter().map(ImportRow::from).collect();
                println!("{}", Table::new(rows));
            }
        }
        ("show", Some(p)) => {
            let v = answer!(svc!(import_rpc(client)).get_import(GetImportRequest {
                plan: p.to_string(),
                ..Default::default()
            }));
            for l in plan_lines(&v.plan.as_option().cloned().unwrap_or_default()) {
                println!("{}", l);
            }
        }
        ("approve", Some(p)) => {
            let v = answer!(svc!(import_rpc(client)).approve_import(approve_request(p, rest)));
            println!("{}", json(&v, true));
        }
        ("reject", Some(p)) => {
            answer!(svc!(import_rpc(client)).reject_import(RejectImportRequest {
                plan: p.to_string(),
                ..Default::default()
            }));
            println!("{} import plan {} rejected", "OK".green(), p);
        }
        _ => usage(IMPORT_USAGE),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn topology_lists_numa_nodes_their_devices_and_warnings() {
        use glidex_api::proto::glidex::host::v1 as h;
        colored::control::set_override(false);
        let gpu = |a: &str, numa: Option<u32>, ready: bool| h::PciFunction {
            address: a.into(),
            vendor_id: "0x10de".into(),
            device_id: "0x20b0".into(),
            class_id: "0x030200".into(),
            driver: Some("vfio-pci".into()),
            iommu_group: Some("226".into()),
            numa_node: numa,
            switch: Some("0000:85:00.0".into()),
            assignable: true,
            ready,
            not_ready: if ready {
                vec![]
            } else {
                vec!["not bound to vfio-pci (driver: nvidia)".into()]
            },
            ..Default::default()
        };
        let t = h::Topology {
            summary: h::TopologySummary {
                numa_nodes: vec![h::NumaNode {
                    id: 7,
                    cores: vec![h::CpuCore {
                        threads: vec![112, 240],
                        ..Default::default()
                    }],
                    memory_mib: 129000,
                    hugepages: [("2048".to_string(), 512)].into_iter().collect(),
                    ..Default::default()
                }],
                reserved_cpus: [(112, "config".to_string())].into_iter().collect(),
                ..Default::default()
            }
            .into(),
            devices: vec![
                gpu("0000:87:00.0", Some(7), true),
                gpu("0000:09:00.0", None, false),
            ],
            warnings: vec![h::TopologyWarning {
                kind: "numa_unknown".into(),
                detail: "0000:09:00.0 has no NUMA node (firmware reports -1)".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let l = topology_lines(&t, false);
        assert_eq!(
            l[0],
            "numa 7  1 cores, cpus 112,240  129000 MiB  hugepages 512×2048kB"
        );
        assert_eq!(
            l[1],
            "  0000:87:00.0  gpu   10de:20b0  vfio-pci  group 226  ready"
        );
        assert_eq!(l[2], "numa (no NUMA node)");
        assert!(
            l[3].contains("not ready (not bound to vfio-pci (driver: nvidia))"),
            "{l:?}"
        );
        assert_eq!(l[4], "reserved cpus 112");
        assert!(l[5].starts_with("warning numa_unknown:"), "{l:?}");
        let d = topology_lines(&t, true);
        assert!(d[0].contains("numa 7  switch 0000:85:00.0"), "{d:?}");
        assert!(!d.iter().any(|l| l.contains("ats") || l.starts_with("p2p")));
    }

    #[test]
    fn devices_show_ats_and_the_switch_local_pairs() {
        use glidex_api::proto::glidex::host::v1 as h;
        colored::control::set_override(false);
        let dev = |a: &str, ats: &str| h::PciFunction {
            address: a.into(),
            vendor_id: "0x10de".into(),
            device_id: "0x20b0".into(),
            class_id: "0x030200".into(),
            driver: Some("vfio-pci".into()),
            assignable: true,
            ready: true,
            ats: Some(ats.into()),
            ..Default::default()
        };
        let path = |route: &str, reason: &str| {
            Some(h::P2pPath {
                route: route.into(),
                reason: reason.into(),
                set_for: (route == "direct").then(|| "v1".to_string()),
                ..Default::default()
            })
            .into()
        };
        let t = h::Topology {
            devices: vec![dev("0000:87:00.0", "on"), dev("0000:88:00.0", "off")],
            p2p: vec![h::P2pPair {
                a: "0000:87:00.0".into(),
                b: "0000:88:00.0".into(),
                switch: "0000:81:00.0".into(),
                a_to_b: path("direct", ""),
                b_to_a: path("via_root", "0000:88:00.0 has ATS off"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let d = topology_lines(&t, true);
        assert!(d[0].ends_with("ats on  ready"), "{d:?}");
        assert_eq!(
            &d[2..],
            [
                "p2p 0000:87:00.0 -> 0000:88:00.0  switch 0000:81:00.0  direct (set by glidex for v1)",
                "p2p 0000:88:00.0 -> 0000:87:00.0  switch 0000:81:00.0  via root complex (0000:88:00.0 has ATS off)",
            ]
        );
    }

    use super::*;
    use glidex_api::proto::glidex::common::v1::ConditionStatus;

    #[test]
    fn cluster_images_reads_its_flags() {
        assert_eq!(image_settings_request(&[]), Ok(None));
        assert_eq!(image_settings_request(&["show"]), Ok(None));
        let (r, keep) = image_settings_request(&["--home", "shared"])
            .unwrap()
            .unwrap();
        assert_eq!(
            (r.home.as_str(), r.cache_idle_days, keep),
            ("shared", None, false)
        );
        let (r, keep) = image_settings_request(&["--no-home"]).unwrap().unwrap();
        assert_eq!((r.home.as_str(), keep), ("", false));
        // The days alone keep the home; with --home, both change.
        let (r, keep) = image_settings_request(&["--cache-idle-days", "3"])
            .unwrap()
            .unwrap();
        assert_eq!((r.cache_idle_days, keep), (Some(3), true));
        let (r, keep) = image_settings_request(&["--home", "s", "--cache-idle-days", "9"])
            .unwrap()
            .unwrap();
        assert_eq!(
            (r.home.as_str(), r.cache_idle_days, keep),
            ("s", Some(9), false)
        );
        for bad in [
            &["--home", "a", "--no-home"][..],
            &["--home", ""],
            &["--home"],
            &["sideways"],
            &["--cache-idle-days", "0"],
            &["--cache-idle-days", "soon"],
            &["--cache-idle-days"],
        ] {
            assert!(image_settings_request(bad).is_err(), "{bad:?}");
        }
    }

    /// A line without its ANSI colours.
    fn plain(s: &str) -> String {
        let mut out = String::new();
        let mut esc = false;
        for c in s.chars() {
            match (esc, c) {
                (false, '\x1b') => esc = true,
                (true, 'm') => esc = false,
                (true, _) => {}
                (false, c) => out.push(c),
            }
        }
        out
    }

    fn node(id: &str, name: &str) -> Node {
        Node {
            meta: NodeMeta {
                id: id.into(),
                name: name.into(),
                ..Default::default()
            }
            .into(),
            spec: NodeSpec {
                name: name.into(),
                role: NodeRole::NODE_ROLE_SERVER.into(),
                ..Default::default()
            }
            .into(),
            status: NodeStatus {
                phase: NodePhase::NODE_PHASE_DRAINING.into(),
                ready: ConditionStatus::CONDITION_STATUS_TRUE.into(),
                capacity: Resources {
                    cpus: 8,
                    memory_mib: 16384,
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn words_are_the_ones_gxctl_printed() {
        assert_eq!(role_word(&NodeRole::NODE_ROLE_AGENT.into()), "agent");
        assert_eq!(phase_word(&NodePhase::NODE_PHASE_ACTIVE.into()), "Active");
        assert_eq!(
            phase_word(&NodePhase::NODE_PHASE_FORGOTTEN.into()),
            "Forgotten"
        );
        assert_eq!(
            ready_word(&ConditionStatus::CONDITION_STATUS_UNKNOWN.into()),
            "Unknown"
        );
        assert_eq!(
            title_word(
                &EnumValue::from(RaftState::RAFT_STATE_LEADER),
                "RAFT_STATE_"
            ),
            "Leader"
        );
        assert_eq!(phase_word(&NodePhase::NODE_PHASE_UNSPECIFIED.into()), "");
        let p = ImportPlan {
            state: ImportState::IMPORT_STATE_COMMITTED.into(),
            ..Default::default()
        };
        assert_eq!(import_state(&p), "committed");
    }

    #[test]
    fn node_rows_and_lookup() {
        let n = node("n-1", "alpha");
        assert_eq!(
            NodeRow::from(&n),
            NodeRow {
                id: "n-1".into(),
                name: "alpha".into(),
                role: "server".into(),
                phase: "Draining".into(),
                ready: "True".into(),
                cpus: 8,
                memory_mib: 16384,
            }
        );
        let nodes = [n, node("n-2", "beta")];
        assert_eq!(find_node(&nodes, "beta").as_deref(), Some("n-2"));
        assert_eq!(find_node(&nodes, "n-1").as_deref(), Some("n-1"));
        assert_eq!(find_node(&nodes, "gamma"), None);
        // The proto JSON (the REST twin's answer): 64-bit numbers as strings.
        let j: ListNodesResponse = serde_json::from_str(
            r#"{"nodes": [{"meta": {"id": "n-3", "name": "c", "generation": "2"},
                "spec": {"name": "c", "role": "NODE_ROLE_AGENT"},
                "status": {"phase": "NODE_PHASE_ACTIVE", "ready": "CONDITION_STATUS_FALSE",
                    "capacity": {"cpus": 4, "memory_mib": "8192"}}}]}"#,
        )
        .unwrap();
        let r = NodeRow::from(&j.nodes[0]);
        assert_eq!(
            (r.role.as_str(), r.phase.as_str(), r.ready.as_str()),
            ("agent", "Active", "False")
        );
        assert_eq!((r.cpus, r.memory_mib), (4, 8192));
        let table = Table::new([r]).to_string();
        assert!(table.contains("memory_mib"), "{table}");
    }

    #[test]
    fn drain_lines_count_what_remains() {
        let r = NodeContents {
            vms: vec!["v1".into(), "v2".into()],
            networks: vec!["lan".into()],
            ..Default::default()
        };
        let l = drain_lines("alpha", &NodePhase::NODE_PHASE_DRAINING.into(), Some(&r));
        assert_eq!(plain(&l[0]), "OK alpha is now Draining");
        assert_eq!(l[1], "  still on it: 2 VMs, 0 disks, 1 networks");
        let l = drain_lines("alpha", &NodePhase::NODE_PHASE_ACTIVE.into(), None);
        assert_eq!(l[1], "  still on it: 0 VMs, 0 disks, 0 networks");
    }

    #[test]
    fn member_flags_map_to_the_requests() {
        assert_eq!(
            member_op("remove", "alpha", &["--force"]),
            Some(MemberOp::Remove(RemoveNodeRequest {
                id: "alpha".into(),
                force: true,
                ..Default::default()
            }))
        );
        assert_eq!(
            member_op("forget", "alpha", &["--fenced", "--raft-lost"]),
            Some(MemberOp::Forget(ForgetNodeRequest {
                id: "alpha".into(),
                fenced: true,
                ..Default::default()
            }))
        );
        assert_eq!(
            member_op("purge", "alpha", &["--force"]),
            Some(MemberOp::Purge(PurgeNodeRequest {
                id: "alpha".into(),
                ..Default::default()
            }))
        );
        let Some(MemberOp::RejoinToken(r)) = member_op("rejoin-token", "a", &[]) else {
            panic!()
        };
        assert_eq!(r.raft_intact, Some(true));
        let Some(MemberOp::RejoinToken(r)) = member_op("rejoin-token", "a", &["--raft-lost"])
        else {
            panic!()
        };
        assert_eq!(r.raft_intact, Some(false));
        let Some(MemberOp::Detach(d, true)) = member_op(
            "detach",
            "alpha",
            &[
                "--map-network",
                "web=local-web",
                "--map-network",
                "db=local-db",
                "--with-access",
                "--timeout",
                "600",
            ],
        ) else {
            panic!()
        };
        assert_eq!(d.map_networks.len(), 2);
        assert_eq!(d.map_networks["web"], "local-web");
        assert!(d.with_access);
        assert_eq!(d.timeout_secs, Some(600));
        assert!(matches!(
            member_op("detach", "alpha", &["--no-wait"]),
            Some(MemberOp::Detach(_, false))
        ));
        assert!(matches!(
            member_op("detach", "alpha", &["--abort"]),
            Some(MemberOp::AbortDetach(AbortDetachRequest { ref id, .. })) if id == "alpha"
        ));
        assert!(matches!(
            member_op("detach", "alpha", &["--departed"]),
            Some(MemberOp::ForgetDeparted(_))
        ));
        assert_eq!(member_op("drain", "alpha", &[]), None);
    }

    /// `cluster rotate-ca` follows its operation (spec/34-operations.md
    /// D37): the start names the new CA, when the old retire at the latest
    /// and the operation; the end says how it ended.
    #[test]
    fn a_rotation_prints_its_start_and_its_end() {
        use glidex_api::proto::glidex::operation::v1::{Operation, OperationState};
        colored::control::set_override(false);
        let mut o = Operation {
            id: "0123456789abcdef".into(),
            ..Default::default()
        };
        let v = RotateCaResponse {
            signing_ca: "aaaaaaaaaaaabbbb".into(),
            retiring: 1,
            retire_at: Timestamp {
                seconds: 0,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        assert_eq!(
            rotate_start_line(&v, &o),
            "Rotating: new CA aaaaaaaaaaaa; 1 old CA(s) retire when every node renewed, or at 1970-01-01 00:00 UTC (operation 0123456789abcdef; watch it with 'op watch 0123456789abcdef')"
        );
        o.state = OperationState::OPERATION_STATE_DONE.into();
        o.message = "every node renewed from CA aaaaaaaaaaaa; the old CA is retired".into();
        assert_eq!(
            rotate_end_line(&o),
            "Rotated: every node renewed from CA aaaaaaaaaaaa; the old CA is retired"
        );
        o.state = OperationState::OPERATION_STATE_FAILED.into();
        o.message = "the cluster's CA state is gone".into();
        assert_eq!(
            rotate_end_line(&o),
            "Error: the CA rotation: the cluster's CA state is gone"
        );
    }

    /// `node evacuate` (spec/34-operations.md O15): the start's line counts
    /// the VMs to move, not those left from the start; each VM's outcome,
    /// with why; the end's line says how it ended.
    #[test]
    fn an_evacuation_prints_its_start_its_vms_and_its_end() {
        use glidex_api::proto::glidex::operation::v1::{Operation, OperationChild, OperationState};
        colored::control::set_override(false);
        let child = |name: &str, outcome: &str, reason: &str| OperationChild {
            vm: format!("id-{name}"),
            name: name.into(),
            outcome: outcome.into(),
            reason: reason.into(),
            ..Default::default()
        };
        let v = EvacuateNodeResponse {
            node: "node-c".into(),
            children: vec![
                child("web", "waiting", ""),
                child("db", "waiting", ""),
                child(
                    "gpu",
                    "left",
                    "the person who started the evacuation may not migrate it (migrateVm)",
                ),
            ],
            ..Default::default()
        };
        assert_eq!(
            evacuate_start_line(&v, "0123456789abcdef"),
            "Evacuating: node-c: draining, 2 running VM(s) to move (operation 0123456789abcdef; watch it with 'op watch 0123456789abcdef')"
        );
        assert_eq!(child_line(&child("web", "moved", "")), "  web: moved");
        assert_eq!(
            child_line(&child(
                "gpu",
                "left",
                "it can't migrate: it passes through PCI devices"
            )),
            "  gpu: left (it can't migrate: it passes through PCI devices)"
        );
        let mut o = Operation {
            state: OperationState::OPERATION_STATE_DONE.into(),
            message: "node-c has no running VMs left: 2 VMs moved".into(),
            ..Default::default()
        };
        assert_eq!(
            evacuate_end_line("node-c", &o),
            "Evacuated: node-c has no running VMs left: 2 VMs moved"
        );
        o.state = OperationState::OPERATION_STATE_CANCELLED.into();
        o.message = "cancelled; 1 VM moved off node-c, 0 VMs left there, 1 VM not reached".into();
        assert_eq!(
            evacuate_end_line("node-c", &o),
            "Cancelled: the evacuation of node-c: cancelled; 1 VM moved off node-c, 0 VMs left there, 1 VM not reached"
        );
        o.state = OperationState::OPERATION_STATE_FAILED.into();
        o.message = "1 VM still running on node-c: gpu (it can't migrate); 1 VM moved".into();
        assert_eq!(
            evacuate_end_line("node-c", &o),
            "Error: the evacuation of node-c: 1 VM still running on node-c: gpu (it can't migrate); 1 VM moved"
        );
    }

    /// `node detach` follows its operation (spec/34-operations.md D36): the
    /// start's line names what freezes and the operation; the end's says how
    /// it ended.
    #[test]
    fn a_detach_prints_its_start_and_its_end() {
        use glidex_api::proto::glidex::operation::v1::{Operation, OperationState};
        colored::control::set_override(false);
        let v = DetachNodeResponse {
            plan: "p1".into(),
            node: "node-c".into(),
            vms: 2,
            disks: 1,
            images: 0,
            deadline: Timestamp {
                seconds: 0,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        assert_eq!(
            detach_start_line(&v, "0123456789abcdef"),
            "Detaching: node-c: frozen with 2 VM(s), 1 disk(s) and 0 image(s), until 1970-01-01 00:00 UTC (plan p1; operation 0123456789abcdef; watch it with 'op watch 0123456789abcdef')"
        );
        let mut o = Operation {
            state: OperationState::OPERATION_STATE_DONE.into(),
            message: "node-c left the cluster with 2 VMs, 1 disk and 0 images; it becomes a standalone host on its own".into(),
            ..Default::default()
        };
        assert_eq!(
            detach_end_line("node-c", &o),
            "Detached: node-c left the cluster with 2 VMs, 1 disk and 0 images; it becomes a standalone host on its own"
        );
        o.state = OperationState::OPERATION_STATE_CANCELLED.into();
        o.message = "aborted; node-c stays in the cluster".into();
        assert_eq!(
            detach_end_line("node-c", &o),
            "Cancelled: the detach of node-c: aborted; node-c stays in the cluster"
        );
        o.state = OperationState::OPERATION_STATE_FAILED.into();
        o.message = "node-c didn't take its bundle within 300 s; it stays in the cluster".into();
        assert_eq!(
            detach_end_line("node-c", &o),
            "Error: the detach of node-c failed: node-c didn't take its bundle within 300 s; it stays in the cluster"
        );
    }

    #[test]
    fn join_and_token_flags_map_to_the_requests() {
        let r = join_request(
            &[
                "join",
                "--server",
                "10.0.0.1:8842",
                "--role",
                "agent",
                "--name",
                "n2",
            ],
            "10.0.0.1:8842",
            "tok",
        )
        .unwrap();
        assert_eq!(r.role.as_known(), Some(NodeRole::NODE_ROLE_AGENT));
        assert_eq!(
            (r.server.as_str(), r.token.as_str()),
            ("10.0.0.1:8842", "tok")
        );
        assert_eq!(r.name.as_deref(), Some("n2"));
        assert_eq!(r.advertise, None);
        let r = join_request(&["join"], "s", "t").unwrap();
        assert_eq!(r.role.as_known(), Some(NodeRole::NODE_ROLE_SERVER));
        let e = join_request(&["join", "--role", "boss"], "s", "t").unwrap_err();
        assert!(e.contains("unknown --role boss"), "{e}");

        let r = import_join_request(&["join", "--import", "--tunnel-ip", "10.1.0.2"], "s", "t");
        assert_eq!(r.tunnel_ip.as_deref(), Some("10.1.0.2"));

        let r = join_token_request(&["join-token"]).unwrap();
        assert_eq!(r.role.as_known(), Some(NodeRole::NODE_ROLE_AGENT));
        assert_eq!(r.ttl_secs, None);
        assert!(!r.allow_import);
        let r = join_token_request(&[
            "join-token",
            "--role",
            "server",
            "--ttl",
            "2h",
            "--allow-import",
        ])
        .unwrap();
        assert_eq!(r.role.as_known(), Some(NodeRole::NODE_ROLE_SERVER));
        assert_eq!(r.ttl_secs, Some(7200));
        assert!(r.allow_import);
    }

    #[test]
    fn status_shows_raft_nodes_ports_and_slow_operations() {
        let standalone = GetClusterStatusResponse {
            clustered: Some(false),
            ..Default::default()
        };
        assert_eq!(
            status_lines(&standalone),
            ["This host is standalone (not in a cluster)."]
        );
        // A standalone host runs operations too: those that need a look.
        let standalone: GetClusterStatusResponse = serde_json::from_str(
            r#"{"clustered": false, "slow_operations": {"count": 1, "operations": [
                {"id": "0123456789abcdef", "kind": "sleep", "target": "cluster",
                 "reason": "near deadline"}]}}"#,
        )
        .unwrap();
        let l: Vec<String> = status_lines(&standalone).iter().map(|l| plain(l)).collect();
        assert_eq!(
            l,
            [
                "This host is standalone (not in a cluster).",
                "  ! SLOW OPERATIONS 1 (0123456789abcdef sleep cluster: near deadline) — gxctl op get <id>",
            ]
        );
        let v: GetClusterStatusResponse = serde_json::from_str(
            r#"{"clustered": true, "cluster_id": "c-1", "node_id": "n-1", "name": "alpha",
                "role": "NODE_ROLE_SERVER", "advertise": "10.0.0.1:8842", "feature_level": 3,
                "ca": {"signing": "0123456789abcdef", "retiring": ["old"]},
                "raft": {"id": "1", "state": "RAFT_STATE_LEADER", "term": "4",
                    "leader": {"raft_id": "1", "name": "alpha", "address": "10.0.0.1:8843"},
                    "voters": [{"raft_id": "1", "name": "alpha", "address": "10.0.0.1:8843"}],
                    "learners": [{"raft_id": "2", "name": "beta", "address": "10.0.0.2:8843"}],
                    "last_log_index": "120", "last_applied": "118",
                    "stalled_since": "2026-11-03T06:29:00Z"},
                "slow_operations": {"count": 7, "operations": [
                    {"id": "abc123", "kind": "sleep", "target": "cluster", "reason": "retrying", "attempts": 4},
                    {"id": "def456", "kind": "sleep", "target": "cluster", "reason": "near deadline", "attempts": 1}]},
                "nodes": [{"id": "n-1", "name": "alpha", "role": "NODE_ROLE_SERVER",
                    "phase": "NODE_PHASE_ACTIVE", "advertise": "10.0.0.1:8842", "version": "0.9.0",
                    "feature_level": 3, "ready": "CONDITION_STATUS_TRUE"},
                    {"id": "n-2", "name": "beta", "role": "NODE_ROLE_AGENT",
                    "phase": "NODE_PHASE_DRAINING", "ready": "CONDITION_STATUS_FALSE"}],
                "ports": [{"node": "beta", "port": 6642, "proto": "tcp", "reachable": false},
                    {"node": "beta", "port": 8842, "proto": "tcp", "reachable": true}]}"#,
        )
        .unwrap();
        let l: Vec<String> = status_lines(&v).iter().map(|l| plain(l)).collect();
        assert_eq!(
            l,
            [
                "Cluster c-1  node alpha (server, 10.0.0.1:8842)",
                "  Raft: Leader term 4  leader: alpha (10.0.0.1:8843)  applied 118  last log 120",
                "  ! STALLED since 2026-11-03 06:29 UTC: nothing applied, 2 entries wait",
                "    voter    alpha  10.0.0.1:8843",
                "    learner  beta  10.0.0.2:8843",
                "  ! SLOW OPERATIONS 7 (abc123 sleep cluster: retrying, 4 tries; def456 sleep cluster: near deadline, 1 try; 5 more) — gxctl op get <id>",
                "  node alpha            server  Active     10.0.0.1:8842  v0.9.0 level 3",
                "  node beta             agent   Draining     v level -",
                "  Feature level: 3",
                "  CA rotation: signing 0123456789ab…, 1 old CA(s) still trusted",
                "  ! port 6642/tcp on beta is not reachable from alpha",
            ]
        );
        // An agent: no Raft; every port answers.
        let v = GetClusterStatusResponse {
            clustered: Some(true),
            cluster_id: Some("c-1".into()),
            name: Some("beta".into()),
            role: NodeRole::NODE_ROLE_AGENT.into(),
            feature_level: Some(3),
            ..Default::default()
        };
        let l: Vec<String> = status_lines(&v).iter().map(|l| plain(l)).collect();
        assert_eq!(
            l,
            [
                "Cluster c-1  node beta (agent, )",
                "  Feature level: 3",
                "  Ports: every checked port answers",
            ]
        );
    }

    #[test]
    fn import_plans_list_show_and_approve() {
        let p: ImportPlan = serde_json::from_str(
            r#"{"plan": "p-1", "state": "IMPORT_STATE_PENDING", "node": "edge", "node_id": "n-9",
                "advertise": "10.0.0.9:8842", "summary": {"vms": 2, "disks": 3, "networks": 1},
                "problems": ["project lab exists"],
                "mappings": {"projects": {"s1": "new:lab2"}},
                "created_by": "alice", "created_at": "1970-01-02T00:00:00Z",
                "expires_at": "1970-01-03T00:00:00Z",
                "sources": {"projects": [{"id": "s1", "name": "lab"}],
                    "networks": [{"id": "x", "name": "web", "mode": "nat"}],
                    "credentials": [{"key": "s1/bob"}],
                    "vms": [{"id": "v1", "name": "db", "project": "s1"}]}}"#,
        )
        .unwrap();
        let row = ImportRow::from(&p);
        assert_eq!(row.state, "pending");
        assert_eq!(
            (row.vms, row.disks, row.networks, row.problems),
            (2, 3, 1, 1)
        );
        assert_eq!(row.expires, format_unix_time(2 * 86_400));
        let l = plan_lines(&p);
        assert_eq!(l[3], "State:     pending");
        assert_eq!(
            l[4],
            format!("Created:   {} by alice", format_unix_time(86_400))
        );
        assert!(l.contains(&"  - project lab exists".to_string()), "{l:?}");
        assert!(l.contains(&"  project s1 → new:lab2".to_string()), "{l:?}");
        assert!(l.contains(&"  network    x web (nat)".to_string()), "{l:?}");
        assert!(
            l.contains(&"  vm         v1 db (project s1)".to_string()),
            "{l:?}"
        );

        let r = approve_request(
            "p-1",
            &[
                "approve",
                "p-1",
                "--project",
                "s1=new:lab2",
                "--network",
                "web=web2",
                "--credential",
                "s1/bob=bob2",
                "--dry-run",
            ],
        );
        assert_eq!(r.plan, "p-1");
        assert_eq!(r.projects["s1"], "new:lab2");
        assert_eq!(r.networks["web"], "web2");
        assert_eq!(r.credentials["s1/bob"], "bob2");
        assert!(r.dry_run && !r.over_quota);
    }
}

#[cfg(test)]
mod ovn_tests {
    use super::*;

    fn own(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(p, b)| (p.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn mapping_flags_change_only_the_physnets_named() {
        let now = own(&[("lan", "gxbr-lan"), ("old", "gxbr-old")]);
        // Nothing asked: nothing to send.
        assert_eq!(next_mappings(&now, &["prism2"]).unwrap(), None);
        let next = next_mappings(&now, &["--map", "uplink=gxbr-up", "--unmap", "old"])
            .unwrap()
            .unwrap();
        assert_eq!(
            next,
            BTreeMap::from([
                ("lan".to_string(), "gxbr-lan".to_string()),
                ("uplink".to_string(), "gxbr-up".to_string()),
            ])
        );
        // Re-mapping a physnet replaces its bridge.
        let next = next_mappings(&now, &["--map", "lan=gxbr-new"])
            .unwrap()
            .unwrap();
        assert_eq!(next["lan"], "gxbr-new");
        // Removing the last one sends an empty map, which clears them.
        let one = own(&[("lan", "gxbr-lan")]);
        assert!(
            next_mappings(&one, &["--unmap", "lan"])
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert!(
            next_mappings(&now, &["--unmap", "nope"])
                .unwrap_err()
                .contains("nope")
        );
        for bad in ["uplink", "=gxbr-up", "uplink="] {
            assert!(next_mappings(&now, &["--map", bad]).is_err(), "{bad}");
        }
    }

    fn settings() -> OvnSettings {
        OvnSettings {
            enabled: true,
            underlay_mtu: Some(1500),
            nat_supernet: Some("10.200.0.0/16".into()),
            edge: Edge {
                physnet: "uplink".into(),
                external_cidr: "192.0.2.0/24".into(),
                gateway: "192.0.2.1".into(),
                external_ip: "192.0.2.50".into(),
                external_pool: Some("192.0.2.64/26".into()),
                gateway_nodes: vec!["node-a".into()],
                ..Default::default()
            }
            .into(),
            snat_ct_zones: vec![64000, 64999],
            dns_servers: vec!["192.0.2.53".into()],
            updated_by: "someone".into(),
            ..Default::default()
        }
    }

    #[test]
    fn an_edge_change_keeps_every_other_setting() {
        let now = settings();
        let r = edge_request(&now, &["--gateway-nodes", "node-a, node-b"]).unwrap();
        let e = r.edge.as_option().unwrap();
        assert_eq!(e.gateway_nodes, ["node-a", "node-b"]);
        assert_eq!(e.physnet, "uplink");
        assert_eq!(e.external_ip, "192.0.2.50");
        assert_eq!(e.external_pool.as_deref(), Some("192.0.2.64/26"));
        assert!(r.enabled);
        assert_eq!(r.underlay_mtu, Some(1500));
        assert_eq!(r.nat_supernet.as_deref(), Some("10.200.0.0/16"));
        assert_eq!(r.snat_ct_zones, [64000, 64999]);
        assert_eq!(r.dns_servers, ["192.0.2.53"]);

        let r = edge_request(&now, &["--external-ip", "192.0.2.51", "--no-external-pool"]).unwrap();
        let e = r.edge.as_option().unwrap();
        assert_eq!(e.external_ip, "192.0.2.51");
        assert_eq!(e.external_pool, None);
        assert_eq!(e.gateway_nodes, ["node-a"]);
        // Nothing to change is a usage error, not a PUT of the same.
        assert!(edge_request(&now, &[]).is_err());
    }

    #[test]
    fn clearing_the_edge_or_switching_ovn_keeps_the_rest() {
        let now = settings();
        let r = edge_request(&now, &["--clear"]).unwrap();
        assert!(r.edge.as_option().is_none());
        assert!(r.enabled);
        assert_eq!(r.snat_ct_zones, [64000, 64999]);
        assert_eq!(r.dns_servers, ["192.0.2.53"]);
        assert!(edge_request(&now, &["--clear", "--physnet", "x"]).is_err());
        let none = OvnSettings {
            edge: Default::default(),
            ..settings()
        };
        assert!(
            edge_request(&none, &["--clear"])
                .unwrap_err()
                .contains("no shared edge")
        );

        let r = switch_request(&now, false).unwrap();
        assert!(!r.enabled);
        assert_eq!(r.edge.as_option().unwrap().gateway_nodes, ["node-a"]);
        assert_eq!(r.underlay_mtu, Some(1500));
        assert_eq!(r.nat_supernet.as_deref(), Some("10.200.0.0/16"));
        assert!(
            switch_request(&now, true)
                .unwrap_err()
                .contains("already on")
        );
    }

    #[test]
    fn the_ovn_settings_show_the_edge_by_priority() {
        let v = GetOvnSettingsResponse {
            enabled: Some(true),
            source: OvnSettingsSource::OVN_SETTINGS_SOURCE_CLUSTER.into(),
            settings: settings().into(),
            ..Default::default()
        };
        let text = ovn_settings_lines(&v).join("\n");
        assert!(text.contains("settings from the cluster"), "{text}");
        assert!(
            text.contains("gateway nodes:    node-a (by priority)"),
            "{text}"
        );
        assert!(text.contains("VPC router pool:  192.0.2.64/26"), "{text}");
        let lines = node_ovn_lines(
            "node-b",
            &BrIntDatapath::BR_INT_DATAPATH_UNSPECIFIED.into(),
            Some("system"),
            &mapping_words(&own(&[("uplink", "gxbr-up"), ("lan", "gxbr-lan")])),
            "-",
        );
        assert!(lines[1].contains("auto (runs system)"), "{lines:?}");
        assert!(
            lines[2].ends_with("lan=gxbr-lan, uplink=gxbr-up"),
            "{lines:?}"
        );
    }
}
