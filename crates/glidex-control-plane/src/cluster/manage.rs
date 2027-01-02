//! Cluster lifecycle (spec/14-clustering.md §5): init, join, status, promote,
//! snapshots and recovery.

use super::config::ClusterConfig;
use super::identity::{Files, Identity};
use super::net::{self, PeerClient};
use super::pki::{self, Ca, NodeKey};
use super::raft::raft_id_of;
use super::runtime::{Cluster, ClusterError};
use super::server::{JoinRequest, JoinResponse};
use super::tokens::{self, TokenKind};
use crate::node::{Node, NodeRole, NodeSpec, NodeStore};
use crate::state::VmManager;
use crate::store::{Db, Origin, TableId};
use bytes::Bytes;
use glidex_raftstore::openraft::async_runtime::WatchReceiver;
use redb::ReadableTable;
use serde_json::{Value, json};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

fn other(e: impl std::fmt::Display) -> ClusterError {
    ClusterError::Other(e.to_string())
}

/// The address other nodes will use for this one: what was asked for, else
/// the configured one, else the listen address if it names a host, else the
/// first non-loopback address of this host.
pub fn resolve_advertise(
    requested: Option<SocketAddr>,
    cfg: &ClusterConfig,
) -> Result<SocketAddr, ClusterError> {
    if let Some(a) = requested.or(cfg.advertise) {
        return Ok(a);
    }
    if !cfg.listen.ip().is_unspecified() {
        return Ok(cfg.listen);
    }
    let ip = glidex_tls::interface_ips()
        .ok()
        .and_then(|v| {
            v.into_iter()
                .find(|i| !i.is_loopback() && !i.is_unspecified() && i.is_ipv4())
        })
        .ok_or_else(|| {
            other("cannot tell which address other nodes should use: pass --advertise <ip:port>")
        })?;
    Ok(SocketAddr::new(ip, cfg.listen.port()))
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

pub struct InitOptions {
    pub advertise: Option<SocketAddr>,
    pub tunnel_ip: Option<IpAddr>,
    /// Where the node API binds; default `cluster.listen`.
    pub listen: Option<SocketAddr>,
}

/// Re-key a node's records from `from` to `to` in one write: its VMs'
/// placement, its disks, its node networks and its `nodes` record. Used by
/// init (`local` → the new node id) and as its own inverse.
pub fn rekey_node(
    db: &Db,
    from: &str,
    to: &str,
    new_node: Option<Node>,
) -> Result<(), ClusterError> {
    db.write(Origin::Migration, |tx| -> Result<(), ClusterError> {
        let fix = |table: TableId, f: &dyn Fn(&mut Value) -> bool| -> Result<(), ClusterError> {
            let mut t = tx.open_table(table.definition()).map_err(other)?;
            let mut changed = Vec::new();
            for r in t.iter().map_err(other)? {
                let (k, v) = r.map_err(other)?;
                if let Ok(mut j) = serde_json::from_slice::<Value>(v.value())
                    && f(&mut j)
                {
                    changed.push((
                        k.value().to_string(),
                        serde_json::to_vec(&j).map_err(other)?,
                    ));
                }
            }
            for (k, v) in changed {
                t.insert(&k, &v).map_err(other)?;
            }
            Ok(())
        };
        fix(TableId::Vms, &|j| {
            let Some(p) = j.pointer_mut("/status/placement") else {
                return false;
            };
            if p["node"] == from {
                p["node"] = to.into();
                return true;
            }
            false
        })?;
        let shared: Vec<String> = tx
            .open_table(TableId::Datastores.definition())
            .map_err(other)?
            .iter()
            .map_err(other)?
            .flatten()
            .filter_map(|(_, v)| {
                serde_json::from_slice::<crate::datastore::record::Datastore>(v.value()).ok()
            })
            .filter(|d| d.is_shared())
            .map(|d| d.id)
            .collect();
        // A checkpoint is its VM's node's (spec/33-agent-sandboxes.md D15).
        for t in [TableId::Disks, TableId::Networks, TableId::Checkpoints] {
            fix(t, &|j| {
                // What its moves left here is this node's to remove still.
                let mut left = false;
                if t == TableId::Disks
                    && let Some(l) = j.get_mut("left_behind").and_then(|l| l.as_array_mut())
                {
                    for l in l {
                        // Without a node, a standalone host's own.
                        let here = l["node"] == from
                            || (l["node"].is_null()
                                && from == crate::node::LOCAL_NODE
                                && !shared.iter().any(|s| l["datastore"] == s.as_str()));
                        if here {
                            l["node"] = to.into();
                            left = true;
                        }
                        if l["by"] == from || (here && from == crate::node::LOCAL_NODE) {
                            l["by"] = to.into();
                            left = true;
                        }
                    }
                }
                // A standalone host's disk with no node is its own.
                if j["node"] == from
                    || (t == TableId::Disks
                        && j["node"].is_null()
                        && from == crate::node::LOCAL_NODE)
                {
                    j["node"] = to.into();
                    return true;
                }
                left
            })?;
        }
        // What the node found about each datastore, under its new id: the
        // same host, and no member would ever rewrite the old key.
        {
            let mut t = tx
                .open_table(TableId::DatastoreNodes.definition())
                .map_err(other)?;
            let suffix = format!("/{from}");
            let mut moved = Vec::new();
            for r in t.iter().map_err(other)? {
                let (k, v) = r.map_err(other)?;
                if let Some(ds) = k.value().strip_suffix(&suffix) {
                    moved.push((
                        k.value().to_string(),
                        format!("{ds}/{to}"),
                        v.value().to_vec(),
                    ));
                }
            }
            for (old, new, v) in moved {
                t.remove(old.as_str()).map_err(other)?;
                t.insert(new.as_str(), v.as_slice()).map_err(other)?;
            }
        }
        let mut nodes = tx.open_table(TableId::Nodes.definition()).map_err(other)?;
        nodes.remove(from).map_err(other)?;
        if let Some(n) = new_node {
            nodes
                .insert(
                    &n.meta.id,
                    serde_json::to_vec(&n).map_err(other)?.as_slice(),
                )
                .map_err(other)?;
        }
        Ok(())
    })
}

/// §5.1: turn this standalone host into a cluster of one.
pub async fn init(
    manager: &Arc<VmManager>,
    cfg: &crate::config::Config,
    opts: InitOptions,
) -> Result<Value, ClusterError> {
    let files = Files::beside(manager.db_path());
    if manager.cluster().is_some() || files.exists() {
        return Err(other("this host is already part of a cluster"));
    }
    manager.migrate_schema().map_err(other)?;
    let db = manager.database();
    let ccfg = cfg.cluster.clone();
    let advertise = resolve_advertise(opts.advertise, &ccfg)?;
    let listen = opts.listen.unwrap_or(ccfg.listen);
    let cluster_id = uuid::Uuid::new_v4().to_string();
    let node_id = uuid::Uuid::new_v4().to_string();
    let raft_id = raft_id_of(&node_id);

    // 1. Backup: what an init that went wrong goes back to.
    let backup = manager
        .db_path()
        .with_extension(format!("db.pre-cluster-{}", crate::tenancy::now()));
    {
        let (src, dst) = (manager.db_path().to_path_buf(), backup.clone());
        db.quiesce(|| -> std::io::Result<()> {
            std::fs::copy(&src, &dst)?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600))
        })
        .map_err(other)?;
    }

    // 2. PKI.
    let ca = Ca::generate(&cluster_id)?;
    let key = NodeKey::generate()?;
    let csr = key.csr(&[advertise.ip()], &[])?;
    let (cert_pem, info) = ca.sign_node(
        &csr,
        &node_id,
        true,
        pki::NODE_VALIDITY_DAYS,
        &[advertise.ip()],
    )?;
    let identity = Identity {
        cluster_id: cluster_id.clone(),
        node_id: node_id.clone(),
        raft_id,
        name: hostname(),
        role: NodeRole::Server,
        advertise,
        tunnel_ip: opts.tunnel_ip.or(Some(advertise.ip())),
        ca_fingerprint: ca.public_key_fingerprint()?,
        seeds: Vec::new(),
    };

    // 3. Re-key host-scoped data in a single write (§5.1 step 4). A failure
    //    from here on puts it back.
    let nodes = NodeStore::new(db.clone());
    let mut me = match nodes.get(crate::node::LOCAL_NODE).map_err(other)? {
        Some(n) => n,
        None => Node::new(
            crate::node::LOCAL_NODE,
            NodeSpec {
                name: identity.name.clone(),
                role: NodeRole::Server,
                unschedulable: false,
                labels: Default::default(),
                br_int_datapath: Default::default(),
                bridge_mappings: Default::default(),
                drop_spare_files_before: None,
                cordoned_devices: Default::default(),
            },
        ),
    };
    me.meta.id = node_id.clone();
    me.meta.name = identity.name.clone();
    me.spec.role = NodeRole::Server;
    me.status.raft_id = Some(raft_id);
    me.status.advertise = Some(advertise);
    me.status.tunnel_ip = identity.tunnel_ip;
    rekey_node(&db, crate::node::LOCAL_NODE, &node_id, Some(me))?;
    let rollback = |e: ClusterError| {
        let _ = rekey_node(&db, &node_id, crate::node::LOCAL_NODE, None);
        files.delete_all();
        e
    };

    // 4. Files, identity last: it is what makes the next start clustered.
    files
        .save_node_cert(&cert_pem, &key.key_pem(), &ca.cert_pem)
        .map_err(|e| rollback(e.into()))?;
    files
        .save_ca_key(ca.key_pem())
        .map_err(|e| rollback(e.into()))?;
    files
        .save_identity(&identity)
        .map_err(|e| rollback(e.into()))?;

    // 5. Raft: a cluster of one, then the writes that only a cluster has.
    crate::authz::set_identity(&cluster_id, &node_id);
    crate::authz::set_local_account_scope((!ccfg.shared_local_accounts).then(|| node_id.clone()));
    let cluster = Cluster::start(db.clone(), files.clone(), identity.clone(), ccfg, listen)
        .await
        .map_err(rollback)?;
    let node = cluster.node.as_ref().expect("a server has a Raft member");
    node.bootstrap(&advertise.to_string())
        .await
        .map_err(|e| rollback(e.into()))?;
    node.wait_for_leader(Duration::from_secs(20))
        .await
        .map_err(|e| rollback(e.into()))?;
    node.seal_baseline().await.map_err(|e| rollback(e.into()))?;
    let (cid, fp) = (cluster_id.clone(), info.serial.clone());
    let dbc = db.clone();
    tokio::task::spawn_blocking(move || {
        dbc.write(Origin::Migration, |tx| -> Result<(), ClusterError> {
            let mut m = tx.open_table(TableId::Meta.definition()).map_err(other)?;
            m.insert("cluster_id", cid.as_bytes()).map_err(other)?;
            m.insert("feature_level", b"1".as_slice()).map_err(other)?;
            tx.open_table(TableId::IssuedCerts.definition())
                .map_err(other)?
                .insert(&fp, serde_json::to_vec(&json!({ "node": info.node_id, "kind": "node", "issuer": info.issuer_fingerprint, "not_after": info.not_after })).unwrap().as_slice())
                .map_err(other)?;
            Ok(())
        })
    })
    .await
    .map_err(other)??;
    // Identities of this host's local accounts are scoped to it from now on (D13).
    if !cluster.config.shared_local_accounts {
        let n = node_id.clone();
        let auth_db = db.clone();
        tokio::task::spawn_blocking(move || {
            crate::auth::store::IdentityStore::new(auth_db)
                .and_then(|s| s.scope_local_identities(&n))
        })
        .await
        .map_err(other)?
        .map_err(other)?;
    }
    manager.attach_cluster(cluster.clone());
    manager.reload_vms().await;
    Ok(
        json!({ "cluster_id": cluster_id, "node_id": node_id, "advertise": advertise.to_string(), "backup": backup.display().to_string(), "ca_fingerprint": identity.ca_fingerprint }),
    )
}

