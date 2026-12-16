//! The cluster family (spec/18-grpc.md §9, G3), the cluster itself: forming,
//! joining and inspecting it (spec/14-clustering.md §5), and OVN as a cluster
//! setting (16-clustering-ui.md §8). `init`, `join`, `leave` and `snapshot` act
//! on the host that receives them. The operations build JSON as the cluster
//! code reports it; `proto_of` turns it into the `glidex.cluster.v1`
//! message (enum names in full, RFC 3339 times).

use super::{Call, ServiceError, ServiceResult};
use crate::authz::{Ent, EntitySet};
use crate::cluster::manage;
use crate::node::NodeRole;
use axum::http::StatusCode;
use glidex_api::proto::glidex::cluster::v1 as pb;
use serde_json::{Value, json};

type Caller = Call;
type ApiErr = ServiceError;

fn err(status: StatusCode, code: &str, message: impl Into<String>) -> ServiceError {
    ServiceError::new(status, code, message)
}

// ---- JSON as the cluster code reports it → proto JSON ---------------------

/// How a field of the cluster code's JSON maps to proto JSON, by its path
/// (`status.phase`; list items don't add a segment, map entries do: `*`).
pub(crate) enum Rule {
    /// Unix seconds → RFC 3339.
    Secs,
    /// Unix milliseconds → RFC 3339.
    Millis,
    /// An enum value → `<PREFIX>_<VALUE IN UPPER SNAKE CASE>`.
    Enum(&'static str),
}

fn upper_snake(s: &str) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if ch.is_ascii_uppercase() && i > 0 && !out.ends_with('_') {
            out.push('_');
        }
        out.push(if ch == '-' {
            '_'
        } else {
            ch.to_ascii_uppercase()
        });
    }
    out
}

fn rfc3339(secs: i64, nanos: u32) -> Option<String> {
    let t = buffa_types::google::protobuf::Timestamp {
        seconds: secs,
        nanos: nanos as i32,
        ..Default::default()
    };
    serde_json::to_value(t).ok()?.as_str().map(String::from)
}

fn normalize(v: &mut Value, path: &str, rules: &[(&str, Rule)]) {
    match v {
        Value::Object(o) => {
            for (k, x) in o.iter_mut() {
                let p = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                normalize(x, &p, rules);
            }
        }
        Value::Array(a) => {
            for x in a {
                normalize(x, path, rules);
            }
        }
        _ => {
            let Some((_, rule)) = rules.iter().find(|(p, _)| *p == path) else {
                return;
            };
            *v = match (rule, &*v) {
                (Rule::Secs, Value::Number(n)) => match n.as_i64().filter(|s| *s != 0) {
                    Some(s) => rfc3339(s, 0).map(Value::String).unwrap_or(Value::Null),
                    None => Value::Null,
                },
                (Rule::Millis, Value::Number(n)) => match n.as_i64() {
                    Some(ms) => rfc3339(
                        ms.div_euclid(1000),
                        (ms.rem_euclid(1000) * 1_000_000) as u32,
                    )
                    .map(Value::String)
                    .unwrap_or(Value::Null),
                    None => Value::Null,
                },
                (Rule::Enum(prefix), Value::String(s)) => {
                    Value::String(format!("{prefix}_{}", upper_snake(s)))
                }
                _ => return,
            };
        }
    }
}

/// The cluster code's JSON as message `T`.
pub(crate) fn proto_of<T: serde::de::DeserializeOwned + Default>(
    mut v: Value,
    rules: &[(&str, Rule)],
) -> ServiceResult<T> {
    normalize(&mut v, "", rules);
    serde_json::from_value(v).map_err(|e| {
        ServiceError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("answer doesn't fit its message: {e}"),
        )
    })
}

/// The rules of a `Node` record (`node.rs`), under `prefix` (`""`, `nodes`).
pub(crate) fn node_rules(prefix: &str) -> Vec<(String, Rule)> {
    let p = |s: &str| {
        if prefix.is_empty() {
            s.to_string()
        } else {
            format!("{prefix}.{s}")
        }
    };
    vec![
        (p("meta.created_at"), Rule::Secs),
        (p("spec.role"), Rule::Enum("NODE_ROLE")),
        (p("spec.br_int_datapath"), Rule::Enum("BR_INT_DATAPATH")),
        (p("spec.drop_spare_files_before"), Rule::Secs),
        (p("status.phase"), Rule::Enum("NODE_PHASE")),
        (p("status.ready"), Rule::Enum("CONDITION_STATUS")),
        (p("status.heartbeat"), Rule::Secs),
        (p("status.features.spare_image_files.mtime"), Rule::Secs),
    ]
}

/// `rules` as `proto_of` takes them.
pub(crate) fn rules(owned: &[(String, Rule)]) -> Vec<(&str, Rule)> {
    owned
        .iter()
        .map(|(p, r)| {
            (
                p.as_str(),
                match r {
                    Rule::Secs => Rule::Secs,
                    Rule::Millis => Rule::Millis,
                    Rule::Enum(e) => Rule::Enum(e),
                },
            )
        })
        .collect()
}

fn cluster_err(e: crate::cluster::ClusterError) -> ApiErr {
    err(StatusCode::CONFLICT, "cluster_error", e.to_string())
}

fn parse_addr(what: &str, v: &Option<String>) -> Result<Option<std::net::SocketAddr>, ApiErr> {
    match v {
        None => Ok(None),
        Some(s) => s.parse().map(Some).map_err(|_| {
            err(
                StatusCode::BAD_REQUEST,
                "invalid",
                format!("{what} must be <ip>:<port>"),
            )
        }),
    }
}

fn parse_ip(v: &Option<String>) -> Result<Option<std::net::IpAddr>, ApiErr> {
    match v {
        None => Ok(None),
        Some(s) => s.parse().map(Some).map_err(|_| {
            err(
                StatusCode::BAD_REQUEST,
                "invalid",
                "tunnel_ip must be an IP address",
            )
        }),
    }
}

