//! The node API on :8842 (spec/14-clustering.md §4): Raft, joins, read index and
//! forwarded requests. Every route but the CA download and the join request
//! needs a certificate the cluster issued; Raft, forwarding and the CA key
//! need a *server's* (§12.3).

#![allow(clippy::result_large_err)] // handlers' checks return the Response to send, as in api/mod.rs

use super::net::PeerCert;
use super::raft::{Rpc, SnapshotHandle};
use super::runtime::Cluster;
use crate::node::{Node, NodeRole, NodeSpec};
use crate::store::{Origin, TableId};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use redb::ReadableTable as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use tower::ServiceExt;

type Ctx = State<Arc<Cluster>>;

pub fn router(c: Arc<Cluster>) -> Router {
    Router::new()
        .route("/cluster/v1/ca", get(get_ca).put(put_ca))
        .route(
            "/cluster/v1/secrets-key",
            axum::routing::put(put_secrets_key),
        )
        .route("/cluster/v1/ca/settle", post(ca_settle))
        .route("/cluster/v1/join", post(join))
        .route("/cluster/v1/join/ready", post(join_ready))
        .route("/cluster/v1/rejoin", post(rejoin))
        .route("/cluster/v1/renew", post(renew))
        .route("/cluster/v1/dpu-chassis-cert", post(dpu_chassis_cert))
        .route("/cluster/v1/import", post(import_create))
        .route("/cluster/v1/import/{plan}", get(import_poll))
        .route("/cluster/v1/import/{plan}/cancel", post(import_cancel))
        .route("/cluster/v1/departure/{plan}", get(departure_get))
        .route("/cluster/v1/departure/{plan}/ack", post(departure_ack))
        .route("/cluster/v1/read-index", post(read_index))
        .route(super::transfer::ELECT_PATH, post(elect))
        .route("/cluster/v1/status", get(status))
        .route("/cluster/v1/list", get(node_list))
        .route("/cluster/v1/watch", get(node_watch))
        .route("/cluster/v1/heartbeat", post(heartbeat))
        .route("/cluster/v1/status-write", post(status_write))
        .route(crate::api::metad::LEADER_PATH, post(metadata))
        .route("/cluster/v1/ledger", post(ledger_ship))
        .route("/cluster/v1/vms/{id}/console", get(relay_console))
        .route("/cluster/v1/migrations/{id}/stream", get(relay_migration))
        .route("/cluster/v1/vms/{id}/console-log", get(relay_console_log))
        .route("/cluster/v1/vms/{id}/stats", get(relay_stats))
        .route("/cluster/v1/images/{id}/file", get(image_file))
        .route(
            "/cluster/v1/uploads/{id}",
            get(upload_state)
                .put(upload_range)
                .layer(axum::extract::DefaultBodyLimit::max(
                    crate::images::upload::MAX_RANGE as usize + 4096,
                )),
        )
        .route("/cluster/v1/uploads/{id}/finish", post(upload_finish))
        .route("/cluster/v1/raw", post(raw_write))
        .route("/cluster/v1/auth", post(auth_call))
        .route("/cluster/v1/console-ticket", post(redeem_console_ticket))
        .route("/cluster/v1/ovn-status", get(ovn_status))
        .route("/cluster/v1/topology", get(topology))
        .route("/cluster/v1/devices/{address}/{op}", post(device_op))
        .route(
            "/cluster/v1/host/{*rest}",
            axum::routing::any(host_authorized),
        )
        .route("/raft/append", post(raft_append))
        .route("/raft/vote", post(raft_vote))
        .route("/raft/snapshot", post(raft_snapshot))
        .fallback(forwarded)
        .with_state(c)
}

fn fail(status: StatusCode, code: &str, msg: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": code, "message": msg.into() })),
    )
        .into_response()
}

/// The caller's certificate, issued by this cluster; `server` insists on a
/// server's.
fn peer(c: &Cluster, p: Option<Extension<PeerCert>>, server: bool) -> Result<PeerCert, Response> {
    let Some(Extension(p)) = p else {
        return Err(fail(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "a node certificate is required",
        ));
    };
    if let Err(why) = c.check_peer(&p) {
        return Err(refused(why));
    }
    if server && !p.server {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "forbidden",
            "only a server may do this",
        ));
    }
    Ok(p)
}

/// A peer the cluster won't talk to. A revoked certificate is a node that
/// was removed, forgotten or detached: it says so, so the node (and whoever
/// runs `gxctl` on it) knows it is no longer a member and how to go on.
fn refused(why: &str) -> Response {
    if why == REVOKED {
        return fail(
            StatusCode::UNAUTHORIZED,
            NODE_REMOVED,
            "this node is no longer a member of the cluster (removed, forgotten or detached): on it, run `sudo glidex-install --leave` to make it a standalone host",
        );
    }
    fail(StatusCode::UNAUTHORIZED, "unauthenticated", why)
}

/// The error code of [`refused`] for a revoked certificate.
pub const NODE_REMOVED: &str = "node_removed";
/// [`Cluster::check_peer`]'s reason for a deny-listed certificate.
pub const REVOKED: &str = "certificate revoked";

/// Answer for a request that needs the leader and arrived elsewhere.
fn not_leader(c: &Cluster) -> Response {
    let leader = c.leader_addr();
    (StatusCode::MISDIRECTED_REQUEST, Json(json!({ "error": "not_leader", "message": "this server is not the leader", "leader": leader }))).into_response()
}