pub struct JoinOptions {
    pub server: SocketAddr,
    pub token: String,
    pub role: NodeRole,
    pub advertise: Option<SocketAddr>,
    pub tunnel_ip: Option<IpAddr>,
    pub name: Option<String>,
    pub listen: Option<SocketAddr>,
}

/// §5.2: join the cluster `token` belongs to, as a new node.
pub async fn join(
    manager: &Arc<VmManager>,
    cfg: &crate::config::Config,
    opts: JoinOptions,
) -> Result<Value, ClusterError> {
    let files = Files::beside(manager.db_path());
    if manager.cluster().is_some() || files.exists() {
        return Err(other("this host is already part of a cluster"));
    }
    // A plain join refuses a host with resources: it could only abandon or
    // duplicate them (§5.2).
    if manager.has_resources().await {
        return Err(other(
            "this host has VMs, disks, networks or credentials: a plain join would abandon them; join with --import to bring them along",
        ));
    }
    let (_, _, ca_hash) = tokens::parse(&opts.token).map_err(other)?;
    let server = opts.server.to_string();

    // Pin the CA by the hash in the token before sending anything.
    let ca_pem = pin_ca(&net::fetch_ca_untrusted(&server).await?, ca_hash, "join")?;
    let trusting = net::client_trusting(&ca_pem)?;
    await_pinned(&trusting, &server).await?;

    let ccfg = cfg.cluster.clone();
    let advertise = resolve_advertise(opts.advertise, &ccfg)?;
    let listen = opts.listen.unwrap_or(ccfg.listen);
    let node_id = uuid::Uuid::new_v4().to_string();
    let raft_id = raft_id_of(&node_id);
    let name = opts.name.unwrap_or_else(hostname);
    let key = NodeKey::generate()?;
    let csr = key.csr(&[advertise.ip()], &[])?;
    let req = JoinRequest {
        token: opts.token.clone(),
        csr,
        name: name.clone(),
        role: opts.role,
        node_id: node_id.clone(),
        raft_id,
        advertise,
        tunnel_ip: opts.tunnel_ip,
    };
    let body = Bytes::from(serde_json::to_vec(&req).map_err(other)?);

    let mut target = server.clone();
    let mut resp = None;
    for _ in 0..2 {
        let r = trusting
            .request(
                crate::cluster::net::Target::server(&target),
                hyper::Method::POST,
                "/cluster/v1/join",
                &[("content-type", "application/json".into())],
                body.clone(),
            )
            .await?;
        if r.status == hyper::StatusCode::MISDIRECTED_REQUEST {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
            match v["leader"].as_str() {
                Some(l) if l != target => {
                    target = l.to_string();
                    continue;
                }
                _ => return Err(other("the cluster has no leader right now; try again")),
            }
        }
        if !r.status.is_success() {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
            return Err(other(format!(
                "{}: {}",
                r.status,
                v["message"].as_str().unwrap_or("the join was refused")
            )));
        }
        resp = Some(r);
        break;
    }
    let resp: JoinResponse = serde_json::from_slice(
        &resp
            .ok_or_else(|| other("no answer from the cluster"))?
            .body,
    )
    .map_err(other)?;
    if !pki::bundle_has(&resp.trust_pem, ca_hash) {
        return Err(other(
            "the cluster sent a different CA than the token names",
        ));
    }

    let identity = Identity {
        cluster_id: resp.cluster_id.clone(),
        node_id: node_id.clone(),
        raft_id,
        name,
        role: opts.role,
        advertise,
        tunnel_ip: opts.tunnel_ip.or(Some(advertise.ip())),
        ca_fingerprint: ca_hash.to_string(),
        seeds: vec![target.clone()],
    };
    // The host's own stock `default` network goes: from now on the cluster's
    // records are this node's.
    if let Err(e) = manager.drop_stock_default_network().await {
        tracing::warn!("removing this host's stock default network: {}", e);
    }
    files.save_node_cert(&resp.cert_pem, &key.key_pem(), &resp.trust_pem)?;
    files.save_identity(&identity)?;
    if resp.ovn_join {
        files.mark_ovn_join(true).map_err(other)?;
    }
    crate::authz::set_identity(&identity.cluster_id, &identity.node_id);
    crate::authz::set_local_account_scope((!ccfg.shared_local_accounts).then(|| node_id.clone()));
    let db = manager.database();
    let cluster = match Cluster::start(db, files.clone(), identity.clone(), ccfg, listen).await {
        Ok(c) => c,
        Err(e) => {
            files.delete_all();
            return Err(e);
        }
    };
    manager.lend_secrets_key(&cluster);

    // Servers ask the leader to add them to the Raft group; it brings them up
    // to date from a snapshot. This can take as long as the database is big.
    let mut promoted = false;
    if opts.role == NodeRole::Server {
        let r = cluster
            .client
            .request_timeout(
                crate::cluster::net::Target::server(&target),
                hyper::Method::POST,
                "/cluster/v1/join/ready",
                &[],
                Bytes::new(),
                Duration::from_secs(900),
            )
            .await;
        let ok = match r {
            Ok(r) if r.status.is_success() => {
                promoted = serde_json::from_slice::<Value>(&r.body)
                    .ok()
                    .and_then(|v| v["promoted"].as_bool())
                    .unwrap_or(false);
                true
            }
            Ok(r) => {
                tracing::error!(
                    "the leader refused to add this node: {} {}",
                    r.status,
                    String::from_utf8_lossy(&r.body)
                );
                false
            }
            Err(e) => {
                tracing::error!("could not reach the leader: {}", e);
                false
            }
        };
        if !ok {
            cluster.stop().await;
            files.delete_all();
            return Err(other("the leader could not add this node to the cluster"));
        }
        if let Some(n) = &cluster.node {
            let _ = n.wait_for_leader(Duration::from_secs(20)).await;
        }
    }
    manager.attach_cluster(cluster);
    manager.reload_vms().await;
    report_after_joining(manager).await;
    Ok(
        json!({ "cluster_id": identity.cluster_id, "node_id": node_id, "role": opts.role, "promoted": promoted }),
    )
}

