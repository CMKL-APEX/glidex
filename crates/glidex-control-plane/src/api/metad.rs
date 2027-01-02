//! The control plane's side of the metadata endpoint
//! (spec/29-workload-identity.md W11, §7): `metad.sock`, which only
//! glidex-metad's Unix user may use. metad says where a guest request came
//! from: the peer address of a VM port (`glidex_ovs::metadata::peer_address`,
//! W3), the VM a Cloud Hypervisor VM's shim named over the relay, or a QEMU
//! guest's vsock CID (§7.2). This finds the running VM on this node behind
//! it and answers for it. metad holds no key; a VM it names must be running
//! here, as the shim that named it is.

use super::issuer::{self, ResolvedVm};
use super::{App, AppState, PeerUid, err};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Mutex;

/// What metad asks: where a guest's request came from (one of `peer`,
/// `vm`, `cid`), and for an identity token its audience and lifetime.
#[derive(Debug, Deserialize)]
pub struct Ask {
    #[serde(default)]
    pub peer: Option<String>,
    #[serde(default)]
    pub vm: Option<String>,
    #[serde(default)]
    pub cid: Option<u32>,
    #[serde(default)]
    pub audience: Option<String>,
    #[serde(default)]
    pub ttl: Option<u64>,
    /// For the guest agent's `wait`: the VM it last saw, and how long to
    /// hold the request when that is this VM and there is nothing to do
    /// (spec/33-agent-sandboxes.md D26).
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub hold_ms: Option<u64>,
    /// For the agent's freeze report: the checkpoint it froze for (D29).
    #[serde(default)]
    pub checkpoint: Option<String>,
}

pub fn router(app: AppState) -> Router {
    Router::new()
        .route("/v1/instance", post(instance))
        .route("/v1/identity", post(identity))
        .route("/v1/glidex/token", post(glidex_token))
        .route("/v1/agent/wait", post(agent_wait))
        .route("/v1/agent/forked", post(agent_forked))
        .route("/v1/agent/frozen", post(agent_frozen))
        .layer(middleware::from_fn_with_state(app.clone(), only_metad))
        .with_state(app)
}

/// Only glidex-metad's user (`metad_user`), by its peer uid.
async fn only_metad(State(app): State<AppState>, req: Request, next: Next) -> Response {
    let ok = req
        .extensions()
        .get::<PeerUid>()
        .is_some_and(|PeerUid(uid)| {
            nix::unistd::User::from_name(&app.auth.config.metad_user)
                .ok()
                .flatten()
                .is_some_and(|u| u.uid.as_raw() == *uid)
        });
    if !ok {
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "only glidex-metad may use this socket",
        )
        .into_response();
    }
    next.run(req).await
}

/// The running VM on this node `ask` points at: its id. Who it is
/// (project, tenant) is resolved where the answer is made, since an
/// agent's cache holds only its own VMs.
async fn vm_id_of(app: &App, ask: &Ask) -> Result<String, super::ApiErr> {
    let local = || async {
        app.manager
            .list_vms()
            .await
            .into_iter()
            .filter(|v| app.manager.is_local(v))
            .collect::<Vec<_>>()
    };
    match (&ask.peer, &ask.vm, ask.cid) {
        (Some(peer), None, None) => vm_of_port(app, peer).await,
        (None, Some(vm), None) => {
            let vms = local().await;
            vsock_owner(vms.iter().map(|v| (v.id.as_str(), &v.status)), |v, _| {
                v == vm
            })
            .map(str::to_string)
            .ok_or_else(|| unknown_vm("no running VM on this node has that id"))
        }
        (None, None, Some(cid)) => {
            let vms = local().await;
            vsock_owner(vms.iter().map(|v| (v.id.as_str(), &v.status)), |_, st| {
                st.instance.as_ref().and_then(|i| i.vsock_cid) == Some(cid)
            })
            .map(str::to_string)
            .ok_or_else(|| unknown_vm("no running VM on this node has that vsock CID"))
        }
        _ => Err(err(
            StatusCode::BAD_REQUEST,
            "invalid",
            "name one of peer, vm and cid",
        )),
    }
}

fn unknown_vm(m: &str) -> super::ApiErr {
    err(StatusCode::NOT_FOUND, "unknown_vm", m)
}