pub async fn init(
    call: &Call,
    b: pb::InitClusterRequest,
) -> ServiceResult<pb::InitClusterResponse> {
    let c = call;
    let mut es = EntitySet::new();
    es.host(&crate::authz::node_id());
    c.require(Ent::Host, es)?;
    if !b.force {
        return Err(err(
            StatusCode::CONFLICT,
            "confirmation_required",
            "this turns the host into a cluster of one and re-keys every record; it keeps a backup but can't be undone: confirm with --force",
        ));
    }
    let opts = manage::InitOptions {
        advertise: parse_addr("advertise", &b.advertise)?,
        tunnel_ip: parse_ip(&b.tunnel_ip)?,
        listen: None,
    };
    let cfg = c.app.auth.config.clone();
    let out = manage::init(&c.app.manager.clone(), &cfg, opts)
        .await
        .map_err(cluster_err)?;
    // Role links now name the new cluster.
    c.auth()
        .reload_policies()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    c.set_target("cluster".to_string());
    proto_of(out, &[])
}

fn role_of(r: pb::NodeRole) -> Option<NodeRole> {
    match r {
        pb::NodeRole::NODE_ROLE_SERVER => Some(NodeRole::Server),
        pb::NodeRole::NODE_ROLE_AGENT => Some(NodeRole::Agent),
        pb::NodeRole::NODE_ROLE_UNSPECIFIED => None,
    }
}

const ROLE: &[(&str, Rule)] = &[("role", Rule::Enum("NODE_ROLE"))];

pub async fn join(
    call: &Call,
    b: pb::JoinClusterRequest,
) -> ServiceResult<pb::JoinClusterResponse> {
    let c = call;
    let mut es = EntitySet::new();
    es.host(&crate::authz::node_id());
    c.require(Ent::Host, es)?;
    let server = b.server.parse().map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "invalid",
            "server must be <ip>:<port> of a cluster node (port 8842)",
        )
    })?;
    let opts = manage::JoinOptions {
        server,
        token: b.token,
        role: role_of(b.role.as_known().unwrap_or_default()).unwrap_or(NodeRole::Server),
        advertise: parse_addr("advertise", &b.advertise)?,
        tunnel_ip: parse_ip(&b.tunnel_ip)?,
        name: b.name,
        listen: None,
    };
    let cfg = c.app.auth.config.clone();
    let mut out = manage::join(&c.app.manager.clone(), &cfg, opts)
        .await
        .map_err(cluster_err)?;
    c.auth()
        .reload_policies()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    c.set_target("cluster".to_string());
    if let Some(note) = restart_as_agent(&c.app.manager) {
        out["restart"] = json!(note);
    }
    proto_of(out, ROLE)
}

/// A host that just became an agent comes back in agent mode: an agent has
/// no API of its own (spec/28-host-page.md W5), and this process still
/// serves the standalone one, whose logins the cluster refuses. Under
/// systemd it restarts itself once this answer is out; by hand, it says so.
fn restart_as_agent(m: &std::sync::Arc<crate::state::VmManager>) -> Option<&'static str> {
    m.node_link()?;
    if !crate::restart::supervised() {
        return Some("restart the control plane: it runs as a cluster agent from then on");
    }
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        crate::restart::request("this host is now a cluster agent");
    });
    Some("the control plane restarts as a cluster agent in a moment")
}

/// `gxctl cluster join --import`: join with this host's resources (§5.9). The
/// plan waits for approval on a server; this host works as it is until then.
pub async fn import_join(
    call: &Call,
    b: pb::ImportJoinRequest,
) -> ServiceResult<pb::ImportJoinResponse> {
    let c = call;
    let mut es = EntitySet::new();
    es.host(&crate::authz::node_id());
    c.require(Ent::Host, es)?;
    let server = b.server.parse().map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "invalid",
            "server must be <ip>:<port> of a cluster node (port 8842)",
        )
    })?;
    let opts = manage::ImportOptions {
        server,
        token: b.token,
        advertise: parse_addr("advertise", &b.advertise)?,
        tunnel_ip: parse_ip(&b.tunnel_ip)?,
        name: b.name,
        listen: None,
        wait: std::time::Duration::from_secs(b.wait_secs.unwrap_or(86400)),
    };
    let cfg = c.app.auth.config.clone();
    let m = c.app.manager.clone();
    c.set_target("cluster".to_string());
    c.audit_always();
    tokio::spawn(async move {
        match manage::join_import(&m, &cfg, opts).await {
            Ok(v) => {
                tracing::warn!("import finished: {}", v);
                if let Some(note) = restart_as_agent(&m) {
                    tracing::warn!("{note}");
                }
            }
            Err(e) => tracing::error!("import failed: {}", e),
        }
    });
    Ok(pb::ImportJoinResponse {
        waiting: Some(true),
        message: "the import plan waits for approval on a server: `gxctl node import list`; this host keeps working as it is until then".into(),
        ..Default::default()
    })
}

/// `gxctl cluster rejoin`: come back as the same node (§5.7).
pub async fn rejoin(
    call: &Call,
    b: pb::RejoinClusterRequest,
) -> ServiceResult<pb::RejoinClusterResponse> {
    let c = call;
    let mut es = EntitySet::new();
    es.host(&crate::authz::node_id());
    c.require(Ent::Host, es)?;
    let server = b.server.parse().map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "invalid",
            "server must be <ip>:<port> of a cluster node (port 8842)",
        )
    })?;
    let opts = manage::RejoinOptions {
        server,
        token: b.token,
        node_id: b.node_id,
        advertise: parse_addr("advertise", &b.advertise)?,
        tunnel_ip: parse_ip(&b.tunnel_ip)?,
        listen: None,
    };
    let cfg = c.app.auth.config.clone();
    let mut out = manage::rejoin(&c.app.manager.clone(), &cfg, opts)
        .await
        .map_err(cluster_err)?;
    c.auth()
        .reload_policies()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    c.set_target("cluster".to_string());
    c.audit_always();
    if let Some(note) = restart_as_agent(&c.app.manager) {
        out["restart"] = json!(note);
    }
    proto_of(out, ROLE)
}