pub struct RejoinOptions {
    pub server: SocketAddr,
    pub token: String,
    /// The node's id, for a host that lost its cluster files.
    pub node_id: Option<String>,
    pub advertise: Option<SocketAddr>,
    pub tunnel_ip: Option<IpAddr>,
    pub listen: Option<SocketAddr>,
}

/// The tunnel address a rejoin asks for (D37): the one given; else one the
/// node had set apart from its cluster address, kept; else the new cluster
/// address, so a node that moves takes its OVN tunnel with it. `None` for a
/// host that lost its identity: the cluster keeps the address it has.
fn rejoin_tunnel_ip(
    requested: Option<IpAddr>,
    old: Option<&Identity>,
    advertise: SocketAddr,
) -> Option<IpAddr> {
    if requested.is_some() {
        return requested;
    }
    let old = old?;
    match old.tunnel_ip {
        Some(t) if t != old.advertise.ip() => Some(t),
        _ => Some(advertise.ip()),
    }
}

/// D37: an agent rejoins with its control plane stopped, since it serves no
/// API of its own (spec/16-clustering-ui.md §3.6). It asks the cluster for
/// its new certificate and saves that and its identity; the service, started
/// again, runs with them. A server rejoins through its own API instead: its
/// Raft may have to start afresh with a running cluster. Returns the node's
/// name and its new cluster address.
pub async fn rejoin_offline(
    db_path: &std::path::Path,
    cfg: &crate::config::Config,
    opts: RejoinOptions,
) -> Result<(String, SocketAddr), ClusterError> {
    let files = Files::beside(db_path);
    match files.load_identity()? {
        None => return Err(other("this host is not part of a cluster")),
        Some(i) if i.role == NodeRole::Server => {
            return Err(other(
                "a server rejoins through its own API: `gxctl cluster rejoin`",
            ));
        }
        Some(_) => {}
    }
    let Rejoined {
        identity,
        key,
        resp,
        ..
    } = rejoin_exchange(&files, &cfg.cluster, &opts).await?;
    files.save_node_cert(&resp.cert_pem, &key.key_pem(), &resp.trust_pem)?;
    files.save_identity(&identity)?;
    Ok((identity.name, identity.advertise))
}

/// §5.7 and D37: what a rejoin asks the cluster for, and what it answers:
/// the node's new identity, its key and the server's reply, and the server
/// that took it. Changes nothing on this host.
struct Rejoined {
    identity: Identity,
    key: NodeKey,
    resp: JoinResponse,
    target: String,
}