/// The one live VM (running or paused, with an instance) that `is` picks.
/// Two that match answer for neither.
fn vsock_owner<'a>(
    vms: impl Iterator<Item = (&'a str, &'a crate::models::VmStatus)>,
    is: impl Fn(&str, &crate::models::VmStatus) -> bool,
) -> Option<&'a str> {
    use crate::models::VmPhase;
    let mut found = vms.filter(|(id, st)| {
        matches!(st.phase, VmPhase::Running | VmPhase::Paused)
            && st.instance.is_some()
            && is(id, st)
    });
    let (id, _) = found.next()?;
    found.next().is_none().then_some(id)
}

/// The VM on this node whose NIC has the port behind `peer`.
async fn vm_of_port(app: &App, peer: &str) -> Result<String, super::ApiErr> {
    let unknown = || {
        err(
            StatusCode::NOT_FOUND,
            "unknown_port",
            "no running VM on this node has that port",
        )
    };
    let ip: Ipv4Addr = peer.parse().map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "invalid",
            "peer is an IPv4 address",
        )
    })?;
    let index = glidex_ovs::metadata::index_of(ip).ok_or_else(unknown)?;
    let vms = app.manager.list_vms().await;
    owner_of(
        vms.iter()
            .filter(|v| app.manager.is_local(v))
            .map(|v| (v.id.as_str(), &v.status)),
        index,
    )
    .map(str::to_string)
    .ok_or_else(unknown)
}

/// The one live VM whose attached port holds `index`. A stopped VM may
/// still list a NIC whose detach failed, and netd may since have given its
/// index to another VM's port: only a running or paused VM with the port
/// up counts, and two claims to one index answer for neither.
fn owner_of<'a>(
    vms: impl Iterator<Item = (&'a str, &'a crate::models::VmStatus)>,
    index: u16,
) -> Option<&'a str> {
    use crate::models::VmPhase;
    let mut found = vms.filter(|(_, st)| {
        matches!(st.phase, VmPhase::Running | VmPhase::Paused)
            && st
                .nics
                .iter()
                .any(|n| n.port_ok && n.metadata_index == Some(index))
    });
    let (id, _) = found.next()?;
    found.next().is_none().then_some(id)
}

/// Answers already given: the same one until 80% of its lifetime (W8,
/// §4.4), so a guest asking often signs and writes nothing. Keyed by the
/// VM and its service account, never by the peer address: a port's index
/// passes to another VM once that port is gone.
struct Given {
    answer: Value,
    issued_at: u64,
    lifetime: u64,
}

fn given() -> &'static Mutex<HashMap<String, Given>> {
    static G: std::sync::OnceLock<Mutex<HashMap<String, Given>>> = std::sync::OnceLock::new();
    G.get_or_init(Default::default)
}

/// `key`'s answer while fresh, with `expires_in` what remains of it.
fn reuse(key: &str, now: u64) -> Option<Value> {
    let mut g = given().lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|_, v| now < v.issued_at + v.lifetime * 4 / 5);
    let v = g.get(key)?;
    let mut a = v.answer.clone();
    a["expires_in"] = (v.issued_at + v.lifetime - now).into();
    Some(a)
}

fn remember(key: String, answer: &Value, lifetime: u64, now: u64) {
    given().lock().unwrap_or_else(|e| e.into_inner()).insert(
        key,
        Given {
            answer: answer.clone(),
            issued_at: now,
            lifetime,
        },
    );
}

/// What a guest asks, about a VM resolved on its node: answered there when
/// writes go there, else by the leader (W2, §15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Instance,
    Identity,
    GlidexToken,
    /// A fork's agent ran the post-fork hook: bring its NICs up
    /// (spec/33-agent-sandboxes.md D27).
    Forked,
}

/// A question the leader answers for a node (`/cluster/v1/metadata`).
#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct Question {
    pub vm_id: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<u64>,
}

/// The answer about `vm`, signed and recorded here (writes go here).
fn answer_here(app: &App, vm: &ResolvedVm, q: &Question) -> Result<Value, super::ApiErr> {
    let id = &vm.identity;
    if q.kind == Kind::Instance {
        return Ok(json!({
            "vm_id": id.vm_id, "name": id.vm_name, "project": id.project,
            "tenant": id.tenant, "cluster": id.cluster,
        }));
    }
    let now = crate::auth::store::now();
    let audience = q.audience.as_deref().unwrap_or("");
    let key = match q.kind {
        Kind::Identity => format!(
            "identity|{}|{:?}|{audience}|{:?}",
            id.vm_id, id.service_account, q.ttl
        ),
        _ => format!("glidex|{}|{:?}", id.vm_id, id.service_account),
    };
    if let Some(a) = reuse(&key, now) {
        return Ok(a);
    }
    let (answer, lifetime) = match q.kind {
        Kind::Identity => {
            let token =
                issuer::sign_identity(app, &vm.directory, id, audience, q.ttl, vm.token_ttl)?;
            let ttl = crate::directory::workload::vm_ttl(q.ttl, vm.token_ttl)
                .unwrap_or(crate::directory::workload::DEFAULT_TTL_SECS);
            (json!({ "token": token, "expires_in": ttl }), ttl)
        }
        _ => {
            let (token, ttl) = issuer::vm_glidex_token(app, vm, None)?;
            (
                json!({
                    "access_token": token,
                    "token_type": "Bearer",
                    "expires_in": ttl,
                    "endpoint": crate::service::tenancy::api_endpoint(&app.auth.config, &app.manager),
                }),
                ttl,
            )
        }
    };
    remember(key, &answer, lifetime, now);
    Ok(answer)
}