/// `gxctl cluster dissolve`: the last node leaves with everything (§5.10).
pub async fn dissolve(
    call: &Call,
    b: pb::DissolveClusterRequest,
) -> ServiceResult<pb::DissolveClusterResponse> {
    let c = call;
    c.require(Ent::Cluster, EntitySet::new())?;
    if !b.force {
        return Err(err(
            StatusCode::CONFLICT,
            "confirmation_required",
            "this ends the cluster and turns this host into a standalone host with everything it held; it keeps a final snapshot: confirm with --force",
        ));
    }
    let cl = require_cluster(c)?;
    c.set_target("cluster".to_string());
    c.audit_always();
    let out = cl
        .dissolve()
        .await
        .map_err(|e| err(StatusCode::CONFLICT, "cluster_error", e.to_string()))?;
    proto_of(out, &[])
}

/// `gxctl cluster leave`: this host's node was removed; go back to standalone.
pub async fn leave(
    call: &Call,
    _req: pb::LeaveClusterRequest,
) -> ServiceResult<pb::LeaveClusterResponse> {
    let c = call;
    let mut es = EntitySet::new();
    es.host(&crate::authz::node_id());
    c.require(Ent::Host, es)?;
    c.set_target("cluster".to_string());
    c.audit_always();
    let out = manage::leave(&c.app.manager.clone())
        .await
        .map_err(cluster_err)?;
    proto_of(out, &[])
}

pub(crate) fn require_cluster(
    c: &Caller,
) -> Result<std::sync::Arc<crate::cluster::Cluster>, ApiErr> {
    c.manager().cluster().ok_or_else(|| {
        err(
            StatusCode::CONFLICT,
            "not_clustered",
            "this host is not part of a cluster: run `gxctl cluster init` or join one",
        )
    })
}

const STATUS: &[(&str, Rule)] = &[
    ("role", Rule::Enum("NODE_ROLE")),
    ("ca.retire_at", Rule::Secs),
    ("ca.started_at", Rule::Secs),
    ("ca.not_after", Rule::Secs),
    ("raft.state", Rule::Enum("RAFT_STATE")),
    ("raft.stalled_since", Rule::Secs),
    ("nodes.role", Rule::Enum("NODE_ROLE")),
    ("nodes.phase", Rule::Enum("NODE_PHASE")),
    ("nodes.ready", Rule::Enum("CONDITION_STATUS")),
    ("nodes.cert.not_after", Rule::Secs),
];

/// The cluster code's status JSON as the message.
pub(crate) fn status_pb(v: Value) -> ServiceResult<pb::GetClusterStatusResponse> {
    proto_of(v, STATUS)
}

pub async fn status(
    call: &Call,
    req: pb::GetClusterStatusRequest,
) -> ServiceResult<pb::GetClusterStatusResponse> {
    let c = call;
    c.require(Ent::Cluster, EntitySet::new())?;
    let mut v = match c.manager().cluster() {
        Some(cl) => {
            let mut v = manage::status_of(&cl);
            // Port checks open connections to every node: opt in (`?ports=true`).
            if req.ports {
                v["ports"] = json!(manage::port_checks(&cl, c.manager().ovn_enabled()).await);
            }
            v["clustered"] = json!(true);
            v
        }
        None => {
            json!({ "clustered": false, "nodes": c.manager().nodes().list().unwrap_or_default().iter().map(|n| json!({ "id": n.meta.id, "name": n.spec.name, "role": n.spec.role, "phase": n.status.phase })).collect::<Vec<_>>() })
        }
    };
    // Operations that need a look (spec/34-operations.md D13), on a
    // standalone host as on a server. An agent has no operations table.
    if !c.manager().is_agent()
        && let Some(slow) = crate::service::operation::slow_status(c.manager())
    {
        v["slow_operations"] = slow;
    }
    proto_of(v, STATUS)
}

pub async fn create_token(
    call: &Call,
    b: pb::CreateJoinTokenRequest,
) -> ServiceResult<pb::CreateJoinTokenResponse> {
    let c = call;
    c.require(Ent::Cluster, EntitySet::new())?;
    let cl = require_cluster(c)?;
    let ttl = b.ttl_secs.unwrap_or(3600).clamp(60, 7 * 86400);
    let role = role_of(b.role.as_known().unwrap_or_default()).unwrap_or(NodeRole::Agent);
    let by = c.actor();
    let token = manage::join_token(&cl, role, ttl, b.allow_import, &by)
        .await
        .map_err(cluster_err)?;
    c.set_target("join-token".to_string());
    let servers: Vec<String> = crate::node::NodeStore::new(cl.db.clone())
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| n.spec.role == NodeRole::Server && !n.status.phase.is_tombstone())
        .filter_map(|n| n.status.advertise.map(|a| a.to_string()))
        .collect();
    proto_of(
        json!({ "token": token, "role": role, "ttl_secs": ttl, "servers": servers, "ca_fingerprint": cl.signing_fp() }),
        ROLE,
    )
}

pub async fn promote(
    call: &Call,
    b: pb::PromoteNodesRequest,
) -> ServiceResult<pb::PromoteNodesResponse> {
    let c = call;
    c.require(Ent::Cluster, EntitySet::new())?;
    let cl = require_cluster(c)?;
    let out = manage::promote(&cl, &b.nodes, b.force)
        .await
        .map_err(cluster_err)?;
    c.set_target("cluster".to_string());
    proto_of(out, &[])
}

/// `gxctl cluster transfer-leader [<node>]` (spec/14-clustering.md D38).
pub async fn transfer_leader(
    call: &Call,
    b: pb::TransferLeaderRequest,
) -> ServiceResult<pb::TransferLeaderResponse> {
    let c = call;
    c.require(Ent::Cluster, EntitySet::new())?;
    let cl = require_cluster(c)?;
    let to = Some(b.node.as_str()).filter(|n| !n.is_empty());
    let out = crate::cluster::transfer::transfer_leader(&cl, to)
        .await
        .map_err(cluster_err)?;
    c.set_target("cluster".to_string());
    proto_of(out, &[])
}