async fn rejoin_exchange(
    files: &Files,
    ccfg: &ClusterConfig,
    opts: &RejoinOptions,
) -> Result<Rejoined, ClusterError> {
    let old = files.load_identity()?;
    let node_id = opts.node_id.clone().or_else(|| old.as_ref().map(|i| i.node_id.clone())).ok_or_else(|| other("this host has no cluster identity: pass the node id from `gxctl node rejoin-token`"))?;
    let (_, _, ca_hash) = tokens::parse(&opts.token).map_err(other)?;
    let server = opts.server.to_string();
    let ca_pem = pin_ca(&net::fetch_ca_untrusted(&server).await?, ca_hash, "rejoin")?;
    let trusting = net::client_trusting(&ca_pem)?;
    await_pinned(&trusting, &server).await?;
    let advertise = match (opts.advertise, &old) {
        (Some(a), _) => a,
        (None, Some(i)) => i.advertise,
        (None, None) => resolve_advertise(None, ccfg)?,
    };
    let key = NodeKey::generate()?;
    let csr = key.csr(&[advertise.ip()], &[])?;
    let tunnel_ip = rejoin_tunnel_ip(opts.tunnel_ip, old.as_ref(), advertise);
    let req = JoinRequest {
        token: opts.token.clone(),
        csr,
        name: old.as_ref().map(|i| i.name.clone()).unwrap_or_default(),
        role: old.as_ref().map(|i| i.role).unwrap_or(NodeRole::Server),
        node_id: node_id.clone(),
        raft_id: old
            .as_ref()
            .map(|i| i.raft_id)
            .unwrap_or_else(|| raft_id_of(&node_id)),
        advertise,
        tunnel_ip,
    };
    let body = Bytes::from(serde_json::to_vec(&req).map_err(other)?);
    let mut target = server.clone();
    let mut resp = None;
    for _ in 0..2 {
        let r = trusting
            .request(
                crate::cluster::net::Target::server(&target),
                hyper::Method::POST,
                "/cluster/v1/rejoin",
                &[("content-type", "application/json".into())],
                body.clone(),
            )
            .await?;
        if r.status == hyper::StatusCode::MISDIRECTED_REQUEST {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
            match v["leader"].as_str() {
                Some(l) if l != target => {
                    target = l.to_string();
                    continue;
                }
                _ => return Err(other("the cluster has no leader right now; try again")),
            }
        }
        if !r.status.is_success() {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
            return Err(other(format!(
                "{}: {}",
                r.status,
                v["message"].as_str().unwrap_or("the rejoin was refused")
            )));
        }
        resp = Some(r);
        break;
    }
    let resp: JoinResponse = serde_json::from_slice(
        &resp
            .ok_or_else(|| other("no answer from the cluster"))?
            .body,
    )
    .map_err(other)?;
    if !pki::bundle_has(&resp.trust_pem, ca_hash) {
        return Err(other(
            "the cluster sent a different CA than the token names",
        ));
    }
    let role = resp.role.unwrap_or(req.role);
    let raft_id = resp.raft_id.unwrap_or(req.raft_id);
    let identity = Identity {
        cluster_id: resp.cluster_id.clone(),
        node_id: node_id.clone(),
        raft_id,
        name: resp.name.clone().unwrap_or_else(|| req.name.clone()),
        role,
        advertise,
        tunnel_ip: tunnel_ip.or(Some(advertise.ip())),
        ca_fingerprint: ca_hash.to_string(),
        seeds: vec![target.clone()],
    };
    Ok(Rejoined {
        identity,
        key,
        resp,
        target,
    })
}

/// §5.7: come back as the same node, with a new certificate. A server whose
/// Raft state can't be trusted (D18) starts it from nothing and returns as a
/// learner; one whose state is intact simply resumes.
pub async fn rejoin(
    manager: &Arc<VmManager>,
    cfg: &crate::config::Config,
    opts: RejoinOptions,
) -> Result<Value, ClusterError> {
    let files = Files::beside(manager.db_path());
    let ccfg = cfg.cluster.clone();
    let listen = opts.listen.unwrap_or(ccfg.listen);
    let Rejoined {
        identity,
        key,
        resp,
        target,
    } = rejoin_exchange(&files, &ccfg, &opts).await?;
    let role = identity.role;
    let node_id = identity.node_id.clone();
    // The old runtime goes before its files change.
    manager.detach_cluster().await.map_err(other)?;
    files.save_node_cert(&resp.cert_pem, &key.key_pem(), &resp.trust_pem)?;
    files.save_identity(&identity)?;
    if resp.ovn_join {
        files.mark_ovn_join(true).map_err(other)?;
    }
    crate::authz::set_identity(&identity.cluster_id, &identity.node_id);
    crate::authz::set_local_account_scope((!ccfg.shared_local_accounts).then(|| node_id.clone()));
    let db = manager.database();
    if resp.raft_fresh {
        let raft_dir = files.raft();
        if raft_dir.exists() {
            std::fs::remove_dir_all(&raft_dir).map_err(other)?;
        }
        reset_raft_meta(&db)?;
    }
    let cluster = Cluster::start(db, files.clone(), identity.clone(), ccfg, listen).await?;
    if role == NodeRole::Server && (resp.raft_fresh || resp.rejoin_raft) {
        let r = cluster
            .client
            .request_timeout(
                crate::cluster::net::Target::server(&target),
                hyper::Method::POST,
                "/cluster/v1/join/ready",
                &[],
                Bytes::new(),
                Duration::from_secs(900),
            )
            .await;
        match r {
            Ok(r) if r.status.is_success() => {}
            Ok(r) => {
                cluster.stop().await;
                return Err(other(format!(
                    "the leader refused to add this node back: {} {}",
                    r.status,
                    String::from_utf8_lossy(&r.body)
                )));
            }
            Err(e) => {
                cluster.stop().await;
                return Err(other(format!("could not reach the leader: {e}")));
            }
        }
        if let Some(n) = &cluster.node {
            let _ = n.wait_for_leader(Duration::from_secs(20)).await;
        }
    }
    manager.attach_cluster(cluster);
    manager.reload_vms().await;
    report_after_joining(manager).await;
    Ok(
        json!({ "cluster_id": identity.cluster_id, "node_id": node_id, "role": role, "raft_fresh": resp.raft_fresh }),
    )
}

/// A join token for a new node (§5.2). `by` is recorded. It pins the CA
/// that will sign: a CA rotation that is due runs first (§12.5).
pub async fn join_token(
    cluster: &Cluster,
    role: NodeRole,
    ttl_secs: u64,
    allow_import: bool,
    by: &str,
) -> Result<String, ClusterError> {
    let fp = cluster.ca_for_token().await;
    tokens::create(
        &cluster.db,
        TokenKind::Join { role, allow_import },
        ttl_secs,
        &fp,
        by,
    )
    .map_err(other)
}

/// What `gxctl cluster status` shows.
/// The newest certificate issued to each node: (issuer fingerprint, not_after).
fn node_certs(c: &Cluster) -> std::collections::BTreeMap<String, (String, i64)> {
    let mut out: std::collections::BTreeMap<String, (String, i64)> =
        std::collections::BTreeMap::new();
    let Ok(txn) = c.db.begin_read() else {
        return out;
    };
    let Ok(t) = txn.open_table(crate::store::TableId::IssuedCerts.definition()) else {
        return out;
    };
    use redb::ReadableTable;
    for (_, v) in t.iter().into_iter().flatten().flatten() {
        let Ok(v) = serde_json::from_slice::<Value>(v.value()) else {
            continue;
        };
        let (Some(node), Some(issuer), Some(not_after)) = (
            v["node"].as_str(),
            v["issuer"].as_str(),
            v["not_after"].as_i64(),
        ) else {
            continue;
        };
        let e = out
            .entry(node.to_string())
            .or_insert((issuer.to_string(), not_after));
        if not_after > e.1 {
            *e = (issuer.to_string(), not_after);
        }
    }
    out
}

/// When the signing CA's certificate expires, where this server holds it.
fn ca_not_after(c: &Cluster) -> Option<i64> {
    let ca = c.signing_ca()?;
    let der = super::pki::pem_bundle_ders(&ca.cert_pem)
        .ok()?
        .into_iter()
        .next()?;
    let (_, cert) = x509_parser::parse_x509_certificate(&der).ok()?;
    Some(cert.validity().not_after.timestamp())
}