async fn get_ca(State(c): Ctx) -> Response {
    match c.files.read(c.files.trust()) {
        // The signing CA first: that is the one a token pins.
        Ok(t) => (
            StatusCode::OK,
            [("content-type", "application/x-pem-file")],
            c.ca_state().map(|s| s.trust_pem).unwrap_or(t),
        )
            .into_response(),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

/// `POST /cluster/v1/ca/settle` (servers, leader only): run a CA rotation
/// that is due before a server issues a token, and answer the CA the token
/// must pin (§12.5).
async fn ca_settle(State(c): Ctx, p: Option<Extension<PeerCert>>) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    if !c.node.as_ref().is_some_and(|n| n.is_leader()) {
        return not_leader(&c);
    }
    Json(json!({ "signing_fp": c.settle_ca().await })).into_response()
}

#[derive(Deserialize)]
struct CaKey {
    key_pem: String,
    /// The secrets key, base64 (spec/19-tenancy.md §13); servers only.
    #[serde(default)]
    secrets_kek: Option<String>,
    /// The one before it, while a rotation re-wraps the data keys.
    #[serde(default)]
    secrets_kek_previous: Option<String>,
    /// A rotation sends the new CA's certificate with its key (§12.5 step 1).
    #[serde(default)]
    cert_pem: Option<String>,
}

/// §5.8.2 step 2: the departing node fetches its bundle (or, after the
/// commit, its receipt). Only that node may.
async fn departure_get(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path(plan_id): axum::extract::Path<String>,
) -> Response {
    let Some(Extension(peer)) = p else {
        return fail(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "a node certificate is required",
        );
    };
    let Some(node) = &c.node else {
        return fail(StatusCode::CONFLICT, "not_a_server", "ask a server");
    };
    if !node.is_leader() {
        return not_leader(&c);
    }
    let Some(plan) =
        super::departure::read_plan(&c.db, &plan_id).filter(|p| p.node == peer.node_id)
    else {
        return fail(StatusCode::NOT_FOUND, "not_found", "no such plan");
    };
    // The commit revokes the node's certificate; it must still be able to
    // collect its receipt if the answer to its acknowledgement was lost.
    if let Err(why) = c.check_peer(&peer)
        && !(plan.state == "committed" && c.was_issued(&peer.serial))
    {
        return refused(why);
    }
    match plan.state.as_str() {
        "committed" => {
            Json(json!({ "state": "committed", "receipt": plan.receipt })).into_response()
        }
        "frozen" => {
            let db = c.db.clone();
            let b = tokio::task::spawn_blocking(move || {
                super::departure::build_bundle(
                    &db,
                    &plan.plan,
                    &plan.node,
                    &plan.options,
                    plan.started_at,
                )
            })
            .await;
            match b {
                Ok(b) => Json(json!({ "state": "frozen", "bundle": b })).into_response(),
                Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
            }
        }
        s => fail(StatusCode::GONE, "aborted", format!("the plan is {s}")),
    }
}

/// §5.9 step 3: a standalone host asks to import its resources. Nothing is
/// committed: the answer is a plan that waits for an administrator.
async fn import_create(State(c): Ctx, Json(req): Json<super::import::ImportRequest>) -> Response {
    let Some(node) = &c.node else {
        return fail(
            StatusCode::CONFLICT,
            "not_a_server",
            "this node does not take imports",
        );
    };
    if !node.is_leader() {
        return not_leader(&c);
    }
    let me = c.clone();
    match tokio::task::spawn_blocking(move || me.create_import_plan(req)).await {
        Ok(Ok((plan, secret))) => Json(json!({ "plan": plan.plan, "secret": secret, "summary": plan.summary, "problems": plan.problems, "expires_at": plan.expires_at })).into_response(),
        Ok(Err(super::import::ImportError::Conflict(m))) => fail(StatusCode::CONFLICT, "conflict", m),
        Ok(Err(super::import::ImportError::Invalid(m))) => fail(StatusCode::FORBIDDEN, "invalid_token", m),
        Ok(Err(e)) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

/// The host polls its plan with the secret it was given.
async fn import_poll(
    State(c): Ctx,
    headers: HeaderMap,
    axum::extract::Path(plan_id): axum::extract::Path<String>,
) -> Response {
    let Some(node) = &c.node else {
        return fail(StatusCode::CONFLICT, "not_a_server", "ask a server");
    };
    if !node.is_leader() {
        return not_leader(&c);
    }
    let secret = headers
        .get("x-import-secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    match c.poll_import(&plan_id, secret) {
        Some(p) => Json(json!({ "state": p.state, "problems": p.problems, "summary": p.summary, "result": p.result })).into_response(),
        None => fail(StatusCode::NOT_FOUND, "not_found", "no such plan"),
    }
}

/// The host stopped waiting: withdraw the plan, unless it already committed
/// (then the answer carries the result and the host switches after all).
async fn import_cancel(
    State(c): Ctx,
    headers: HeaderMap,
    axum::extract::Path(plan_id): axum::extract::Path<String>,
) -> Response {
    let Some(node) = &c.node else {
        return fail(StatusCode::CONFLICT, "not_a_server", "ask a server");
    };
    if !node.is_leader() {
        return not_leader(&c);
    }
    let secret = headers
        .get("x-import-secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let me = c.clone();
    match tokio::task::spawn_blocking(move || me.cancel_import(&plan_id, &secret)).await {
        Ok(Ok(None)) => Json(json!({ "state": "rejected" })).into_response(),
        Ok(Ok(Some(p))) => Json(json!({ "state": p.state, "result": p.result })).into_response(),
        Ok(Err(super::import::ImportError::NotFound(_))) => {
            fail(StatusCode::NOT_FOUND, "not_found", "no such plan")
        }
        Ok(Err(e)) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
struct AckBody {
    sha256: String,
}

/// §5.8.2 step 3: the node holds the bundle; the cluster commits.
async fn departure_ack(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path(plan_id): axum::extract::Path<String>,
    Json(b): Json<AckBody>,
) -> Response {
    let peer = match peer(&c, p, false) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(node) = &c.node else {
        return fail(StatusCode::CONFLICT, "not_a_server", "ask a server");
    };
    if !node.is_leader() {
        return not_leader(&c);
    }
    if super::departure::read_plan(&c.db, &plan_id).is_none_or(|p| p.node != peer.node_id) {
        return fail(StatusCode::NOT_FOUND, "not_found", "no such plan");
    }
    match c.commit_departure(&plan_id, &b.sha256).await {
        Ok(r) => Json(r).into_response(),
        Err(super::departure::DepartureError::Conflict(m)) => {
            fail(StatusCode::CONFLICT, "conflict", m)
        }
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
struct RenewRequest {
    csr: String,
}

/// §12.5 step 3 and expiry: a node with a valid certificate gets a new one
/// for the same node id from the signing CA.
async fn renew(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    Json(req): Json<RenewRequest>,
) -> Response {
    let peer = match peer(&c, p, false) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(node) = &c.node else {
        return fail(
            StatusCode::CONFLICT,
            "not_a_server",
            "this node does not sign certificates",
        );
    };
    if !node.is_leader() {
        return not_leader(&c);
    }
    let Some(ca) = c.signing_ca() else {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "this server holds no CA key",
        );
    };
    // The address the cluster has for it: a change of address goes
    // through rejoin, which records the new one (D34, D36).
    let addresses: Vec<std::net::IpAddr> =
        match crate::node::NodeStore::new(c.db.clone()).get(&peer.node_id) {
            Ok(Some(n)) if !n.status.phase.is_tombstone() => {
                n.status.advertise.map(|a| a.ip()).into_iter().collect()
            }
            _ => {
                return fail(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    "this node is not a member",
                );
            }
        };
    let (cert_pem, info) = match ca.sign_node(
        &req.csr,
        &peer.node_id,
        peer.server,
        super::pki::NODE_VALIDITY_DAYS,
        &addresses,
    ) {
        Ok(v) => v,
        Err(e) => return fail(StatusCode::BAD_REQUEST, "invalid_csr", e.to_string()),
    };
    let db = c.db.clone();
    let r = tokio::task::spawn_blocking(move || {
        db.write(Origin::Api, |tx| -> Result<(), JoinWriteError> {
            tx.open_table(TableId::IssuedCerts.definition())?
                .insert(&info.serial, serde_json::to_vec(&json!({ "node": info.node_id, "kind": "node", "issuer": info.issuer_fingerprint, "not_after": info.not_after }))?.as_slice())?;
            Ok(())
        })
        .map_err(|e| e.0)
    })
    .await;
    // The bundle to install comes with the certificate, so a node that missed the replicated row can still verify it.
    let trust = c
        .ca_state()
        .map(|s| s.trust_pem)
        .or_else(|| c.files.read(c.files.trust()).ok())
        .unwrap_or_default();
    match r {
        Ok(Ok(())) => Json(json!({ "cert_pem": cert_pem, "trust_pem": trust })).into_response(),
        Ok(Err(e)) => fail(StatusCode::CONFLICT, "conflict", e),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

/// spec/31-dpu.md §8.3: a member node gets its DPU's chassis certificate
/// (`node:<its id>-dpu`) from the signing CA. The CSR comes from the DPU,
/// which keeps the key; a node can only ask for its own DPU's chassis.
async fn dpu_chassis_cert(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    Json(req): Json<RenewRequest>,
) -> Response {
    let peer = match peer(&c, p, false) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(node) = &c.node else {
        return fail(
            StatusCode::CONFLICT,
            "not_a_server",
            "this node does not sign certificates",
        );
    };
    if !node.is_leader() {
        return not_leader(&c);
    }
    let Some(ca) = c.signing_ca() else {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "this server holds no CA key",
        );
    };
    match crate::node::NodeStore::new(c.db.clone()).get(&peer.node_id) {
        Ok(Some(n)) if !n.status.phase.is_tombstone() => {}
        _ => {
            return fail(
                StatusCode::FORBIDDEN,
                "forbidden",
                "this node is not a member",
            );
        }
    }
    let (cert_pem, info) =
        match ca.sign_dpu_chassis(&req.csr, &peer.node_id, super::pki::NODE_VALIDITY_DAYS) {
            Ok(v) => v,
            Err(e) => return fail(StatusCode::BAD_REQUEST, "invalid_csr", e.to_string()),
        };
    let db = c.db.clone();
    let r = tokio::task::spawn_blocking(move || {
        db.write(Origin::Api, |tx| -> Result<(), JoinWriteError> {
            tx.open_table(TableId::IssuedCerts.definition())?
                .insert(&info.serial, serde_json::to_vec(&json!({ "node": peer.node_id, "kind": "dpu-chassis", "issuer": info.issuer_fingerprint, "not_after": info.not_after }))?.as_slice())?;
            Ok(())
        })
        .map_err(|e| e.0)
    })
    .await;
    let trust = c
        .ca_state()
        .map(|s| s.trust_pem)
        .or_else(|| c.files.read(c.files.trust()).ok())
        .unwrap_or_default();
    match r {
        Ok(Ok(())) => Json(json!({ "cert_pem": cert_pem, "trust_pem": trust })).into_response(),
        Ok(Err(e)) => fail(StatusCode::CONFLICT, "conflict", e),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

/// A new server receives the CA key from the leader (D20). It never goes
/// through the Raft log.
async fn put_ca(State(c): Ctx, p: Option<Extension<PeerCert>>, Json(b): Json<CaKey>) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    if c.role() != NodeRole::Server {
        return fail(
            StatusCode::CONFLICT,
            "not_a_server",
            "agents never hold the CA key",
        );
    }
    if let Some(cert) = &b.cert_pem {
        // A rotation: a new CA, whose certificate matches the key it came with.
        return match super::pki::Ca::from_pem(cert, &b.key_pem)
            .map_err(|e| e.to_string())
            .and_then(|ca| c.stage_next_ca(&ca).map_err(|e| e.to_string()))
        {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(e) => fail(StatusCode::BAD_REQUEST, "invalid", e),
        };
    }
    let trust = match c.files.read(c.files.trust()) {
        Ok(t) => t,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    };
    // Only a key that matches the cluster's CA is accepted.
    let mut found = None;
    for pem in trust.split_inclusive("-----END CERTIFICATE-----") {
        if let Ok(ca) = super::pki::Ca::from_pem(pem.trim_start(), &b.key_pem)
            && ca.public_key_fingerprint().ok().as_deref()
                == Some(c.identity.ca_fingerprint.as_str())
        {
            found = Some(ca);
        }
    }
    let Some(ca) = found else {
        return fail(
            StatusCode::BAD_REQUEST,
            "invalid",
            "that key does not match the cluster CA",
        );
    };
    if let Err(e) = c.files.save_ca_key(ca.key_pem()) {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string());
    }
    *c.ca.lock().unwrap() = Some(ca);
    // The secrets key travels with the CA key, and only with a valid one.
    if let Some(k) = &b.secrets_kek
        && let Err(e) = install_secrets_key(&c, k, b.secrets_kek_previous.as_deref())
    {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("installing the secrets key: {e}"),
        );
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Decode and install the secrets key (and the previous one, base64).
fn install_secrets_key(c: &Cluster, key: &str, previous: Option<&str>) -> Result<(), String> {
    use base64::Engine;
    let b64 = |v: &str| {
        base64::engine::general_purpose::STANDARD
            .decode(v)
            .map_err(|e| e.to_string())
    };
    let bytes = zeroize::Zeroizing::new(b64(key)?);
    let prev = previous.map(b64).transpose()?.map(zeroize::Zeroizing::new);
    c.secrets
        .get()
        .ok_or_else(|| "nothing holds the secrets key here".to_string())?
        .install_kek(&bytes, prev.as_deref().map(|v| v.as_slice()))
}

#[derive(Deserialize)]
struct SecretsKeyBody {
    kek: String,
    previous: Option<String>,
}

/// The leader rotates the secrets key (spec/19-tenancy.md §13): each server
/// takes the new key and keeps the previous one until the data keys are
/// re-wrapped. Never through the Raft log.
async fn put_secrets_key(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    Json(b): Json<SecretsKeyBody>,
) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    if c.role() != NodeRole::Server {
        return fail(
            StatusCode::CONFLICT,
            "not_a_server",
            "agents never hold the secrets key",
        );
    }
    match install_secrets_key(&c, &b.kek, b.previous.as_deref()) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("installing the secrets key: {e}"),
        ),
    }
}

#[derive(Serialize, Deserialize)]
pub struct JoinRequest {
    pub token: String,
    pub csr: String,
    pub name: String,
    pub role: NodeRole,
    pub node_id: String,
    pub raft_id: u64,
    pub advertise: SocketAddr,
    #[serde(default)]
    pub tunnel_ip: Option<IpAddr>,
}

#[derive(Serialize, Deserialize)]
pub struct JoinResponse {
    pub cluster_id: String,
    pub node_id: String,
    pub cert_pem: String,
    pub trust_pem: String,
    /// Rejoin only: the node's Raft state can't be trusted, so it must start
    /// from nothing and come back as a learner (D18).
    #[serde(default)]
    pub raft_fresh: bool,
    /// Rejoin only: the server is outside the Raft group and comes back as a learner.
    #[serde(default)]
    pub rejoin_raft: bool,
    /// Rejoin only: what the cluster knows the node as.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub role: Option<NodeRole>,
    #[serde(default)]
    pub raft_id: Option<u64>,
    /// A server joining, or rejoining after a forget (which kicked it from
    /// OVN's NB and SB clusters), while OVN is on: its OVN databases join the
    /// cluster's afresh, whatever files it has (glidex#641). The node keeps
    /// this in a local file, which no replicated write can undo. Not while
    /// OVN is off: a forget then kicks no one, and when OVN is turned on the
    /// oldest server must create the databases, not join the others.
    #[serde(default)]
    pub ovn_join: bool,
}

/// Whether the cluster's OVN setting is on. There is none until OVN is
/// first turned on; a cluster turned on the old way, by the file, has its
/// setting written by the leader within seconds (`migrate_ovn_settings`).
fn ovn_on(db: &crate::store::Db) -> bool {
    crate::ovn_settings::read(db).is_some_and(|s| s.enabled)
}

/// §5.2 step 3: check the token, sign the certificate, record the node.
/// D37: a node may not take an address another live node holds, its cluster
/// address or its tunnel address. A join or rejoin names its own addresses,
/// and a host with a token could otherwise claim another node's: dials to a
/// known node check its id (D35), but OVN's tunnels would send that node's
/// traffic here. Loopback tunnels are left alone: they never cross hosts, and
/// a cluster run on one machine (the tests) shares one.
fn address_taken(
    nodes: &[Node],
    me: &str,
    advertise: SocketAddr,
    tunnel: Option<IpAddr>,
) -> Option<String> {
    let tunnel = tunnel.unwrap_or(advertise.ip());
    nodes
        .iter()
        .filter(|n| n.meta.id != me && !n.status.phase.is_tombstone())
        .find_map(|n| {
            let theirs = n.status.tunnel_ip.or(n.status.advertise.map(|a| a.ip()));
            if n.status.advertise == Some(advertise) {
                Some(format!("{advertise} is node {}'s address", n.spec.name))
            } else if theirs == Some(tunnel) && !tunnel.is_loopback() {
                Some(format!("{tunnel} is node {}'s tunnel address", n.spec.name))
            } else {
                None
            }
        })
}

async fn join(State(c): Ctx, Json(req): Json<JoinRequest>) -> Response {
    let Some(node) = &c.node else {
        return fail(
            StatusCode::CONFLICT,
            "not_a_server",
            "this node does not take joins",
        );
    };
    if !node.is_leader() {
        return not_leader(&c);
    }
    let Some(ca) = c.signing_ca() else {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "this server holds no CA key",
        );
    };
    let db = c.db.clone();
    let (token, name, role) = (req.token.clone(), req.name.clone(), req.role);
    let result = tokio::task::spawn_blocking(move || -> Result<(), Response> {
        let rec = super::tokens::consume(&db, &token)
            .map_err(|e| fail(StatusCode::FORBIDDEN, "invalid_token", e.to_string()))?;
        match rec.kind {
            super::tokens::TokenKind::Join { role: allowed, .. } if allowed == role => Ok(()),
            super::tokens::TokenKind::Join { role: allowed, .. } => Err(fail(
                StatusCode::FORBIDDEN,
                "invalid_token",
                format!("this token is for {allowed:?} nodes, not {role:?}"),
            )),
            super::tokens::TokenKind::Rejoin { .. } => Err(fail(
                StatusCode::FORBIDDEN,
                "invalid_token",
                "a rejoin token can't be used to join",
            )),
        }?;
        let _ = name;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(r)) => return r,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
    let server = req.role == NodeRole::Server;
    let (cert_pem, info) = match ca.sign_node(
        &req.csr,
        &req.node_id,
        server,
        super::pki::NODE_VALIDITY_DAYS,
        &[req.advertise.ip()],
    ) {
        Ok(v) => v,
        Err(e) => return fail(StatusCode::BAD_REQUEST, "invalid_csr", e.to_string()),
    };
    let db = c.db.clone();
    let cluster_id = c.identity.cluster_id.clone();
    let rec = req;
    let trust_pem = c.files.read(c.files.trust()).unwrap_or_default();
    let out = tokio::task::spawn_blocking(move || {
        let nodes = crate::node::NodeStore::new(db.clone());
        let existing = nodes.list().map_err(|e| e.to_string())?;
        if existing.iter().any(|n| n.meta.id == rec.node_id || (!n.status.phase.is_tombstone() && n.spec.name == rec.name)) {
            return Err(format!("a node named {} or with that id already exists", rec.name));
        }
        if existing.iter().any(|n| n.status.raft_id == Some(rec.raft_id)) {
            return Err("that Raft id is taken".to_string());
        }
        if let Some(e) = address_taken(&existing, &rec.node_id, rec.advertise, rec.tunnel_ip) {
            return Err(e);
        }
        let mut n = Node::new(&rec.node_id, NodeSpec { name: rec.name.clone(), role: rec.role, unschedulable: false, labels: Default::default(), br_int_datapath: Default::default(), bridge_mappings: Default::default(), drop_spare_files_before: None, cordoned_devices: Default::default() });
        n.status.advertise = Some(rec.advertise);
        n.status.tunnel_ip = rec.tunnel_ip.or(Some(rec.advertise.ip()));
        n.status.raft_id = (rec.role == NodeRole::Server).then_some(rec.raft_id);
        db.write(Origin::Api, |tx| -> Result<(), JoinWriteError> {
            tx.open_table(TableId::Nodes.definition())?.insert(&n.meta.id, serde_json::to_vec(&n)?.as_slice())?;
            tx.open_table(TableId::IssuedCerts.definition())?
                .insert(&info.serial, serde_json::to_vec(&json!({ "node": info.node_id, "kind": "node", "issuer": info.issuer_fingerprint, "not_after": info.not_after }))?.as_slice())?;
            Ok(())
        })
        .map_err(|e| e.0)?;
        Ok(rec.node_id)
    })
    .await;
    match out {
        Ok(Ok(node_id)) => Json(JoinResponse {
            cluster_id,
            node_id,
            cert_pem,
            trust_pem,
            raft_fresh: false,
            rejoin_raft: false,
            name: None,
            role: None,
            raft_id: None,
            ovn_join: server && ovn_on(&c.db),
        })
        .into_response(),
        Ok(Err(e)) => fail(StatusCode::CONFLICT, "conflict", e),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

/// §5.7: a repaired host, or one whose certificate expired or `node.db` was
/// lost, comes back as the same node: a new certificate for the same id.
async fn rejoin(State(c): Ctx, Json(req): Json<JoinRequest>) -> Response {
    let Some(node) = &c.node else {
        return fail(
            StatusCode::CONFLICT,
            "not_a_server",
            "this node does not take joins",
        );
    };
    if !node.is_leader() {
        return not_leader(&c);
    }
    let Some(ca) = c.signing_ca() else {
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "this server holds no CA key",
        );
    };
    let db = c.db.clone();
    let token = req.token.clone();
    let for_node = req.node_id.clone();
    // Checked before it is used up: a request for another node doesn't burn it.
    let consumed = tokio::task::spawn_blocking(move || {
        let rec = super::tokens::peek(&db, &token)?;
        if !matches!(&rec.kind, super::tokens::TokenKind::Rejoin { node, .. } if *node == for_node)
        {
            return Ok(rec);
        }
        super::tokens::consume(&db, &token)
    })
    .await;
    let (target, raft_intact) = match consumed {
        Ok(Ok(rec)) => match rec.kind {
            super::tokens::TokenKind::Rejoin { node, raft_intact } => (node, raft_intact),
            _ => {
                return fail(
                    StatusCode::FORBIDDEN,
                    "invalid_token",
                    "this is a join token, not a rejoin token",
                );
            }
        },
        Ok(Err(e)) => return fail(StatusCode::FORBIDDEN, "invalid_token", e.to_string()),
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    };
    if req.node_id != target {
        return fail(
            StatusCode::FORBIDDEN,
            "invalid_token",
            "this token is for another node",
        );
    }
    let store = crate::node::NodeStore::new(c.db.clone());
    let mut rec = match store.get(&target) {
        Ok(Some(n)) => n,
        _ => return fail(StatusCode::NOT_FOUND, "not_found", "no such node"),
    };
    if !matches!(
        rec.status.phase,
        crate::node::NodePhase::Active
            | crate::node::NodePhase::Draining
            | crate::node::NodePhase::Forgotten
    ) {
        return fail(
            StatusCode::CONFLICT,
            "conflict",
            format!("the node is {:?}: its id is retired", rec.status.phase),
        );
    }
    let tunnel = req.tunnel_ip.or(rec.status.tunnel_ip);
    match store.list() {
        Ok(all) => {
            if let Some(e) = address_taken(&all, &target, req.advertise, tunnel) {
                return fail(StatusCode::CONFLICT, "address_taken", e);
            }
        }
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
    let server = rec.spec.role == NodeRole::Server;
    let (cert_pem, info) = match ca.sign_node(
        &req.csr,
        &target,
        server,
        super::pki::NODE_VALIDITY_DAYS,
        &[req.advertise.ip()],
    ) {
        Ok(v) => v,
        Err(e) => return fail(StatusCode::BAD_REQUEST, "invalid_csr", e.to_string()),
    };
    // D18: a voter that lost its log must not vote again as itself. It leaves
    // the group here, and comes back through the learner path.
    let raft_fresh = server && !raft_intact;
    if raft_fresh
        && let (Some(rid), Some(raft)) = (rec.status.raft_id, &c.node)
        && let Err(e) = raft.remove_members([rid].into_iter().collect()).await
    {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "rejoin_failed",
            format!("could not remove the old voter: {e}"),
        );
    }
    let was_forgotten = rec.status.phase == crate::node::NodePhase::Forgotten;
    if was_forgotten {
        rec.status.phase = crate::node::NodePhase::Active;
        rec.spec.unschedulable = false;
        rec.status.awaiting_confirmation = false;
    }
    rec.status.advertise = Some(req.advertise);
    rec.status.tunnel_ip = req.tunnel_ip.or(rec.status.tunnel_ip);
    rec.status.ready = crate::models::Tristate::Unknown;
    rec.status.ready_reason = Some("Rejoining".into());
    rec.meta.resource_version += 1;
    let trust_pem = c
        .ca_state()
        .map(|s| s.trust_pem)
        .or_else(|| c.files.read(c.files.trust()).ok())
        .unwrap_or_default();
    let db = c.db.clone();
    let cluster_id = c.identity.cluster_id.clone();
    let (name, role, raft_id) = (rec.spec.name.clone(), rec.spec.role, rec.status.raft_id);
    // A server outside the group (forgotten, or its log not trusted) comes back
    // through the learner path, which also hands it the CA key.
    let member =
        raft_id.is_some_and(|rid| node.voters().contains(&rid) || node.learners().contains(&rid));
    let rejoin_raft = server && (raft_fresh || !member);
    let r = tokio::task::spawn_blocking(move || {
        db.write(Origin::Api, |tx| -> Result<(), JoinWriteError> {
            tx.open_table(TableId::Nodes.definition())?.insert(&rec.meta.id, serde_json::to_vec(&rec)?.as_slice())?;
            // Its old certificates stop working: the new one replaces them (§5.7).
            Cluster::deny_certs(tx, &rec.meta.id, "replaced at rejoin")?;
            tx.open_table(TableId::IssuedCerts.definition())?
                .insert(&info.serial, serde_json::to_vec(&json!({ "node": info.node_id, "kind": "node", "issuer": info.issuer_fingerprint, "not_after": info.not_after }))?.as_slice())?;
            Ok(())
        })
        .map_err(|e| e.0)
    })
    .await;
    match r {
        Ok(Ok(())) => Json(JoinResponse {
            cluster_id,
            node_id: target,
            cert_pem,
            trust_pem,
            raft_fresh,
            rejoin_raft,
            name: Some(name),
            role: Some(role),
            raft_id,
            ovn_join: server && was_forgotten && ovn_on(&c.db),
        })
        .into_response(),
        Ok(Err(e)) => fail(StatusCode::CONFLICT, "conflict", e),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

/// §5.2 step 4: the new server's Raft is up; add it as a learner, promote it
/// when that leaves an odd number of voters, and hand it the CA key (D20).
async fn join_ready(State(c): Ctx, p: Option<Extension<PeerCert>>) -> Response {
    let peer = match peer(&c, p, true) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(node) = &c.node else {
        return fail(
            StatusCode::CONFLICT,
            "not_a_server",
            "this node does not take joins",
        );
    };
    if !node.is_leader() {
        return not_leader(&c);
    }
    let rec = match crate::node::NodeStore::new(c.db.clone()).get(&peer.node_id) {
        Ok(Some(n)) => n,
        _ => return fail(StatusCode::NOT_FOUND, "not_found", "no such node"),
    };
    let (Some(raft_id), Some(addr)) = (rec.status.raft_id, rec.status.advertise) else {
        return fail(
            StatusCode::CONFLICT,
            "conflict",
            "the node has no Raft id or address",
        );
    };
    if let Err(e) = node.add_learner(raft_id, &addr.to_string()).await {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "join_failed",
            e.to_string(),
        );
    }
    // Voters are 1, 3 or 5 (§5.11): a pair of learners is promoted together
    // when that makes an odd number, never one by one.
    let voters = node.voters();
    let learners: Vec<_> = node.learners().into_iter().collect();
    let promoted = if voters.len() % 2 == 1 && learners.len() >= 2 && voters.len() + 2 <= 5 {
        let mut next = voters.clone();
        next.extend(learners.iter().take(2));
        node.set_voters(next).await.is_ok()
    } else {
        false
    };
    if let Some(ca) = c.signing_ca() {
        let mut body = json!({ "key_pem": ca.key_pem() });
        if let Some(s) = c.secrets.get() {
            use base64::Engine;
            let (kek, previous) = s.kek();
            let b64 = |v: &[u8]| base64::engine::general_purpose::STANDARD.encode(v);
            body["secrets_kek"] = json!(b64(&kek));
            if let Some(p) = previous {
                body["secrets_kek_previous"] = json!(b64(&p));
            }
        }
        let r = c
            .client
            .request(
                crate::cluster::net::Target::node(&rec.meta.id, addr),
                hyper::Method::PUT,
                "/cluster/v1/ca",
                &[("content-type", "application/json".into())],
                body.to_string().into(),
            )
            .await;
        if let Err(e) = r {
            tracing::warn!(node = %peer.node_id, "could not send the CA key: {}", e);
        }
    }
    Json(json!({ "promoted": promoted, "voters": node.voters().len(), "learners": node.learners().len() })).into_response()
}

async fn read_index(State(c): Ctx, p: Option<Extension<PeerCert>>) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    let Some(node) = &c.node else {
        return fail(StatusCode::CONFLICT, "not_a_server", "not a server");
    };
    c.transfer_settled(super::transfer::settle_limit(node))
        .await;
    if !node.is_leader() {
        return not_leader(&c);
    }
    match node
        .raft
        .get_read_log_id(glidex_raftstore::openraft::ReadPolicy::ReadIndex)
        .await
    {
        Ok((read, _)) => Json(json!({ "index": read.log_id().index })).into_response(),
        Err(_) => not_leader(&c),
    }
}

/// The leader hands leadership to this voter (D38): start an election now.
/// Only the leader this voter knows may ask, or any server could unseat it.
async fn elect(State(c): Ctx, p: Option<Extension<PeerCert>>) -> Response {
    let p = match peer(&c, p, true) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(node) = &c.node else {
        return fail(StatusCode::CONFLICT, "not_a_server", "not a server");
    };
    let caller = match crate::node::NodeStore::new(c.db.clone()).get(&p.node_id) {
        Ok(n) => n.and_then(|n| n.status.raft_id),
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    };
    if caller.is_none() || caller != node.leader() {
        return fail(
            StatusCode::FORBIDDEN,
            "forbidden",
            "only the leader may ask a voter to stand",
        );
    }
    if !node.voters().contains(&node.id) {
        return fail(
            StatusCode::CONFLICT,
            "not_a_voter",
            "this server is not a voter",
        );
    }
    match node.raft.trigger().elect(false).await {
        Ok(()) => Json(json!({ "standing": true })).into_response(),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

async fn status(State(c): Ctx, p: Option<Extension<PeerCert>>) -> Response {
    if let Err(r) = peer(&c, p, false) {
        return r;
    }
    Json(super::manage::status_of(&c)).into_response()
}

/// A request's body, at most `limit` bytes (`413` past it). Read only once
/// the caller is known, so a stranger's body is never taken in.
async fn body_within(req: Request, limit: usize) -> Result<bytes::Bytes, Response> {
    axum::body::to_bytes(req.into_body(), limit)
        .await
        .map_err(|e| {
            fail(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                format!("body over {limit} bytes, or unreadable: {e}"),
            )
        })
}

/// A write set as a member forwards it, and room around it.
const WRITE_SET_BODY: usize = crate::store::MAX_WRITE_SET_BYTES + 64 * 1024;

/// A JSON body of at most `limit` bytes.
async fn json_within<T: serde::de::DeserializeOwned>(
    req: Request,
    limit: usize,
) -> Result<T, Response> {
    let body = body_within(req, limit).await?;
    serde_json::from_slice(&body)
        .map_err(|e| fail(StatusCode::BAD_REQUEST, "bad_request", e.to_string()))
}

/// Appends up to the leader's largest (`MAX_APPEND_BYTES`): axum's default
/// of 2 MB refused a write set over it on every retry, and the log stopped
/// there (prism, 2026-11-03).
async fn raft_append(State(c): Ctx, p: Option<Extension<PeerCert>>, req: Request) -> Response {
    raft_rpc(
        c,
        p,
        Rpc::Append,
        req,
        glidex_raftstore::store::MAX_APPEND_BYTES,
    )
    .await
}

async fn raft_vote(State(c): Ctx, p: Option<Extension<PeerCert>>, req: Request) -> Response {
    raft_rpc(c, p, Rpc::Vote, req, 64 * 1024).await
}

async fn raft_rpc(
    c: Arc<Cluster>,
    p: Option<Extension<PeerCert>>,
    rpc: Rpc,
    req: Request,
    limit: usize,
) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    let body = match body_within(req, limit).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(node) = &c.node else {
        return fail(StatusCode::CONFLICT, "not_a_server", "not a server");
    };
    match node.service.handle(rpc, &body).await {
        Ok(out) => (StatusCode::OK, [("content-type", "application/json")], out).into_response(),
        Err(e) => fail(StatusCode::BAD_REQUEST, "bad_request", e.to_string()),
    }
}

/// The snapshot arrives as a stream: it is written to a file, never held in
/// memory (§6.2).
async fn raft_snapshot(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    headers: HeaderMap,
    req: Request,
) -> Response {
    use base64::Engine;
    use http_body_util::BodyExt;
    use tokio::io::AsyncWriteExt;
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    let Some(node) = &c.node else {
        return fail(StatusCode::CONFLICT, "not_a_server", "not a server");
    };
    let Some(h) = headers
        .get("x-glidex-snapshot")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| base64::engine::general_purpose::STANDARD.decode(v).ok())
    else {
        return fail(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "missing snapshot header",
        );
    };
    let dir = c.files.raft().join("snapshots");
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string());
    }
    let path = dir.join(format!("recv-{}.snap", super::pki::hex(&rand8())));
    let write = async {
        let mut f = tokio::fs::File::create(&path).await?;
        let mut body = req.into_body();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(std::io::Error::other)?;
            if let Some(d) = frame.data_ref() {
                f.write_all(d).await?;
            }
        }
        f.sync_all().await
    };
    if let Err(e) = write.await {
        let _ = tokio::fs::remove_file(&path).await;
        return fail(StatusCode::BAD_REQUEST, "bad_request", e.to_string());
    }
    let _ = SnapshotHandle::default();
    match node.service.handle_snapshot(&h, path.clone()).await {
        Ok(out) => (StatusCode::OK, [("content-type", "application/json")], out).into_response(),
        Err(e) => {
            let _ = tokio::fs::remove_file(&path).await;
            fail(StatusCode::BAD_REQUEST, "bad_request", e.to_string())
        }
    }
}

fn rand8() -> [u8; 8] {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).unwrap();
    b
}

/// `/fwd/<path>`: an API request a follower authenticated and forwarded
/// (§6.4). Only a server may do it; the original principal travels in
/// `X-Glidex-Principal` and is trusted on that basis alone.
async fn forwarded(State(c): Ctx, p: Option<Extension<PeerCert>>, mut req: Request) -> Response {
    let peer = match peer(&c, p, true) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(path) = req.uri().path().strip_prefix("/fwd") else {
        return fail(StatusCode::NOT_FOUND, "not_found", "no such route");
    };
    if !c.node.as_ref().is_some_and(|n| n.is_leader()) {
        return not_leader(&c);
    }
    let Some(api) = c.api.get() else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the API is not up yet",
        );
    };
    let pq = match req.uri().query() {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    *req.uri_mut() = match pq.parse() {
        Ok(u) => u,
        Err(_) => return fail(StatusCode::BAD_REQUEST, "bad_request", "bad path"),
    };
    req.extensions_mut().insert(crate::api::Listener::Cluster);
    req.extensions_mut()
        .insert(crate::api::ForwardedBy(peer.node_id));
    match api.clone().oneshot(req).await {
        Ok(r) => r.map(Body::new),
        Err(never) => match never {},
    }
}

/// `GET /cluster/v1/ovn-status`: this node's OVN chassis and tunnels as its
/// Open vSwitch sees them (spec/16-clustering-ui.md §8b). Servers only.
async fn ovn_status(State(c): Ctx, p: Option<Extension<PeerCert>>) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    let Some(h) = c.handlers.get() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "not up yet");
    };
    match h.ovn_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(StatusCode::BAD_GATEWAY, "netd_error", e),
    }
}