/// Ask the leader, as this node (its certificate on :8842).
async fn ask_leader(app: &App, q: &Question) -> Result<Value, super::ApiErr> {
    let unavailable = |m: String| err(StatusCode::SERVICE_UNAVAILABLE, "leader_unavailable", m);
    let body = bytes::Bytes::from(serde_json::to_vec(q).map_err(|e| unavailable(e.to_string()))?);
    let reply = match (app.manager.node_link(), app.manager.cluster()) {
        (Some(link), _) => link.post_leader(LEADER_PATH, body).await,
        (None, Some(c)) => c.post_leader(LEADER_PATH, body).await,
        (None, None) => return Err(unavailable("not in a cluster".into())),
    }
    .map_err(unavailable)?;
    let v: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
    if reply.status.is_success() {
        return Ok(v);
    }
    Err(err(
        reply.status,
        v["error"].as_str().unwrap_or("leader_refused"),
        v["message"]
            .as_str()
            .unwrap_or("the leader refused")
            .to_string(),
    ))
}

/// The leader's path for metadata questions from nodes.
pub const LEADER_PATH: &str = "/cluster/v1/metadata";

/// The leader's answer for node `node` (from its certificate): only about a
/// running VM placed on that node (spec/14-clustering.md §12.3).
pub async fn leader_answer(app: &App, node: &str, q: &Question) -> Result<Value, super::ApiErr> {
    let refused = || {
        err(
            StatusCode::FORBIDDEN,
            "not_placed_here",
            "that VM isn't placed on the asking node",
        )
    };
    let vm = app.manager.get_vm(&q.vm_id).await.map_err(|_| refused())?;
    if vm.status.placement.as_ref().map(|p| p.node.as_str()) != Some(node) {
        return Err(refused());
    }
    if q.kind == Kind::Forked {
        return forked_here(app, &vm).await;
    }
    let resolved = issuer::vm_identity(app, &q.vm_id).await?;
    answer_here(app, &resolved, q)
}

/// Answer `kind` for the guest behind `peer`.
async fn answer(app: &App, ask: &Ask, kind: Kind) -> Result<Value, super::ApiErr> {
    let q = Question {
        vm_id: vm_id_of(app, ask).await?,
        kind,
        audience: ask.audience.clone(),
        ttl: ask.ttl,
    };
    // Tokens are signed and recorded where writes go (19-tenancy.md D53); a
    // node that can't write asks the leader, as itself.
    if app.auth.tenants.can_write() {
        let vm = issuer::vm_identity(app, &q.vm_id).await?;
        answer_here(app, &vm, &q)
    } else {
        ask_leader(app, &q).await
    }
}

async fn reply(app: AppState, ask: Ask, kind: Kind) -> Response {
    match answer(&app, &ask, kind).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `/v1/instance`: what the VM is.
async fn instance(State(app): State<AppState>, Json(ask): Json<Ask>) -> Response {
    reply(app, ask, Kind::Instance).await
}

/// `/v1/identity`: an identity token for the audience asked (§4.2).
async fn identity(State(app): State<AppState>, Json(ask): Json<Ask>) -> Response {
    reply(app, ask, Kind::Identity).await
}

/// `/v1/glidex/token`: a glidex token for the VM's service account (W6).
async fn glidex_token(State(app): State<AppState>, Json(ask): Json<Ask>) -> Response {
    reply(app, ask, Kind::GlidexToken).await
}

/// The guest agent's VM, asked over vsock only (spec/33-agent-sandboxes.md
/// D26): over the network, a fork's held port isn't there to ask from,
/// and the agent's answers aren't the network's.
async fn agent_vm(app: &App, ask: &Ask) -> Result<crate::models::Vm, super::ApiErr> {
    if ask.peer.is_some() {
        return Err(err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "the guest agent asks over vsock only",
        ));
    }
    let id = vm_id_of(app, ask).await?;
    app.manager
        .get_vm(&id)
        .await
        .map_err(|_| unknown_vm("no running VM on this node has that id"))
}