pub fn status_of(c: &Cluster) -> Value {
    let nodes = NodeStore::new(c.db.clone()).list().unwrap_or_default();
    let certs = node_certs(c);
    let signing = c.signing_fp();
    let name_of = |raft_id: u64| {
        nodes
            .iter()
            .find(|n| n.status.raft_id == Some(raft_id))
            .map(|n| n.spec.name.clone())
    };
    let addr_of = |raft_id: u64| {
        nodes
            .iter()
            .find(|n| n.status.raft_id == Some(raft_id))
            .and_then(|n| n.status.advertise)
            .map(|a| a.to_string())
    };
    let raft = c.node.as_ref().map(|n| {
        let m = n.raft.metrics().borrow_watched().clone();
        let member = |id: u64| json!({ "raft_id": id, "name": name_of(id), "address": addr_of(id) });
        json!({
            "id": n.id,
            "state": format!("{:?}", m.state),
            "term": m.current_term,
            "leader": m.current_leader.map(member),
            "voters": n.voters().into_iter().map(member).collect::<Vec<_>>(),
            "learners": n.learners().into_iter().map(member).collect::<Vec<_>>(),
            "last_log_index": m.last_log_index,
            "last_applied": m.last_applied.map(|l| l.index),
            "purged": m.purged.map(|l| l.index),
            "stalled_since": n.stalled_since().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
            "replication": m.replication.as_ref().map(|r| r.iter().map(|(id, l)| json!({ "raft_id": id, "name": name_of(*id), "matched": l.as_ref().map(|l| l.index) })).collect::<Vec<_>>()),
        })
    });
    json!({
        "cluster_id": c.identity.cluster_id,
        "node_id": c.identity.node_id,
        "name": c.identity.name,
        "role": c.identity.role,
        "advertise": c.identity.advertise.to_string(),
        "ca_fingerprint": c.signing_fp(),
        "feature_level": c.feature_level(),
        "ca": c.ca_state().map(|s| json!({ "signing": s.signing_fp, "retiring": s.retiring, "retire_at": s.retire_at, "started_at": s.started_at, "not_after": ca_not_after(c) }))
            .or_else(|| Some(json!({ "signing": signing, "retiring": [], "retire_at": null, "started_at": null, "not_after": ca_not_after(c) }))),
        "raft": raft,
        "nodes": nodes.iter().map(|n| json!({
            "id": n.meta.id, "name": n.spec.name, "role": n.spec.role, "phase": n.status.phase,
            "advertise": n.status.advertise.map(|a| a.to_string()), "raft_id": n.status.raft_id,
            "version": n.status.versions.glidex, "feature_level": n.status.features.feature_level, "ready": n.status.ready,
            // Its newest certificate: signed by the current CA, and until when.
            "cert": certs.get(&n.meta.id).map(|(issuer, not_after)| json!({ "current_ca": *issuer == signing, "not_after": not_after })),
        })).collect::<Vec<_>>(),
    })
}

/// Promote learners to voters (§5.11): the new voter count must be 1, 3 or 5
/// unless `force`.
pub async fn promote(
    c: &Cluster,
    node_names: &[String],
    force: bool,
) -> Result<Value, ClusterError> {
    let node = c
        .node
        .as_ref()
        .ok_or_else(|| other("this node is not a server"))?;
    if !node.is_leader() {
        return Err(other("this is not the leader"));
    }
    let nodes = NodeStore::new(c.db.clone()).list().map_err(other)?;
    let mut voters = node.voters();
    for name in node_names {
        let n = nodes
            .iter()
            .find(|n| &n.spec.name == name || &n.meta.id == name)
            .ok_or_else(|| other(format!("no node {name}")))?;
        let id = n
            .status
            .raft_id
            .ok_or_else(|| other(format!("{name} is not a server")))?;
        if !node.learners().contains(&id) && !voters.contains(&id) {
            return Err(other(format!("{name} is not a member yet")));
        }
        voters.insert(id);
    }
    if !force && ![1, 3, 5].contains(&voters.len()) {
        return Err(other(format!(
            "that would make {} voters; voters are 1, 3 or 5 (use --force to override)",
            voters.len()
        )));
    }
    node.set_voters(voters.clone()).await?;
    Ok(json!({ "voters": voters.len() }))
}

/// Write a consistent snapshot of the replicated tables to `path` (0600),
/// for `gxctl cluster snapshot` (§5.12).
pub fn export_snapshot(db: &Db, path: &std::path::Path) -> Result<u64, ClusterError> {
    use std::os::unix::fs::OpenOptionsExt;
    let view = db.snapshot_view().map_err(other)?;
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(other)?;
    let mut w = std::io::BufWriter::new(f);
    view.write_to(&mut w).map_err(other)
}

/// A client that keeps no cluster state: for tests and the CLI's own checks.
pub fn peer_client(cluster: &Cluster) -> Arc<PeerClient> {
    cluster.client.clone()
}

struct NoTransport;

#[async_trait::async_trait]
impl super::raft::Transport for NoTransport {
    async fn call(
        &self,
        _: u64,
        _: &str,
        _: super::raft::Rpc,
        _: Vec<u8>,
    ) -> Result<Vec<u8>, super::raft::TransportError> {
        Err(super::raft::TransportError("recovery runs alone".into()))
    }
    async fn snapshot(
        &self,
        _: u64,
        _: &str,
        _: Vec<u8>,
        _: std::path::PathBuf,
    ) -> Result<Vec<u8>, super::raft::TransportError> {
        Err(super::raft::TransportError("recovery runs alone".into()))
    }
}

/// `--force-new-cluster` (§5.12): with a majority of servers destroyed,
/// start a new single-voter cluster on this server from its own database or
/// from a snapshot. The identity, certificates and CA stay; the Raft log is
/// replaced by a fresh one whose only member is this node. Other servers
/// re-join with fresh Raft state (D18). Run while the control plane is stopped.
pub async fn force_new_cluster(
    db_path: &std::path::Path,
    from: Option<&std::path::Path>,
    cfg: &ClusterConfig,
) -> Result<(), ClusterError> {
    let files = Files::beside(db_path);
    let identity = files
        .load_identity()?
        .ok_or_else(|| other("this host has no cluster identity"))?;
    if identity.role != NodeRole::Server {
        return Err(other("only a server can start a new cluster"));
    }
    let db = Arc::new(Db::create(db_path).map_err(other)?);
    if let Some(snap) = from {
        let mut f = std::io::BufReader::new(std::fs::File::open(snap).map_err(other)?);
        db.install_dump(&mut f, 0, |txn| {
            let mut t = txn.open_table(TableId::RaftMeta.definition())?;
            t.remove(crate::store::LAST_APPLIED)?;
            t.remove(crate::store::LAST_MEMBERSHIP)?;
            Ok(())
        })
        .map_err(other)?;
    } else {
        let txn = db.begin_read().map_err(other)?;
        drop(txn);
        // Forget the old log position: the new log starts again.
        reset_raft_meta(&db)?;
    }
    let raft_dir = files.raft();
    if raft_dir.exists() {
        std::fs::remove_dir_all(&raft_dir).map_err(other)?;
    }
    let node = super::raft::start_node(
        db.clone(),
        &raft_dir,
        identity.raft_id,
        &cfg.raft_settings(),
        Arc::new(NoTransport),
    )
    .await?;
    node.bootstrap(&identity.advertise.to_string()).await?;
    node.wait_for_leader(Duration::from_secs(20)).await?;
    node.seal_baseline().await?;
    node.shutdown().await;
    Ok(())
}