/// `gxctl cluster rotate-ca [--grace <secs>]` (§12.5).
pub async fn rotate_ca(call: &Call, b: pb::RotateCaRequest) -> ServiceResult<pb::RotateCaResponse> {
    let c = call;
    c.require(Ent::Cluster, EntitySet::new())?;
    let cl = require_cluster(c)?;
    c.set_target("cluster".to_string());
    c.audit_always();
    let out = cl
        .rotate_ca(b.grace_secs, &c.actor())
        .await
        .map_err(cluster_err)?;
    let mut r: pb::RotateCaResponse = proto_of(out.answer, &[("retire_at", Rule::Secs)])?;
    // The operation that follows it (spec/34-operations.md D37): new, or
    // the one running, which follows this new CA from now on (O19).
    if let Some((op, new)) = &out.operation {
        super::operation::started(c, op, *new);
        r.operation = super::operation::op_pb(op).into();
        c.manager().operations().wake();
    }
    Ok(r)
}

/// Rotate the secrets key that wraps the directories' data keys (spec/
/// 19-tenancy.md §13). A cluster's leader hands the new key to every server
/// first; a standalone host rotates its own.
pub async fn rotate_secrets_key(
    call: &Call,
    _req: pb::RotateSecretsKeyRequest,
) -> ServiceResult<pb::RotateSecretsKeyResponse> {
    let c = call;
    c.require(Ent::Cluster, EntitySet::new())?;
    c.set_target("cluster".to_string());
    c.audit_always();
    if let Some(cl) = c.manager().cluster() {
        return proto_of(cl.rotate_secrets_key().await.map_err(cluster_err)?, &[]);
    }
    use crate::cluster::runtime::SecretsKey;
    let s = c.auth();
    let refused = |m: String| err(StatusCode::CONFLICT, "conflict", m);
    s.can_rotate().map_err(refused)?;
    let (current, _) = s.kek();
    let new = zeroize::Zeroizing::new(crate::auth::random_bytes(
        crate::directory::secrets::KEK_LEN,
    ));
    s.install_kek(&new, Some(&current)).map_err(refused)?;
    let rewrapped = s.rewrap().map_err(refused)?;
    proto_of(
        json!({ "kek_id": s.kek_id(), "servers": 1, "rewrapped": rewrapped }),
        &[],
    )
}

// ---- OVN as a cluster setting (spec/16-clustering-ui.md §8a) -----------------

/// Why a node can't take part in OVN yet, if it can't.
fn ovn_missing(n: &crate::node::Node) -> Option<String> {
    if n.status.versions.ovn.is_none() {
        return Some("OVN is not installed (ovn-controller)".into());
    }
    if n.spec.role == NodeRole::Server && !n.status.features.ovn_central {
        return Some("OVN's central part is not installed (ovn-northd)".into());
    }
    None
}

/// What `GET /cluster/settings/ovn` answers to someone who may read the cluster.
fn ovn_view(c: &Caller) -> Value {
    let m = c.manager();
    let settings = m.ovn_settings();
    let source = if settings.is_some() {
        "cluster"
    } else if m.ovn.load().enabled {
        "file"
    } else {
        "none"
    };
    let shown = settings
        .clone()
        .unwrap_or_else(|| crate::ovn_settings::OvnSettings::from_file(&m.ovn.load()));
    let all = m.nodes().list().unwrap_or_default();
    let northd = crate::node::cluster_northd_ovn(&all);
    let nodes: Vec<serde_json::Value> = all
        .into_iter()
        .filter(|n| !n.status.phase.is_tombstone())
        .map(|n| json!({ "id": n.meta.id, "name": n.spec.name, "role": n.spec.role, "ovn_version": n.status.versions.ovn, "ovn_central": n.status.features.ovn_central, "missing": ovn_missing(&n), "outdated": crate::node::ovn_outdated(&n, northd.as_deref()) }))
        .collect();
    // By id and name: names repeat across tenants (spec/19-tenancy.md D24).
    let cluster_networks: Vec<Value> = m
        .networks_list()
        .into_iter()
        .filter(|n| n.scope == crate::network::NetworkScope::Cluster)
        .map(|n| json!({ "id": n.id, "name": n.name }))
        .collect();
    json!({ "enabled": m.ovn_enabled(), "edge": m.ovn.load().edge.is_some(), "vpc_pool": vpc_pool(c), "clustered": m.cluster().is_some(), "source": source, "settings": shown, "nodes": nodes, "cluster_networks": cluster_networks })
}

const OVN_VIEW: &[(&str, Rule)] = &[
    ("source", Rule::Enum("OVN_SETTINGS_SOURCE")),
    ("settings.updated_at", Rule::Secs),
    ("nodes.role", Rule::Enum("NODE_ROLE")),
];

/// `GET /cluster/settings/ovn`: whether the cluster runs on OVN (anyone signed
/// in: the network form needs it), and the options and node readiness (with
/// `readCluster`).
pub fn get_ovn_settings(
    call: &Call,
    _req: pb::GetOvnSettingsRequest,
) -> ServiceResult<pb::GetOvnSettingsResponse> {
    let c = call;
    if c.allowed("readCluster", Ent::Cluster, EntitySet::new()) {
        return proto_of(ovn_view(c), OVN_VIEW);
    }
    // Whether NAT networks can span the nodes, and whether a project's own
    // router can reach outside, are no secret: forms need them.
    proto_of(
        json!({ "enabled": c.manager().ovn_enabled(), "edge": c.manager().ovn.load().edge.is_some(), "vpc_pool": vpc_pool(c) }),
        &[],
    )
}

/// Whether VPC routers can have an external address: the edge has a pool.
fn vpc_pool(c: &Caller) -> bool {
    c.manager()
        .ovn
        .load()
        .edge
        .as_ref()
        .is_some_and(|e| e.external_pool.is_some())
}

fn invalid(m: impl Into<String>) -> ServiceError {
    ServiceError::new(StatusCode::BAD_REQUEST, "invalid", m)
}

fn edge_of(e: &pb::Edge) -> ServiceResult<crate::cluster::config::EdgeConfig> {
    let ip = |what: &str, s: &str| {
        s.parse()
            .map_err(|_| invalid(format!("edge.{what}: {s:?} is not an IP address")))
    };
    Ok(crate::cluster::config::EdgeConfig {
        physnet: e.physnet.clone(),
        external_cidr: e.external_cidr.clone(),
        gateway: ip("gateway", &e.gateway)?,
        external_ip: ip("external_ip", &e.external_ip)?,
        external_pool: e.external_pool.clone(),
        gateway_nodes: e.gateway_nodes.clone(),
    })
}