/// `GET /cluster/v1/topology`: this node's NUMA and PCIe topology
/// (spec/22-host-topology.md §3.2), for a server answering
/// `GET /nodes/{id}/topology`. Servers only.
async fn topology(State(c): Ctx, p: Option<Extension<PeerCert>>) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    let Some(h) = c.handlers.get() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "not up yet");
    };
    match tokio::task::spawn_blocking({
        let h = h.clone();
        move || h.topology()
    })
    .await
    {
        Ok(Some(v)) => Json(v).into_response(),
        _ => fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "no topology",
        ),
    }
}

/// `POST /cluster/v1/devices/{address}/{op}` (`prepare`, `prepare-rescan`,
/// `release`, …): prepare or
/// release this node's PCI device, for a server that authorized the
/// caller (spec/22-host-topology.md §5.3). Servers only.
async fn device_op(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path((address, op)): axum::extract::Path<(String, String)>,
) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    let Some(h) = c.handlers.get() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "not up yet");
    };
    let h = h.clone();
    match tokio::task::spawn_blocking(move || h.device_op(&address, &op)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err((code, msg))) => {
            let status = match code.as_str() {
                "not_found" => StatusCode::NOT_FOUND,
                "conflict" => StatusCode::CONFLICT,
                "invalid" | "invalid_argument" => StatusCode::BAD_REQUEST,
                _ => StatusCode::BAD_GATEWAY,
            };
            fail(status, &code, msg)
        }
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