fn reset_raft_meta(db: &Db) -> Result<(), ClusterError> {
    // `raft_meta` is local: it is written outside the replicated path.
    db.apply(
        &crate::store::WriteSet {
            format: crate::store::WRITE_SET_FORMAT,
            origin: Origin::System,
            ops: Vec::new(),
        },
        0,
        |txn| {
            let mut t = txn.open_table(TableId::RaftMeta.definition())?;
            t.remove(crate::store::LAST_APPLIED)?;
            t.remove(crate::store::LAST_MEMBERSHIP)?;
            Ok(())
        },
    )
    .map_err(other)
}

/// One reachability check, from this server's side (§4): can it open a TCP
/// connection to a node's port? UDP (Geneve) can't be probed this way and
/// isn't listed.
pub async fn port_checks(c: &Cluster, ovn: bool) -> Vec<Value> {
    let nodes = NodeStore::new(c.db.clone()).list().unwrap_or_default();
    let mut jobs = Vec::new();
    for n in nodes
        .iter()
        .filter(|n| !n.status.phase.is_tombstone() && n.meta.id != c.identity.node_id)
    {
        let Some(adv) = n.status.advertise else {
            continue;
        };
        let mut ports = vec![adv.port()];
        if ovn && n.spec.role == NodeRole::Server {
            ports.extend([
                glidex_ovs::ovn::NB_PORT,
                glidex_ovs::ovn::SB_PORT,
                glidex_ovs::ovn::NB_RAFT_PORT,
                glidex_ovs::ovn::SB_RAFT_PORT,
            ]);
        }
        for p in ports {
            let (name, addr) = (n.spec.name.clone(), SocketAddr::new(adv.ip(), p));
            jobs.push(async move {
                let ok = matches!(
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        tokio::net::TcpStream::connect(addr)
                    )
                    .await,
                    Ok(Ok(_))
                );
                json!({ "node": name, "port": addr.port(), "proto": "tcp", "reachable": ok })
            });
        }
    }
    futures_util::future::join_all(jobs).await
}

/// §5.5 step 3: `gxctl cluster leave` on the host of a node the cluster has
/// removed. Local root has no cluster rights to start a removal (D14), so it
/// refuses until the node's record says `Removed` (or `Departed`).
pub async fn leave(manager: &Arc<VmManager>) -> Result<Value, ClusterError> {
    let c = manager
        .cluster()
        .ok_or_else(|| other("this host is not part of a cluster"))?;
    let phase = NodeStore::new(c.db.clone())
        .get(&c.identity.node_id)
        .map_err(other)?
        .map(|n| n.status.phase);
    match phase {
        Some(crate::node::NodePhase::Removed) | Some(crate::node::NodePhase::Departed) => {}
        Some(p) => {
            return Err(other(format!(
                "this node is {p:?}: run `gxctl node remove {}` on a server first",
                c.identity.name
            )));
        }
        None => {
            return Err(other(
                "the cluster has no record of this node (is it up to date?)",
            ));
        }
    }
    if manager.ovn_enabled() {
        let netd = manager.netd().clone();
        let _ = tokio::task::spawn_blocking(move || {
            netd.call::<()>(glidex_netd::proto::Op::LeaveOvn { confirm: true })
        })
        .await;
    }
    let name = c.identity.name.clone();
    // Our own handle too, or the detach waits for it.
    drop(c);
    manager.detach_cluster().await.map_err(other)?;
    let files = Files::beside(manager.db_path());
    files.delete_all();
    Ok(
        json!({ "left": name, "restart": "restart the control plane: it starts again as a standalone host" }),
    )
}

/// §5.5 step 3 without this node's API, with the control plane stopped: an
/// agent has none of its own (its requests go to the servers, which refuse a
/// removed node), so `gxctl cluster leave` can't reach it once removed. Local
/// root still can't start a removal (D14): this goes on only when the node's
/// own record says it is gone, or a server refuses its certificate as revoked.
/// The host becomes standalone with what the cluster left it (nothing, for a
/// removed node). Returns the node's name and what confirmed the removal.
pub async fn leave_removed_offline(
    db_path: &std::path::Path,
) -> Result<(String, String), ClusterError> {
    use crate::node::NodePhase;
    let files = Files::beside(db_path);
    let identity = files
        .load_identity()
        .map_err(other)?
        .ok_or_else(|| other("this host is not part of a cluster"))?;
    let db = Arc::new(crate::store::Db::create(db_path).map_err(other)?);
    let store = NodeStore::new(db.clone());
    let phase = store
        .get(&identity.node_id)
        .map_err(other)?
        .map(|n| n.status.phase);
    let confirmed = match phase {
        Some(p @ (NodePhase::Removed | NodePhase::Departed | NodePhase::Forgotten)) => {
            format!("this node's record says {p:?}")
        }
        recorded => {
            // The record may predate the removal: the write that removed the
            // node also revoked its certificate. Ask the servers.
            let mut servers = identity.seeds.clone();
            for n in store.list().unwrap_or_default() {
                if n.spec.role == NodeRole::Server
                    && n.meta.id != identity.node_id
                    && !n.status.phase.is_tombstone()
                    && let Some(a) = n
                        .status
                        .advertise
                        .map(|a| a.to_string())
                        .filter(|a| !servers.contains(a))
                {
                    servers.push(a);
                }
            }
            let material = net::TlsMaterial::from_pem(
                &files.read(files.cert()).map_err(other)?,
                &files.read(files.key()).map_err(other)?,
                &files.read(files.trust()).map_err(other)?,
            )?;
            let client = net::PeerClient::new(net::ClusterTls::new(material)?);
            let mut answer = None;
            for s in &servers {
                let Ok(r) = client
                    .request_timeout(
                        crate::cluster::net::Target::server(s),
                        hyper::Method::GET,
                        "/cluster/v1/list",
                        &[],
                        Bytes::new(),
                        Duration::from_secs(10),
                    )
                    .await
                else {
                    continue;
                };
                let code = serde_json::from_slice::<Value>(&r.body)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(String::from));
                if r.status == hyper::StatusCode::UNAUTHORIZED
                    && code.as_deref() == Some(super::server::NODE_REMOVED)
                {
                    answer = Some(format!("{s} refuses its certificate as revoked"));
                    break;
                }
                if r.status.is_success() {
                    return Err(other(format!(
                        "{s} still has this node as a member ({}): remove it on a server first (`gxctl node remove {}`)",
                        recorded
                            .map(|p| format!("{p:?}"))
                            .unwrap_or_else(|| "no record here".into()),
                        identity.name
                    )));
                }
            }
            answer.ok_or_else(|| {
                other(format!(
                    "no server confirms the removal (tried {}): if the cluster is gone for good, use `glidex-install --leave --keep-resources --offline`",
                    if servers.is_empty() { "none known".to_string() } else { servers.join(", ") }
                ))
            })?
        }
    };
    drop(store);
    drop(db);
    super::departure::offline_detach(db_path).map_err(other)?;
    Ok((identity.name, confirmed))
}