/// `PUT /cluster/settings/ovn` (`configureOvn`): turn OVN on or off for the
/// whole cluster and set its options. Every node follows without a restart.
pub async fn put_ovn_settings(
    call: &Call,
    b: pb::PutOvnSettingsRequest,
) -> ServiceResult<pb::PutOvnSettingsResponse> {
    let c = call;
    let zones = match b.snat_ct_zones.as_slice() {
        [] => None,
        [a, z] => Some((
            u16::try_from(*a).map_err(|_| invalid("snat_ct_zones: out of range"))?,
            u16::try_from(*z).map_err(|_| invalid("snat_ct_zones: out of range"))?,
        )),
        _ => return Err(invalid("snat_ct_zones is [first, last]")),
    };
    let dns_servers = b
        .dns_servers
        .iter()
        .map(|s| {
            s.parse()
                .map_err(|_| invalid(format!("dns_servers: {s:?} is not an IP address")))
        })
        .collect::<ServiceResult<Vec<std::net::IpAddr>>>()?;
    let edge = b.edge.as_option().map(edge_of).transpose()?;
    let underlay_mtu = b
        .underlay_mtu
        .map(|m| u16::try_from(m).map_err(|_| invalid("underlay_mtu: out of range")))
        .transpose()?;
    c.require(Ent::Cluster, EntitySet::new())?;
    c.set_target("cluster:ovn".to_string());
    c.audit_always();
    let m = c.manager();
    if m.cluster().is_none() {
        return Err(err(
            StatusCode::CONFLICT,
            "not_clustered",
            "OVN runs cluster networks: make this host a cluster first",
        ));
    }
    let nodes: Vec<crate::node::Node> = m
        .nodes()
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| !n.status.phase.is_tombstone())
        .collect();
    let next = crate::ovn_settings::OvnSettings {
        enabled: b.enabled,
        underlay_mtu,
        nat_supernet: b.nat_supernet.filter(|s| !s.trim().is_empty()),
        edge,
        snat_ct_zones: zones,
        dns_servers,
        updated_by: c.actor(),
        updated_at: crate::tenancy::now(),
    };
    next.validate(|w| nodes.iter().any(|n| n.meta.id == w || n.spec.name == w))
        .map_err(|m| err(StatusCode::BAD_REQUEST, "invalid", m))?;
    if let (true, Some(e)) = (next.enabled, &next.edge) {
        crate::service::node::check_gateway_nodes(&nodes, &e.gateway_nodes, &e.physnet)
            .map_err(|m| err(StatusCode::CONFLICT, "gateway_not_ready", m))?;
    }
    if next.enabled {
        let missing: Vec<String> = nodes
            .iter()
            .filter_map(|n| ovn_missing(n).map(|why| format!("{}: {why}", n.spec.name)))
            .collect();
        if !missing.is_empty() {
            return Err(err(
                StatusCode::CONFLICT,
                "ovn_not_installed",
                format!(
                    "every node needs OVN first (run `sudo glidex-install --ovn` there): {}",
                    missing.join("; ")
                ),
            ));
        }
    } else {
        let nets: Vec<String> = m
            .networks_list()
            .into_iter()
            .filter(|n| n.scope == crate::network::NetworkScope::Cluster)
            .map(|n| n.name)
            .collect();
        if !nets.is_empty() {
            return Err(err(
                StatusCode::CONFLICT,
                "cluster_networks_exist",
                format!("delete the cluster networks first: {}", nets.join(", ")),
            ));
        }
    }
    crate::ovn_settings::write(&m.database(), &next).map_err(|e| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "persistence_error",
            e.to_string(),
        )
    })?;
    m.apply_ovn_settings();
    proto_of(ovn_view(c), OVN_VIEW)
}

const PCI_VIEW: &[(&str, Rule)] = &[
    ("source", Rule::Enum("PCI_SETTINGS_SOURCE")),
    ("settings.updated_at", Rule::Secs),
];

/// The pools and grants in force and where they come from.
fn pci_view(c: &Caller) -> Value {
    let m = c.manager();
    let (source, settings) = match m.pci_settings() {
        Some(s) => ("cluster", s),
        None => (
            "file",
            crate::pci_settings::PciSettings {
                pools: m.defined_pools().to_vec(),
                allow: m.pci_grants().to_vec(),
                ..Default::default()
            },
        ),
    };
    let mut shown = serde_json::to_value(&settings).unwrap_or_default();
    if settings.updated_at == 0 {
        shown.as_object_mut().map(|o| o.remove("updated_at"));
    }
    json!({ "source": source, "settings": shown })
}

/// `GET /cluster/settings/pci` (`readCluster`): the device pools and grants
/// (spec/22-host-topology.md H20).
pub fn get_pci_settings(
    call: &Call,
    _req: pb::GetPciSettingsRequest,
) -> ServiceResult<pb::GetPciSettingsResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    proto_of(pci_view(call), PCI_VIEW)
}

fn pool_match_of(m: &pb::PciPoolMatch) -> crate::config::PoolMatch {
    crate::config::PoolMatch {
        vendor_id: m.vendor_id.clone(),
        device_id: m.device_id.clone(),
        class_code: m.class_code.clone(),
        addresses: m.addresses.clone(),
        vf_of: m.vf_of.as_option().map(|v| Box::new(pool_match_of(v))),
    }
}