/// The same request without what this router added (the matched route's
/// path parameters): the API router matches it again from scratch, and its
/// handlers' `Path` extractors would otherwise see this route's `{*rest}`
/// too. A connection upgrade (WebSocket) carries over.
fn fresh(req: Request) -> Request {
    let (mut parts, body) = req.into_parts();
    let upgrade = parts.extensions.remove::<hyper::upgrade::OnUpgrade>();
    parts.extensions = axum::http::Extensions::new();
    if let Some(u) = upgrade {
        parts.extensions.insert(u);
    }
    Request::from_parts(parts, body)
}

/// Run `req` through this node's API; the answer says which node ran it,
/// unless an inner hop already did.
async fn serve_marked(c: &Cluster, req: Request) -> Response {
    let Some(api) = c.api.get() else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the API is not up yet",
        );
    };
    let mut r = match api.clone().oneshot(req).await {
        Ok(r) => r.map(Body::new),
        Err(never) => match never {},
    };
    if !r
        .headers()
        .contains_key(crate::api::relay::SERVED_BY_HEADER)
        && let Ok(v) = axum::http::HeaderValue::from_str(&c.identity.node_id)
    {
        r.headers_mut()
            .insert(crate::api::relay::SERVED_BY_HEADER, v);
    }
    r
}