pub struct ImportOptions {
    pub server: SocketAddr,
    pub token: String,
    pub advertise: Option<SocketAddr>,
    pub tunnel_ip: Option<IpAddr>,
    pub name: Option<String>,
    pub listen: Option<SocketAddr>,
    /// Give up waiting for approval after this long.
    pub wait: Duration,
}

/// §5.9: join a cluster and bring this host's resources in. The host stays a
/// working standalone host until the plan is approved and committed.
pub async fn join_import(
    manager: &Arc<VmManager>,
    cfg: &crate::config::Config,
    opts: ImportOptions,
) -> Result<Value, ClusterError> {
    let files = Files::beside(manager.db_path());
    if manager.cluster().is_some() || files.exists() {
        return Err(other("this host is already part of a cluster"));
    }
    let (_, _, ca_hash) = tokens::parse(&opts.token).map_err(other)?;
    let server = opts.server.to_string();
    let ca_pem = pin_ca(&net::fetch_ca_untrusted(&server).await?, ca_hash, "join")?;
    let trusting = net::client_trusting(&ca_pem)?;
    await_pinned(&trusting, &server).await?;
    let ccfg = cfg.cluster.clone();
    let advertise = resolve_advertise(opts.advertise, &ccfg)?;
    let listen = opts.listen.unwrap_or(ccfg.listen);
    let node_id = uuid::Uuid::new_v4().to_string();
    let raft_id = raft_id_of(&node_id);
    let name = opts.name.unwrap_or_else(hostname);
    let key = NodeKey::generate()?;
    let csr = key.csr(&[advertise.ip()], &[])?;
    // The host's own records, as a bundle (ids kept).
    let bundle = super::departure::build_bundle(
        &manager.database(),
        "import",
        crate::node::LOCAL_NODE,
        &Default::default(),
        crate::tenancy::now(),
    );
    let req = super::import::ImportRequest {
        token: opts.token.clone(),
        csr,
        name: name.clone(),
        node_id: node_id.clone(),
        raft_id,
        advertise,
        tunnel_ip: opts.tunnel_ip,
        bundle,
    };
    let body = Bytes::from(serde_json::to_vec(&req).map_err(other)?);
    let mut target = server.clone();
    let mut created = None;
    for _ in 0..2 {
        let r = trusting
            .request_timeout(
                crate::cluster::net::Target::server(&target),
                hyper::Method::POST,
                "/cluster/v1/import",
                &[("content-type", "application/json".into())],
                body.clone(),
                Duration::from_secs(120),
            )
            .await?;
        if r.status == hyper::StatusCode::MISDIRECTED_REQUEST {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
            match v["leader"].as_str() {
                Some(l) if l != target => {
                    target = l.to_string();
                    continue;
                }
                _ => return Err(other("the cluster has no leader right now; try again")),
            }
        }
        if !r.status.is_success() {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
            return Err(other(format!(
                "{}: {}",
                r.status,
                v["message"].as_str().unwrap_or("the import was refused")
            )));
        }
        created = Some(serde_json::from_slice::<Value>(&r.body).map_err(other)?);
        break;
    }
    let created = created.ok_or_else(|| other("no answer from the cluster"))?;
    let (plan, secret) = (
        created["plan"].as_str().unwrap_or("").to_string(),
        created["secret"].as_str().unwrap_or("").to_string(),
    );
    tracing::warn!(plan = %plan, "import plan created; waiting for a cluster administrator to approve it: `gxctl node import show {plan}`");
    // Wait for the decision. The host works as a standalone host meanwhile.
    let deadline = tokio::time::Instant::now() + opts.wait;
    let result = loop {
        let r = trusting
            .request(
                crate::cluster::net::Target::server(&target),
                hyper::Method::GET,
                &format!("/cluster/v1/import/{plan}"),
                &[("x-import-secret", secret.clone())],
                Bytes::new(),
            )
            .await?;
        if r.status.is_success() {
            let v: Value = serde_json::from_slice(&r.body).map_err(other)?;
            match v["state"].as_str() {
                Some("committed") => break v["result"].clone(),
                Some("rejected") => {
                    return Err(other(
                        "the import was rejected or expired; this host is unchanged",
                    ));
                }
                _ => {}
            }
        } else if r.status == hyper::StatusCode::MISDIRECTED_REQUEST
            && let Some(l) = serde_json::from_slice::<Value>(&r.body)
                .ok()
                .and_then(|v| v["leader"].as_str().map(String::from))
        {
            target = l;
        }
        if tokio::time::Instant::now() >= deadline {
            // Withdraw the plan so it can't commit behind this host's back; if it
            // committed in the meantime, go ahead and switch.
            let r = trusting
                .request(
                    crate::cluster::net::Target::server(&target),
                    hyper::Method::POST,
                    &format!("/cluster/v1/import/{plan}/cancel"),
                    &[("x-import-secret", secret.clone())],
                    Bytes::new(),
                )
                .await?;
            let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
            if r.status.is_success() && v["state"] == "committed" {
                break v["result"].clone();
            }
            if !r.status.is_success() {
                return Err(other(format!(
                    "not approved in time, and the plan {plan} could not be withdrawn ({}): ask an administrator to reject it before using this host's VMs elsewhere",
                    r.status
                )));
            }
            return Err(other(format!(
                "not approved in time: the plan {plan} was withdrawn and this host is unchanged"
            )));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    let cert_pem = result["cert_pem"]
        .as_str()
        .ok_or_else(|| other("no certificate in the answer"))?
        .to_string();
    let trust_pem = result["trust_pem"].as_str().unwrap_or(&ca_pem).to_string();
    let cluster_id = result["cluster_id"].as_str().unwrap_or("").to_string();
    if !pki::bundle_has(&trust_pem, ca_hash) {
        return Err(other(
            "the cluster sent a different CA than the token names",
        ));
    }
    // Switch (§5.9 step 6): keep the standalone records, then work from the cluster.
    let backup = files
        .dir
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join(format!("glidex.db.pre-join-{}", crate::tenancy::now()));
    export_snapshot(&manager.database(), &backup)?;
    let identity = Identity {
        cluster_id: cluster_id.clone(),
        node_id: node_id.clone(),
        raft_id,
        name,
        role: NodeRole::Agent,
        advertise,
        tunnel_ip: opts.tunnel_ip.or(Some(advertise.ip())),
        ca_fingerprint: ca_hash.to_string(),
        seeds: vec![target.clone()],
    };
    files.save_node_cert(&cert_pem, &key.key_pem(), &trust_pem)?;
    files.save_identity(&identity)?;
    crate::authz::set_identity(&identity.cluster_id, &identity.node_id);
    crate::authz::set_local_account_scope((!ccfg.shared_local_accounts).then(|| node_id.clone()));
    // The cluster owns the records now: keep the identity even if the runtime
    // can't start here, so a restart of the control plane comes up as the node.
    let cluster = Cluster::start(manager.database(), files.clone(), identity.clone(), ccfg, listen)
        .await
        .map_err(|e| other(format!("the import committed, but the node role did not start ({e}); restart the control plane to finish")))?;
    manager.attach_cluster(cluster);
    manager.reload_vms().await;
    report_after_joining(manager).await;
    Ok(
        json!({ "cluster_id": cluster_id, "node_id": node_id, "plan": plan, "backup": backup.display().to_string() }),
    )
}

/// A node that just joined reports its capacity and features at once, not
/// at the next ten-minute refresh: the scheduler can't place VMs on it before.
async fn report_after_joining(manager: &Arc<VmManager>) {
    // An agent reports through its cache: once that holds its own record.
    if let Some(link) = manager.node_link()
        && !link.wait_ready(Duration::from_secs(30)).await
    {
        tracing::warn!("this node's cache is not ready yet; it reports itself at the next refresh");
        return;
    }
    // A server reports through its replica, which may not hold the record
    // the leader wrote at the join yet: a report then writes nothing (a
    // member never makes its own record), and the node stays unreported
    // (its feature level 0, holding the cluster's down) until the next
    // refresh. Wait for it.
    if manager.node_link().is_none() {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while manager
            .nodes()
            .get(&manager.local_node_id())
            .ok()
            .flatten()
            .is_none()
        {
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    "this node's record hasn't reached its replica yet; it reports itself at the next refresh"
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let m = manager.clone();
    match tokio::task::spawn_blocking(move || m.report_self()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!("reporting this node after joining: {}", e),
        Err(e) => tracing::warn!("reporting this node after joining: {}", e),
    }
}

/// The CA a token pins, out of the bundle a server answered before any
/// trust: only that certificate is trusted for the rest of the join.
/// Trusting the whole bundle would let anyone in the network path add
/// their own CA after the real one and receive the token.
fn pin_ca(bundle: &str, ca_hash: &str, verb: &str) -> Result<String, ClusterError> {
    match pki::pinned_ca(bundle, ca_hash)? {
        Some(pem) => Ok(pem),
        None => {
            let got = pki::public_key_fingerprint(bundle)?;
            Err(other(format!(
                "the server's CA ({}…) is not the one the token names ({}…): refusing to {verb}. If this is your cluster, its CA was rotated after the token was issued (a server left): issue a new token",
                &got[..12.min(got.len())],
                &ca_hash[..12.min(ca_hash.len())]
            )))
        }
    }
}

/// Wait until `server` presents a certificate from the pinned CA before
/// anything secret is sent. Right after a CA rotation (a server left) a
/// server still serves its certificate from the old CA for a few seconds,
/// until it renews (every node checks every 3 s); the token is never sent
/// to a certificate the pin doesn't vouch for.
async fn await_pinned(trusting: &PeerClient, server: &str) -> Result<(), ClusterError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match trusting
            .request(
                crate::cluster::net::Target::server(server),
                hyper::Method::GET,
                "/cluster/v1/ca",
                &[],
                Bytes::new(),
            )
            .await
        {
            Ok(_) => return Ok(()),
            Err(net::NetError::Connect(_, e))
                if e.contains("certificate") && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(e) => {
                return Err(other(format!(
                    "{server} did not present a certificate from the CA the token names: {e}"
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_rejoin_moves_the_tunnel_with_the_cluster_address() {
        use super::{Identity, NodeRole, rejoin_tunnel_ip};
        let old = |tunnel: Option<&str>| Identity {
            cluster_id: "c".into(),
            node_id: "n".into(),
            raft_id: 7,
            name: "node-a".into(),
            role: NodeRole::Agent,
            advertise: "192.0.2.11:8842".parse().unwrap(),
            tunnel_ip: tunnel.map(|t| t.parse().unwrap()),
            ca_fingerprint: "ab".into(),
            seeds: vec![],
        };
        let new = "198.51.100.7:8842".parse().unwrap();
        let ip = |s: &str| Some(s.parse().unwrap());
        // It followed the cluster address, or had none of its own: it moves.
        assert_eq!(
            rejoin_tunnel_ip(None, Some(&old(Some("192.0.2.11"))), new),
            ip("198.51.100.7")
        );
        assert_eq!(
            rejoin_tunnel_ip(None, Some(&old(None)), new),
            ip("198.51.100.7")
        );
        // One set apart stays; one asked for wins.
        assert_eq!(
            rejoin_tunnel_ip(None, Some(&old(Some("203.0.113.5"))), new),
            ip("203.0.113.5")
        );
        assert_eq!(
            rejoin_tunnel_ip(ip("203.0.113.9"), Some(&old(None)), new),
            ip("203.0.113.9")
        );
        // No identity left: the cluster keeps what it has.
        assert_eq!(rejoin_tunnel_ip(None, None, new), None);
    }

    use super::*;
    use crate::datastore::record::{self, NodeRow};

    /// A standalone host forming a cluster takes its datastore rows along:
    /// left under `local`, no member rewrote them, and every datastore
    /// counted one node too many.
    #[test]
    fn rekeying_a_node_moves_its_datastore_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("g.db")).unwrap();
        let row = NodeRow {
            reachable: true,
            free_bytes: 7,
            ..Default::default()
        };
        record::put_row(&db, "ds1", crate::node::LOCAL_NODE, Some(&row)).unwrap();
        record::put_row(&db, "ds1", "other", Some(&row)).unwrap();
        rekey_node(&db, crate::node::LOCAL_NODE, "n1", None).unwrap();
        let rows = record::rows(&db, "ds1").unwrap();
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["n1", "other"]);
        assert_eq!(rows["n1"].free_bytes, 7);
    }

    /// An old copy a move left on a standalone host (spec/24-storage.md S54)
    /// is the same node's to remove once it has an id of its own.
    #[test]
    fn rekeying_a_node_takes_along_what_it_is_to_remove() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("g.db")).unwrap();
        let ds = serde_json::json!({
            "id": "nfs", "name": "nfs", "driver": {"kind": "shared-dir", "path": "/srv/glidex/nfs"},
            "created_at": 1,
        });
        let _: record::Datastore = serde_json::from_value(ds.clone()).unwrap();
        let disk = serde_json::json!({
            "node": "local", "left_behind": [
                {"datastore": "local", "by": "local", "format": "raw"},
                {"datastore": "nfs", "by": "local", "format": "raw"},
            ],
        });
        db.write(
            Origin::Migration,
            |tx| -> Result<(), crate::store::StoreError> {
                tx.open_table(TableId::Datastores.definition())?
                    .insert("nfs", ds.to_string().as_bytes())?;
                tx.open_table(TableId::Disks.definition())?
                    .insert("d", disk.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
        rekey_node(&db, crate::node::LOCAL_NODE, "n1", None).unwrap();
        let txn = db.begin_read().unwrap();
        let t = txn.open_table(TableId::Disks.definition()).unwrap();
        let d: Value = serde_json::from_slice(t.get("d").unwrap().unwrap().value()).unwrap();
        assert_eq!(d["node"], "n1");
        assert_eq!(
            d["left_behind"],
            serde_json::json!([
                {"datastore": "local", "node": "n1", "by": "n1", "format": "raw"},
                // A shared datastore's file is on no node.
                {"datastore": "nfs", "by": "n1", "format": "raw"},
            ])
        );
    }
}