/// A fork whose post-fork hook is still to run: its guest hasn't been
/// seen running yet, or has and its agent hasn't reported (D27).
fn hook_waiting(vm: &crate::models::Vm) -> bool {
    vm.spec.fork_of.is_some()
        && (vm.status.restore_pending
            || vm.status.post_fork == Some(crate::models::PostFork::Pending))
}

/// `/v1/agent/wait` (D26, D27, D29): what the guest agent asking is, and
/// what it is to do (`action`). In a fork whose hook is still to run,
/// `fork`, with what the hook needs: each NIC's MAC as its guest has it
/// (its parent's) and its own; metad adds the host's random bytes and
/// time. Otherwise the VM's next order (`freeze` or `thaw`, with its
/// `checkpoint`), waiting for one up to `hold_ms` when the agent already
/// knows this VM, or `none`.
async fn agent_wait(State(app): State<AppState>, Json(ask): Json<Ask>) -> Response {
    let answer = async {
        let vm = agent_vm(&app, &ask).await?;
        app.manager.agents.seen(&vm.id);
        let mut a = json!({
            "vm_id": vm.id,
            "hostname": crate::cloud_init::sanitize_hostname(&vm.name),
        });
        if hook_waiting(&vm) {
            let manager = app.manager.clone();
            let v = vm.clone();
            let nics = tokio::task::spawn_blocking(move || manager.fork_nic_macs(&v))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
                .map_err(|e| err(StatusCode::SERVICE_UNAVAILABLE, "fork_unreadable", e))?;
            a["fork"] = json!({
                "nics": nics.iter().map(|(was, mac)| json!({ "was": was, "mac": mac })).collect::<Vec<_>>(),
            });
            a["action"] = json!("fork");
            return Ok(a);
        }
        let hold = match ask.since.as_deref() {
            Some(s) if s == vm.id => std::time::Duration::from_millis(ask.hold_ms.unwrap_or(0)),
            _ => std::time::Duration::ZERO,
        };
        match app.manager.agents.next_order(&vm.id, hold).await {
            Some(o) => {
                a["action"] = json!(o.action());
                a["checkpoint"] = json!(o.checkpoint());
            }
            None => a["action"] = json!("none"),
        }
        Ok::<_, super::ApiErr>(a)
    };
    match answer.await {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `/v1/agent/frozen` (D29): the agent froze its guest's filesystems for
/// a checkpoint, which is waiting for it on this node.
async fn agent_frozen(State(app): State<AppState>, Json(ask): Json<Ask>) -> Response {
    let answer = async {
        let vm = agent_vm(&app, &ask).await?;
        let Some(c) = ask.checkpoint.as_deref().filter(|c| !c.is_empty()) else {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "which checkpoint the filesystems were frozen for",
            ));
        };
        app.manager.agents.frozen(&vm.id, c);
        Ok::<_, super::ApiErr>(json!({ "vm_id": vm.id, "checkpoint": c }))
    };
    match answer.await {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `/v1/agent/forked` (D27): a fork's agent ran the hook. Its NICs held
/// down come up, as the fork's own doing, where writes go (the leader in
/// a cluster); its controller then records `post_fork: done`. A fork whose
/// hook timed out is refused: its owner brings it up (`nic-up`).
async fn agent_forked(State(app): State<AppState>, Json(ask): Json<Ask>) -> Response {
    let answer = async {
        let vm = agent_vm(&app, &ask).await?;
        if !hook_waiting(&vm) {
            let why = if vm.status.post_fork == Some(crate::models::PostFork::TimedOut) {
                "its post-fork hook timed out: its owner brings its NICs up with nic-up"
            } else {
                "this VM isn't a fork waiting for its post-fork hook"
            };
            return Err(err(StatusCode::CONFLICT, "not_waiting", why));
        }
        let v = if app.auth.tenants.can_write() {
            forked_here(&app, &vm).await?
        } else {
            let q = Question {
                vm_id: vm.id.clone(),
                kind: Kind::Forked,
                audience: None,
                ttl: None,
            };
            ask_leader(&app, &q).await?
        };
        app.manager.agents.report(&vm.id);
        app.manager
            .queue
            .add(crate::controller::queue::Key::Vm(vm.id.clone()));
        Ok::<_, super::ApiErr>(v)
    };
    match answer.await {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Bring fork `vm`'s held NICs up, written here.
async fn forked_here(app: &App, vm: &crate::models::Vm) -> Result<Value, super::ApiErr> {
    if vm.spec.fork_of.is_none() {
        return Err(err(
            StatusCode::CONFLICT,
            "not_waiting",
            "this VM isn't a fork",
        ));
    }
    let n = app
        .manager
        .bring_held_nics_up(&vm.id, &format!("vm:{}", vm.id))
        .await
        .map_err(|e| err(StatusCode::CONFLICT, "nics_not_up", e.to_string()))?;
    Ok(json!({ "nics_up": n }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(phase: crate::models::VmPhase, index: u16, port_ok: bool) -> crate::models::VmStatus {
        crate::models::VmStatus {
            phase,
            nics: vec![crate::models::NicStatus {
                network: "n".into(),
                nic_index: 0,
                mac: "02:00:00:00:00:01".into(),
                port: Some("gx00000000-0".into()),
                ipv4: None,
                port_ok,
                metadata_index: Some(index),
                backend: None,
                vfio: None,
                down: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn only_a_live_vm_with_its_port_up_owns_an_index() {
        use crate::models::VmPhase::*;
        let stale = status(Stopped, 3, true);
        let live = status(Running, 3, true);
        let paused = status(Paused, 4, true);
        let down = status(Running, 5, false);
        let vms = || {
            [
                ("stale", &stale),
                ("live", &live),
                ("paused", &paused),
                ("down", &down),
            ]
            .into_iter()
        };
        assert_eq!(
            owner_of(vms(), 3),
            Some("live"),
            "the stopped VM's old claim is ignored"
        );
        assert_eq!(owner_of(vms(), 4), Some("paused"));
        assert_eq!(owner_of(vms(), 5), None, "port not up");
        assert_eq!(owner_of(vms(), 6), None);
        let twin = status(Running, 3, true);
        let both = [("live", &live), ("twin", &twin)];
        assert_eq!(owner_of(both.into_iter(), 3), None, "two claims: neither");
    }

    /// Over vsock: a live VM with an instance, by its id or its CID; a
    /// stopped VM's stale CID, or two claims to one, answer for none.
    #[test]
    fn a_vsock_caller_is_one_live_instance() {
        use crate::models::VmPhase::*;
        let with = |phase, cid: Option<u32>| {
            let mut st = status(phase, 1, true);
            st.instance = Some(
                serde_json::from_value(json!({
                    "instance_id": "i", "runner": { "kind": "detached" }, "boot_id": "b",
                    "launched_generation": 1, "launched_at": 0, "vsock_cid": cid,
                }))
                .unwrap(),
            );
            st
        };
        let (live, stale, ch, paused) = (
            with(Running, Some(3)),
            with(Stopped, Some(4)),
            with(Running, None),
            with(Paused, Some(5)),
        );
        let mut none = status(Running, 2, true);
        none.instance = None;
        let vms = || {
            [
                ("live", &live),
                ("stale", &stale),
                ("ch", &ch),
                ("paused", &paused),
                ("none", &none),
            ]
            .into_iter()
        };
        let cid = |c: u32| {
            move |_: &str, st: &crate::models::VmStatus| {
                st.instance.as_ref().and_then(|i| i.vsock_cid) == Some(c)
            }
        };
        assert_eq!(vsock_owner(vms(), cid(3)), Some("live"));
        assert_eq!(vsock_owner(vms(), cid(4)), None, "stopped");
        assert_eq!(vsock_owner(vms(), cid(5)), Some("paused"));
        let id = |want: &'static str| move |v: &str, _: &crate::models::VmStatus| v == want;
        assert_eq!(vsock_owner(vms(), id("ch")), Some("ch"));
        assert_eq!(vsock_owner(vms(), id("stale")), None);
        assert_eq!(vsock_owner(vms(), id("none")), None, "no instance");
        let twin = with(Running, Some(3));
        let both = [("live", &live), ("twin", &twin)];
        assert_eq!(vsock_owner(both.into_iter(), cid(3)), None);
    }

    #[test]
    fn answers_are_reused_until_80_percent_of_their_life() {
        let a = json!({ "token": "t1", "expires_in": 900 });
        remember("test|vm-a".into(), &a, 900, 1_000);
        assert_eq!(reuse("test|vm-a", 1_100).unwrap()["expires_in"], 800);
        assert_eq!(reuse("test|vm-a", 1_719).unwrap()["token"], "t1");
        assert!(reuse("test|vm-a", 1_720).is_none(), "past 80%");
        assert!(reuse("test|vm-b", 1_100).is_none(), "another VM's own");
    }
}