/// `/cluster/v1/host/<path>`: a host-local request a server authorized for
/// this node's host (spec/28-host-page.md W2). Servers only.
async fn host_authorized(State(c): Ctx, p: Option<Extension<PeerCert>>, req: Request) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    let mut req = fresh(req);
    if let Err(r) = crate::api::relay::accept_authorized(&mut req, &c.identity.node_id) {
        return r;
    }
    serve_marked(&c, req).await
}

/// Any error of recording a joining node, as text.
struct JoinWriteError(String);

macro_rules! join_err {
    ($($t:ty),*) => {$(impl From<$t> for JoinWriteError { fn from(e: $t) -> Self { JoinWriteError(e.to_string()) } })*};
}
join_err!(
    crate::store::StoreError,
    redb::TableError,
    redb::StorageError,
    serde_json::Error
);

/// Tables a follower may ask the leader to write to directly: what
/// authentication touches (sessions, tokens, users, identities, teams) and
/// the audit log.
const RAW_TABLES: [TableId; 6] = [
    TableId::Sessions,
    TableId::ApiTokens,
    TableId::Audit,
    TableId::Users,
    TableId::Identities,
    TableId::Teams,
];

async fn raw_write(State(c): Ctx, p: Option<Extension<PeerCert>>, req: Request) -> Response {
    let me = match peer(&c, p, true) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let ops: Vec<crate::store::Op> = match json_within(req, WRITE_SET_BODY).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !c.node.as_ref().is_some_and(|n| n.is_leader()) {
        return not_leader(&c);
    }
    // A server may also report on itself: its own node record, nothing else of `nodes`.
    let own_node =
        |o: &crate::store::Op| o.table() == TableId::Nodes && o.key() == me.node_id.as_bytes();
    if let Some(op) = ops
        .iter()
        .find(|o| !RAW_TABLES.contains(&o.table()) && !own_node(o))
    {
        return fail(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("a server may not write {} this way", op.table().name()),
        );
    }
    let db = c.db.clone();
    let r = tokio::task::spawn_blocking(move || {
        db.write(Origin::Auth, |tx| -> Result<(), JoinWriteError> {
            for op in &ops {
                let key =
                    std::str::from_utf8(op.key()).map_err(|e| JoinWriteError(e.to_string()))?;
                let mut t = tx.open_table(op.table().definition())?;
                match op {
                    crate::store::Op::Put { value, .. } => t.insert(key, value)?,
                    crate::store::Op::Delete { .. } => {
                        t.remove(key)?;
                    }
                }
            }
            Ok(())
        })
    })
    .await;
    match r {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.0),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
struct AuthCall {
    op: String,
    args: serde_json::Value,
}

/// Named identity operations a follower can't do itself.
#[derive(Deserialize)]
struct RedeemTicket {
    principal: crate::authz::Ent,
    vm: String,
    ticket: String,
}

/// `POST /cluster/v1/console-ticket`: a server redeems, on the leader that
/// issued it, the console ticket a browser brought it (spec/11-security.md
/// decision 21). Only a server may ask: it vouches for the principal, as it
/// does for a forwarded request.
async fn redeem_console_ticket(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    Json(r): Json<RedeemTicket>,
) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    if !c.is_leader() {
        return not_leader(&c);
    }
    let Some(app) = c.app.get() else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the API isn't up yet",
        );
    };
    let redeemed = app.auth.redeem_ticket_of(&r.principal, &r.vm, &r.ticket);
    Json(json!({ "redeemed": redeemed })).into_response()
}