fn pool_of(p: &pb::PciPoolSpec) -> ServiceResult<crate::config::PciPool> {
    let per_device = p
        .per_device
        .as_option()
        .map(|d| {
            let cpu_policy = match d.cpu_policy.as_deref() {
                None | Some("") => None,
                Some("shared") => Some(crate::models::CpuPolicy::Shared),
                Some("dedicated") => Some(crate::models::CpuPolicy::Dedicated),
                Some(o) => {
                    return Err(invalid(format!(
                        "pool {}: per_device.cpu_policy {o:?} is shared or dedicated",
                        p.name
                    )));
                }
            };
            Ok(crate::config::PerDevice {
                vcpus: d.vcpus,
                memory_mib: d.memory_mib,
                hugepages: d.hugepages,
                cpu_policy,
            })
        })
        .transpose()?;
    Ok(crate::config::PciPool {
        name: p.name.trim().to_string(),
        class: p.class.clone().filter(|c| !c.trim().is_empty()),
        matches: p.r#match.as_option().map(pool_match_of).unwrap_or_default(),
        nodes: p.nodes.clone(),
        prepare: p.prepare,
        per_device,
        bar_mib: p.bar_mib.map(u64::from),
        power_save: p.power_save.unwrap_or(true),
        switch_p2p: p.switch_p2p.unwrap_or(false),
    })
}

/// `PUT /cluster/settings/pci` (`configurePciPools`): replace the device
/// pools and grants. Every server follows without a restart. A pool VMs
/// or tenant pools still name can't go.
pub async fn put_pci_settings(
    call: &Call,
    b: pb::PutPciSettingsRequest,
) -> ServiceResult<pb::PutPciSettingsResponse> {
    let c = call;
    let pools = b
        .pools
        .iter()
        .map(pool_of)
        .collect::<ServiceResult<Vec<_>>>()?;
    let allow: Vec<crate::config::PciGrant> = b
        .allow
        .iter()
        .map(|g| crate::config::PciGrant {
            bdf: g.bdf.clone().filter(|s| !s.trim().is_empty()),
            pool: g.pool.clone().filter(|s| !s.trim().is_empty()),
            projects: g.projects.clone(),
            tenants: g.tenants.clone(),
            node: g.node.clone().filter(|s| !s.trim().is_empty()),
        })
        .collect();
    let next = crate::config::PciConfig {
        pools,
        allow,
        ..Default::default()
    };
    next.check().map_err(invalid)?;
    c.require(Ent::Cluster, EntitySet::new())?;
    c.set_target("cluster:pci".to_string());
    c.audit_always();
    let m = c.manager();
    let ambiguous = m.ambiguous_grant_names(&next.allow);
    if !ambiguous.is_empty() {
        return Err(invalid(crate::state::ambiguous_grant_message(
            "allow", &ambiguous,
        )));
    }
    // A pool still in force afterwards: defined, or discovered over the
    // nodes once these pools apply (spec/22-host-topology.md H21).
    let still = crate::pci_discovery::discover(&next.pools, &m.nodes().list().unwrap_or_default());
    let kept = |name: &str| {
        next.pools.iter().any(|p| p.name == name) || still.iter().any(|p| p.name == name)
    };
    let mut users: Vec<String> = m
        .list_vms()
        .await
        .iter()
        .filter_map(|vm| {
            let cfg = vm.config();
            let gone = cfg
                .devices
                .iter()
                .map(|d| d.pool.as_str())
                .chain(cfg.gpus.as_ref().map(|g| g.pool.as_str()))
                .find(|p| !kept(p))?;
            Some(format!("VM {} ({gone})", vm.name))
        })
        .collect();
    users.extend(
        c.auth()
            .tenants
            .all_device_pools()
            .unwrap_or_default()
            .into_iter()
            .filter(|t| !kept(&t.from))
            .map(|t| format!("tenant pool {} ({})", t.name, t.from)),
    );
    if !users.is_empty() {
        users.sort();
        return Err(err(
            StatusCode::CONFLICT,
            "pool_in_use",
            format!(
                "these still ask for a pool this removes or renames: {}",
                users.join(", ")
            ),
        ));
    }
    let s = crate::pci_settings::PciSettings {
        pools: next.pools,
        allow: next.allow,
        updated_by: c.actor(),
        updated_at: crate::tenancy::now(),
    };
    crate::pci_settings::write(&m.database(), &s).map_err(|e| {
        err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "persistence_error",
            e.to_string(),
        )
    })?;
    m.apply_pci_settings();
    proto_of(pci_view(c), PCI_VIEW)
}

// ---- the images' home (spec/36-image-service.md I6) -----------------------

const IMAGE_VIEW: &[(&str, Rule)] = &[("settings.updated_at", Rule::Secs)];

fn image_settings_view(m: &crate::state::VmManager) -> Value {
    let s = crate::image_settings::read(&m.database());
    let home = s.home.clone().unwrap_or_default();
    let home_name = s
        .home
        .as_deref()
        .and_then(|id| {
            crate::datastore::record::find(&m.database(), id)
                .ok()
                .flatten()
        })
        .map(|d| d.name)
        .unwrap_or_default();
    let mut v = json!({ "home": home, "home_name": home_name, "updated_by": s.updated_by,
                        "cache_idle_days": s.idle_days() });
    if s.updated_at != 0 {
        v["updated_at"] = json!(s.updated_at);
    }
    json!({ "settings": v })
}

/// `GET /cluster/settings/images` (`readCluster`): the images' home.
pub fn get_image_settings(
    call: &Call,
    _req: pb::GetImageSettingsRequest,
) -> ServiceResult<pb::GetImageSettingsResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    proto_of(image_settings_view(call.manager()), IMAGE_VIEW)
}