async fn auth_call(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    Json(call): Json<AuthCall>,
) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    if !c.node.as_ref().is_some_and(|n| n.is_leader()) {
        return not_leader(&c);
    }
    let db = c.db.clone();
    let r = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        match call.op.as_str() {
            "identity" => {
                let a = &call.args;
                let s = |k: &str| a[k].as_str().unwrap_or("").to_string();
                let store =
                    crate::auth::store::IdentityStore::new(db).map_err(|e| e.to_string())?;
                let u = store
                    .user_for_identity(
                        &s("provider"),
                        &s("subject"),
                        &s("display_name"),
                        a["email"].as_str().map(String::from),
                        true,
                    )
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(u).map_err(|e| e.to_string())
            }
            other => Err(format!("unknown operation {other}")),
        }
    })
    .await;
    match r {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => fail(StatusCode::BAD_REQUEST, "bad_request", e),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

/// The caller's own node id; nodes only ever ask about themselves.
fn caller(c: &Cluster, p: Option<Extension<PeerCert>>) -> Result<PeerCert, Response> {
    peer(c, p, false)
}

/// `GET /cluster/v1/list`: everything this node is entitled to (§6.5).
async fn node_list(State(c): Ctx, p: Option<Extension<PeerCert>>) -> Response {
    let me = match caller(&c, p) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if let Err(e) = c.read_barrier().await {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "cluster_unavailable", e);
    }
    let db = c.db.clone();
    let node = me.node_id.clone();
    let out = tokio::task::spawn_blocking(move || {
        // The revision first: the data is at least that new, and a watch
        // from it replays whatever the data already includes.
        let revision = db.revision();
        super::sync::snapshot_for(&db, &node).map(|ws| (revision, ws))
    })
    .await;
    match out {
        Ok(Ok((revision, ws))) => Json(json!({ "revision": revision, "ws": ws })).into_response(),
        Ok(Err(e)) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
struct WatchQuery {
    from: u64,
    #[serde(default)]
    wait_secs: Option<u64>,
}

/// `GET /cluster/v1/watch?from=<revision>`: the changes after `from` that
/// concern the caller; waits for some when there are none. `410` when `from`
/// is older than this server remembers: list again.
async fn node_watch(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Query(q): axum::extract::Query<WatchQuery>,
) -> Response {
    let me = match caller(&c, p) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(log) = c.log.clone() else {
        return fail(StatusCode::CONFLICT, "not_a_server", "not a server");
    };
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(q.wait_secs.unwrap_or(20).min(60));
    let mut rx = log.subscribe();
    loop {
        match log.after(q.from, 500) {
            None => {
                return fail(
                    StatusCode::GONE,
                    "gone",
                    "that revision is older than this server remembers: list again",
                );
            }
            Some((upto, entries)) => {
                let mut out = Vec::new();
                for (index, ws) in entries {
                    let f = super::sync::filter_for(&c.db, &me.node_id, &ws);
                    if !f.ops.is_empty() {
                        out.push(json!({ "index": index, "ws": f }));
                    }
                }
                if !out.is_empty() || upto > q.from || tokio::time::Instant::now() >= deadline {
                    return Json(json!({ "revision": upto, "entries": out })).into_response();
                }
            }
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let _ = tokio::time::timeout(left, rx.changed()).await;
    }
}

/// `POST /cluster/v1/heartbeat` (§7.2): leader only, kept in memory.
async fn heartbeat(State(c): Ctx, p: Option<Extension<PeerCert>>) -> Response {
    let me = match caller(&c, p) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !c.node.as_ref().is_some_and(|n| n.is_leader()) {
        return not_leader(&c);
    }
    c.liveness.beat(&me.node_id);
    Json(json!({ "revision": c.db.revision() })).into_response()
}

/// `POST /cluster/v1/status-write` (§8.3): a node's write set, checked.
/// A node's metadata question about a VM of its own
/// (spec/29-workload-identity.md §15): the leader signs and records, for a VM
/// placed on the asking node only.
async fn metadata(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    Json(q): Json<crate::api::metad::Question>,
) -> Response {
    let me = match caller(&c, p) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !c.node.as_ref().is_some_and(|n| n.is_leader()) {
        return not_leader(&c);
    }
    let Some(app) = c.app.get() else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the API isn't up yet",
        );
    };
    match crate::api::metad::leader_answer(app, &me.node_id, &q).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn status_write(State(c): Ctx, p: Option<Extension<PeerCert>>, req: Request) -> Response {
    let me = match caller(&c, p) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let ws: crate::store::WriteSet = match json_within(req, WRITE_SET_BODY).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !c.node.as_ref().is_some_and(|n| n.is_leader()) {
        return not_leader(&c);
    }
    let cc = c.clone();
    let node = me.node_id.clone();
    let r = tokio::task::spawn_blocking(move || cc.apply_status_write(&node, ws)).await;
    match r {
        Ok(Ok(())) => Json(json!({ "index": c.db.revision() })).into_response(),
        Ok(Err(m)) => {
            tracing::warn!(node = %me.node_id, "refused a status write: {}", m);
            fail(StatusCode::CONFLICT, "refused", m)
        }
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

/// A VM of this node, for a relay (§8.4): only a server may ask, and only
/// about a VM placed here.
fn relay_target(c: &Cluster, p: Option<Extension<PeerCert>>, id: &str) -> Result<(), Response> {
    peer(c, p, true)?;
    match get_vm_placement(&c.db, id) {
        Some(n) if n == c.identity.node_id => Ok(()),
        _ => Err(fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "no such VM on this node",
        )),
    }
}

fn get_vm_placement(db: &crate::store::Db, id: &str) -> Option<String> {
    let txn = db.begin_read().ok()?;
    let t = txn.open_table(TableId::Vms.definition()).ok()?;
    let v: serde_json::Value = serde_json::from_slice(t.get(id).ok()??.value()).ok()?;
    v.pointer("/status/placement/node")?
        .as_str()
        .map(String::from)
}

/// The console as a raw stream: the server relays it to the browser.
async fn relay_console(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    mut req: Request,
) -> Response {
    if let Err(r) = relay_target(&c, p, &id) {
        return r;
    }
    let Some(on) = req.extensions_mut().remove::<hyper::upgrade::OnUpgrade>() else {
        return fail(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "this endpoint upgrades the connection",
        );
    };
    let sock = crate::paths::vm_paths(&id).console_socket;
    tokio::spawn(async move {
        let Ok(up) = on.await else { return };
        let Ok(mut unix) = tokio::net::UnixStream::connect(&sock).await else {
            return;
        };
        let mut up = hyper_util::rt::TokioIo::new(up);
        let _ = tokio::io::copy_bidirectional(&mut up, &mut unix).await;
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", "glidex-stream")
        .body(Body::empty())
        .unwrap()
}

/// A migration's stream, from its source's control plane (spec/32 §6):
/// joined to the receiving Cloud Hypervisor's `migration.sock` here.
async fn relay_migration(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    mut req: Request,
) -> Response {
    let from = match peer(&c, p, false) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let (placed, migration) = get_vm_migration(&c.db, &id);
    if let Err(why) = crate::controller::migration::may_relay(
        placed.as_deref(),
        migration.as_ref(),
        &c.identity.node_id,
        &from.node_id,
    ) {
        return fail(StatusCode::CONFLICT, "not_migrating", why);
    }
    let Some(on) = req.extensions_mut().remove::<hyper::upgrade::OnUpgrade>() else {
        return fail(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "this endpoint upgrades the connection",
        );
    };
    // Before answering: the source learns now if nothing receives here.
    let sock = crate::paths::vm_paths(&id).migration_socket;
    let mut hv = match tokio::net::UnixStream::connect(&sock).await {
        Ok(s) => s,
        Err(e) => {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "not_receiving",
                format!("no hypervisor receives the VM here: {e}"),
            );
        }
    };
    tokio::spawn(async move {
        let Ok(up) = on.await else { return };
        let mut up = hyper_util::rt::TokioIo::new(up);
        if let Err(e) = tokio::io::copy_bidirectional(&mut up, &mut hv).await {
            tracing::warn!(vm = %id, "relaying a migration: {e}");
        }
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", "glidex-stream")
        .body(Body::empty())
        .unwrap()
}

/// A VM's node and its migration record, as this node's copy has them.
fn get_vm_migration(
    db: &crate::store::Db,
    id: &str,
) -> (Option<String>, Option<crate::models::Migration>) {
    let read = || -> Option<serde_json::Value> {
        let txn = db.begin_read().ok()?;
        let t = txn.open_table(TableId::Vms.definition()).ok()?;
        serde_json::from_slice(t.get(id).ok()??.value()).ok()
    };
    let Some(v) = read() else {
        return (None, None);
    };
    let placed = v
        .pointer("/status/placement/node")
        .and_then(|n| n.as_str())
        .map(String::from);
    let migration = v
        .pointer("/status/migration")
        .and_then(|m| serde_json::from_value(m.clone()).ok());
    (placed, migration)
}

#[derive(Deserialize)]
struct LogQ {
    #[serde(default)]
    tail_bytes: Option<u64>,
    #[serde(default)]
    previous: bool,
}

async fn relay_console_log(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<LogQ>,
) -> Response {
    if let Err(r) = relay_target(&c, p, &id) {
        return r;
    }
    let paths = crate::paths::vm_paths(&id);
    let path = if q.previous {
        paths.previous_log()
    } else {
        paths.log
    };
    let tail = q.tail_bytes.unwrap_or(1 << 20).min(1 << 20);
    match crate::api::read_log_tail(path, tail, q.previous).await {
        Ok(Some(b)) => (
            StatusCode::OK,
            [("content-type", "application/octet-stream")],
            b,
        )
            .into_response(),
        Ok(None) => fail(StatusCode::NOT_FOUND, "not_found", "no rotated console log"),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

async fn relay_stats(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Err(r) = relay_target(&c, p, &id) {
        return r;
    }
    match c.handlers.get().and_then(|h| h.vm_stats(&id)) {
        Some(v) => Json(v).into_response(),
        None => fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "metering is not running on this node",
        ),
    }
}

/// `POST /cluster/v1/ledger` (§13.1): a node's closed hours, merged once.
async fn ledger_ship(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    Json(e): Json<crate::metering::ledger::Export>,
) -> Response {
    let me = match caller(&c, p) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !c.node.as_ref().is_some_and(|n| n.is_leader()) {
        return not_leader(&c);
    }
    let db = c.db.clone();
    let node = me.node_id.clone();
    let r =
        tokio::task::spawn_blocking(move || crate::metering::Ledger::attach(db).import(&node, &e))
            .await;
    match r {
        Ok(Ok(n)) => Json(json!({ "merged": n })).into_response(),
        Ok(Err(e)) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
struct PartQ {
    #[serde(default)]
    part: Option<String>,
}

#[derive(serde::Deserialize)]
struct OffsetQ {
    offset: u64,
}

fn upload_reply(r: Result<serde_json::Value, (u16, String)>) -> Response {
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err((code, msg)) => fail(
            StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            "upload",
            msg,
        ),
    }
}

/// `PUT /cluster/v1/uploads/{id}?offset=`: a range of an upload this node
/// stages, sent on by the leader (spec/36-image-service.md §5). Servers only.
async fn upload_range(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<OffsetQ>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    let Some(h) = c.handlers.get() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "not ready");
    };
    upload_reply(h.upload_range(&id, q.offset, body).await)
}

/// `GET /cluster/v1/uploads/{id}`: what an upload this node stages has
/// received. Servers only.
async fn upload_state(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    let Some(h) = c.handlers.get() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "not ready");
    };
    upload_reply(h.upload_state(&id).await)
}

/// `POST /cluster/v1/uploads/{id}/finish`: check and install an upload this
/// node stages; the leader then records the image. Servers only.
async fn upload_finish(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Err(r) = peer(&c, p, true) {
        return r;
    }
    let Some(h) = c.handlers.get() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "not ready");
    };
    upload_reply(h.upload_finish(&id).await)
}

/// A copy of an image file, for a node that needs one (§9.2). The image
/// library is shared, so any node of the cluster may ask.
async fn image_file(
    State(c): Ctx,
    p: Option<Extension<PeerCert>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<PartQ>,
) -> Response {
    use tokio::io::AsyncReadExt;
    if let Err(r) = caller(&c, p) {
        return r;
    }
    let Some(path) = c
        .handlers
        .get()
        .and_then(|h| h.image_file(&id, q.part.as_deref().unwrap_or("main")))
    else {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "this node has no such file",
        );
    };
    let Ok(f) = tokio::fs::File::open(&path).await else {
        return fail(
            StatusCode::NOT_FOUND,
            "not_found",
            "this node has no such file",
        );
    };
    let stream = futures_util::stream::unfold(f, |mut f| async move {
        let mut buf = vec![0u8; 256 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(bytes::Bytes::from(buf)), f))
            }
            Err(e) => Some((Err(e), f)),
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/octet-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_node_may_not_take_another_nodes_address() {
        use super::{Node, NodeRole, NodeSpec, address_taken};
        let node = |id: &str, adv: &str, tunnel: Option<&str>| {
            let mut n = Node::new(
                id,
                NodeSpec {
                    name: id.into(),
                    role: NodeRole::Agent,
                    unschedulable: false,
                    labels: Default::default(),
                    br_int_datapath: Default::default(),
                    bridge_mappings: Default::default(),
                    drop_spare_files_before: None,
                    cordoned_devices: Default::default(),
                },
            );
            n.status.advertise = Some(adv.parse().unwrap());
            n.status.tunnel_ip = tunnel.map(|t| t.parse().unwrap());
            n
        };
        let nodes = [
            node("a", "192.0.2.11:8842", None),
            node("b", "192.0.2.12:8842", Some("198.51.100.12")),
            node("l1", "127.0.0.1:9001", Some("127.0.0.1")),
        ];
        let at = |s: &str| s.parse().unwrap();
        let ip = |s: &str| Some(s.parse().unwrap());
        // Its own addresses, or new ones, are fine.
        assert_eq!(
            address_taken(&nodes, "a", at("192.0.2.11:8842"), None),
            None
        );
        assert_eq!(
            address_taken(&nodes, "a", at("203.0.113.5:8842"), None),
            None
        );
        // Another node's cluster address, or its tunnel address, is not.
        assert!(address_taken(&nodes, "a", at("192.0.2.12:8842"), None).is_some());
        assert!(address_taken(&nodes, "a", at("203.0.113.5:8842"), ip("198.51.100.12")).is_some());
        assert!(address_taken(&nodes, "b", at("203.0.113.5:8842"), ip("192.0.2.11")).is_some());
        // Loopback tunnels never cross hosts: one machine's nodes share one.
        assert_eq!(address_taken(&nodes, "a", at("127.0.0.1:9002"), None), None);
    }
}