/// `PUT /cluster/settings/images` (`configureImages`): set the images'
/// home, a shared-dir or hyperstor datastore by id or name, or clear it,
/// and `cache_idle_days` when given (I17). A home is for a cluster.
pub async fn put_image_settings(
    call: &Call,
    b: pb::PutImageSettingsRequest,
) -> ServiceResult<pb::PutImageSettingsResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    call.set_target("cluster:images".to_string());
    call.audit_always();
    let m = call.manager();
    let key = b.home.trim();
    let home = if key.is_empty() {
        None
    } else {
        if m.cluster().is_none() {
            return Err(invalid(
                "the images' home is for a cluster: every node fills its copies from it",
            ));
        }
        let ds = crate::datastore::record::find(&m.database(), key)
            .map_err(|e| {
                err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "persistence_error",
                    e.to_string(),
                )
            })?
            .ok_or_else(|| {
                err(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    format!("no datastore {key}"),
                )
            })?;
        Some(ds.id)
    };
    use crate::image_settings::MAX_IDLE_DAYS;
    let cache_idle_days = match b.cache_idle_days {
        Some(d) if !(1..=MAX_IDLE_DAYS).contains(&d) => {
            return Err(invalid(format!(
                "cache_idle_days must be 1 to {MAX_IDLE_DAYS}"
            )));
        }
        Some(d) => Some(d),
        None => crate::image_settings::read(&m.database()).cache_idle_days,
    };
    let s = crate::image_settings::ImageClusterSettings {
        home,
        cache_idle_days,
        updated_by: call.actor(),
        updated_at: crate::tenancy::now(),
    };
    crate::image_settings::write(&m.database(), &s).map_err(|e| {
        use crate::datastore::record::DatastoreError as E;
        match e {
            E::NotFound(k) => err(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("no datastore {k}"),
            ),
            E::Invalid(m) => invalid(m),
            e => err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "persistence_error",
                e.to_string(),
            ),
        }
    })?;
    proto_of(image_settings_view(m), IMAGE_VIEW)
}

/// `GET /cluster/settings/ovn/edge-defaults` (spec/16-clustering-ui.md §8a): a
/// shared edge that should work for this cluster, from what the nodes
/// report, and notes on what couldn't be worked out. Nothing is written.
pub fn edge_defaults(
    call: &Call,
    _req: pb::GetEdgeDefaultsRequest,
) -> ServiceResult<pb::GetEdgeDefaultsResponse> {
    let c = call;
    c.require_action("readCluster", Ent::Cluster, EntitySet::new(), &[])?;
    let nodes: Vec<crate::node::Node> = c
        .manager()
        .nodes()
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter(|n| !n.status.phase.is_tombstone())
        .collect();
    proto_of(suggest_edge(&nodes), &[])
}

// ---- OVN views (spec/16-clustering-ui.md §8, §8b) ----------------------------

/// `GET /cluster/ovn`: the OVN databases, chassis and gateways.
pub async fn ovn_overview(
    call: &Call,
    _req: pb::GetOvnOverviewRequest,
) -> ServiceResult<pb::GetOvnOverviewResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    let mut v = call
        .manager()
        .ovn_overview()
        .await
        .map_err(|e| ServiceError::from(crate::api::error_to_response(e)))?;
    // `nb_cfg_timestamp` (ms) is `nb_cfg_at`, a time.
    if let Some(cs) = v.get_mut("chassis").and_then(|c| c.as_array_mut()) {
        for c in cs {
            if let Some(o) = c.as_object_mut()
                && let Some(t) = o.remove("nb_cfg_timestamp")
            {
                o.insert("nb_cfg_at".into(), t);
            }
        }
    }
    proto_of(v, &[("chassis.nb_cfg_at", Rule::Millis)])
}

/// `GET /cluster/ovn/tunnels`: each live node's tunnels.
pub async fn ovn_tunnels(
    call: &Call,
    _req: pb::GetOvnTunnelsRequest,
) -> ServiceResult<pb::GetOvnTunnelsResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    let v = call.manager().ovn_tunnels().await;
    proto_of(v, &[("nodes.tunnels.state", Rule::Enum("TUNNEL_STATE"))])
}

/// The suggestion itself (pure, for tests).
pub fn suggest_edge(nodes: &[crate::node::Node]) -> Value {
    use std::collections::BTreeMap;
    use std::net::Ipv4Addr;
    let mut notes: Vec<String> = Vec::new();
    // The physical network most nodes map; "uplink" when none does.
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for n in nodes {
        for p in n.status.features.physnets.keys() {
            *count.entry(p.as_str()).or_default() += 1;
        }
    }
    let physnet = count
        .iter()
        .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
        .map(|(p, _)| p.to_string());
    if physnet.is_none() {
        notes.push("No node maps a physical network yet: on a node's page, map one (e.g. uplink) to a bridge that has the uplink NIC.".into());
    }
    let physnet = physnet.unwrap_or_else(|| "uplink".to_string());
    // Gateway nodes: those that map it and run br-int on the kernel datapath, servers first.
    let mapping: Vec<&crate::node::Node> = nodes
        .iter()
        .filter(|n| n.status.features.physnets.contains_key(&physnet))
        .collect();
    let mut gateways: Vec<&crate::node::Node> = mapping
        .iter()
        .copied()
        .filter(|n| n.wanted_br_int() == "system")
        .collect();
    gateways.sort_by(|a, b| {
        (a.spec.role != NodeRole::Server)
            .cmp(&(b.spec.role != NodeRole::Server))
            .then(a.spec.name.cmp(&b.spec.name))
    });
    gateways.truncate(3);
    for n in mapping.iter().filter(|n| n.wanted_br_int() != "system") {
        notes.push(format!("{} maps {physnet} but runs br-int on the userspace datapath; set it to kernel on its page to make it a gateway node.", n.spec.name));
    }
    if gateways.is_empty() && !mapping.is_empty() {
        notes.push("No node can carry the edge yet (see above).".into());
    }
    // The LAN: from the host address an uplink moved onto the mapped bridge.
    let lan = gateways.iter().chain(mapping.iter()).find_map(|n| {
        let bridge = n.status.features.physnets.get(&physnet)?;
        let a = n.status.features.bridge_addrs.get(bridge)?;
        let (ip, prefix) = a.address.split_once('/')?;
        let (ip, prefix): (Ipv4Addr, u8) = (ip.parse().ok()?, prefix.parse().ok()?);
        Some((
            ip,
            prefix,
            a.gateway.clone(),
            n.spec.name.clone(),
            bridge.clone(),
        ))
    });
    let (mut cidr, mut gateway, mut external_ip, mut external_pool) =
        (String::new(), String::new(), String::new(), String::new());
    match &lan {
        Some((ip, prefix, gw, from, bridge)) if *prefix <= 30 => {
            let mask: u32 = if *prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
            let net = u32::from(*ip) & mask;
            let broadcast = net | !mask;
            cidr = format!("{}/{}", Ipv4Addr::from(net), prefix);
            match gw {
                Some(g) => gateway = g.clone(),
                None => notes.push(format!("{from}'s {bridge} has no default gateway: fill in the LAN's router.")),
            }
            // The highest host address nothing here uses (nodes, the gateway).
            let mut taken: Vec<u32> = vec![u32::from(*ip)];
            if let Ok(g) = gateway.parse::<Ipv4Addr>() {
                taken.push(u32::from(g));
            }
            for n in nodes {
                for a in n.status.features.bridge_addrs.values() {
                    if let Some(Ok(x)) = a.address.split('/').next().map(|s| s.parse::<Ipv4Addr>()) {
                        taken.push(u32::from(x));
                    }
                }
                for x in [n.status.advertise.map(|a| a.ip()), n.status.tunnel_ip].into_iter().flatten() {
                    if let std::net::IpAddr::V4(v4) = x {
                        taken.push(u32::from(v4));
                    }
                }
            }
            if let Some(free) = (net + 1..broadcast).rev().find(|h| !taken.contains(h)) {
                external_ip = Ipv4Addr::from(free).to_string();
                notes.push(format!("The edge address {external_ip} is a guess (the highest address no node uses): make sure no other device on {cidr} has it."));
                taken.push(free);
            }
            // VPC routers' addresses: the highest /29 (8 addresses) nothing
            // here uses, on a LAN big enough to spare one.
            if *prefix <= 26 {
                let block = (net..broadcast).step_by(8).rev().find(|b| b + 7 <= broadcast && *b != net && b + 7 != broadcast && !taken.iter().any(|t| (*b..=b + 7).contains(t)));
                if let Some(b) = block {
                    external_pool = format!("{}/29", Ipv4Addr::from(b));
                    notes.push(format!("The pool for VPC routers {external_pool} is a guess too: its 8 addresses must be free on {cidr}, ideally outside its DHCP range."));
                }
            }
        }
        Some((_, prefix, _, from, bridge)) => notes.push(format!("{from}'s {bridge} is on a /{prefix}: too small for an edge address; fill in the LAN.")),
        None if !mapping.is_empty() => notes.push(format!(
            "No node carries the host's address on its {physnet} bridge, so the LAN isn't known: add the uplink with \"move the host's address\", or fill in the external network, gateway and edge address."
        )),
        None => {}
    }
    let complete = !physnet.is_empty()
        && !gateways.is_empty()
        && !cidr.is_empty()
        && !gateway.is_empty()
        && !external_ip.is_empty();
    json!({
        "edge": {
            "physnet": physnet, "external_cidr": cidr, "gateway": gateway, "external_ip": external_ip,
            "external_pool": (!external_pool.is_empty()).then_some(external_pool), "gateway_nodes": gateways.iter().map(|n| n.spec.name.clone()).collect::<Vec<_>>(),
        },
        "complete": complete,
        "notes": notes,
    })
}

#[cfg(test)]
mod edge_tests {
    use super::suggest_edge;
    use crate::node::{BridgeAddr, Node, NodeRole, NodeSpec};

    fn node(
        name: &str,
        role: NodeRole,
        mapped: bool,
        dpdk: bool,
        addr: Option<(&str, Option<&str>)>,
    ) -> Node {
        let mut n = Node::new(
            name,
            NodeSpec {
                name: name.into(),
                role,
                unschedulable: false,
                labels: Default::default(),
                br_int_datapath: Default::default(),
                bridge_mappings: Default::default(),
                drop_spare_files_before: None,
                cordoned_devices: Default::default(),
            },
        );
        if mapped {
            n.status
                .features
                .physnets
                .insert("uplink".into(), "gxbr-up".into());
        }
        n.status.features.dpdk = dpdk;
        if let Some((a, gw)) = addr {
            n.status.features.bridge_addrs.insert(
                "gxbr-up".into(),
                BridgeAddr {
                    address: a.into(),
                    gateway: gw.map(String::from),
                },
            );
        }
        n
    }

    #[test]
    fn the_edge_comes_from_the_mapped_bridges_address() {
        let nodes = vec![
            node(
                "h2",
                NodeRole::Agent,
                true,
                true,
                Some(("192.0.2.11/24", Some("192.0.2.1"))),
            ),
            node(
                "h1",
                NodeRole::Server,
                true,
                false,
                Some(("192.0.2.10/24", Some("192.0.2.1"))),
            ),
            node("h3", NodeRole::Agent, false, false, None),
        ];
        let v = suggest_edge(&nodes);
        let e = &v["edge"];
        assert_eq!(e["physnet"], "uplink");
        assert_eq!(e["external_cidr"], "192.0.2.0/24");
        assert_eq!(e["gateway"], "192.0.2.1");
        assert_eq!(
            e["external_ip"], "192.0.2.254",
            "the highest address no node uses"
        );
        // .248/29 holds the edge address and the broadcast: the next /29 down.
        assert_eq!(e["external_pool"], "192.0.2.240/29");
        assert_eq!(
            e["gateway_nodes"],
            serde_json::json!(["h1"]),
            "h2 runs br-int on userspace (DPDK)"
        );
        assert_eq!(v["complete"], true);
        let notes = v["notes"].to_string();
        assert!(
            notes.contains("h2 maps uplink but runs br-int on the userspace datapath"),
            "{notes}"
        );
        assert!(notes.contains("is a guess"), "{notes}");
    }

    #[test]
    fn without_a_mapping_it_says_what_to_do_first() {
        let v = suggest_edge(&[node("h1", NodeRole::Server, false, false, None)]);
        assert_eq!(v["edge"]["physnet"], "uplink");
        assert_eq!(v["complete"], false);
        assert!(
            v["notes"]
                .to_string()
                .contains("No node maps a physical network"),
            "{v}"
        );
        // Mapped but the address was never moved onto the bridge: the LAN is unknown.
        let v = suggest_edge(&[node("h1", NodeRole::Server, true, false, None)]);
        assert_eq!(v["edge"]["gateway_nodes"], serde_json::json!(["h1"]));
        assert_eq!(v["edge"]["external_cidr"], "");
        assert!(v["notes"].to_string().contains("LAN isn't known"), "{v}");
    }
}
