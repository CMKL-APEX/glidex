//! A hyperstor cluster's API in-process, for tests of what glidex asks of
//! it (spec/24-storage.md S41): mutual TLS on loopback with certificates
//! from a root of its own, Connect over protobuf, and the calls a move
//! between two pools makes: `ListVolumes`, `MoveVolume`, and the
//! operations' `GetOperation`, `ListOperations` and `CancelOperation`;
//! and those an image volume takes (spec/36-image-service.md I12):
//! `CreateVolume`, `DeleteVolume`, `ListSnapshots`, `CreateSnapshot`,
//! `ListTrash` (always empty: a deleted volume is gone at once) and
//! `PurgeFromTrash` (of the clones a test puts in `trashed_clones`). [`fake_ctl`] is an `hsctl` that keeps each volume's
//! bytes in a file.
//! Every call is recorded by name, so a test can say what was never
//! asked (`DeleteVolume`). Any other call is answered `unimplemented`.
//!
//! A move is an operation the test steps: its progress, its switch (the
//! volume then in the new pool: the point of no return), and its end. A
//! cancel before the switch ends it cancelled at once, as hyperstor's
//! does; one after it is recorded, and the move runs on.

use super::hyperstor::{HsState, Identity, move_target};
use super::record::{DriverSpec, HyperstorIdentity};
use buffa::Message;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyperstor_api::proto::hyperstor::v1 as pb;
use hyperstor_pki::{Identity as Who, Role};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The hyperstor cluster the fake is.
pub const CLUSTER: &str = "c-fake";

/// A move as the fake runs it.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeOp {
    pub id: String,
    pub volume: String,
    pub pool: u32,
    pub state: HsState,
    pub done: u32,
    pub total: u32,
    pub message: String,
    /// Past the switch: the volume is in `pool`.
    pub switched: bool,
    pub cancel_asked: bool,
}

/// A volume `CreateVolume` made: see [`State::made`].
pub type Made = (u64, u64, Option<String>);

#[derive(Debug, Default)]
pub struct State {
    /// Volume id → its pool.
    pub volumes: BTreeMap<String, u32>,
    pub ops: Vec<FakeOp>,
    /// Each call, by its method's name, in order.
    pub calls: Vec<String>,
    /// `MoveVolume`'s refusal: its Connect code and message.
    pub refuse_move: Option<(&'static str, String)>,
    /// Volume id → its name, for volumes `CreateVolume` made.
    pub names: BTreeMap<String, String>,
    /// Volume id → its snapshots `(name, epoch)`.
    pub snapshots: BTreeMap<String, Vec<(String, u64)>>,
    /// Volume id → the ids of its clones in the trash, which keep it from
    /// being deleted until they are purged (spec/36-image-service.md I15).
    pub trashed_clones: BTreeMap<String, Vec<String>>,
    /// Set: `DeleteVolume` moves a volume here (id → pool), `ListTrash`
    /// lists it and `PurgeFromTrash` removes it. Unset: deleted volumes
    /// just go.
    pub trash: Option<BTreeMap<String, u32>>,
    /// `PurgeFromTrash` answers `unavailable`.
    pub refuse_purge: bool,
    /// Every call answers `unavailable`.
    pub away: bool,
    /// The volumes `CreateVolume` made, as the nodes' `hyperstor-vhost`s
    /// see them (`tests/fake_vhost`): each one's size, how many were made
    /// before it, and who holds it, which keeps it from being deleted.
    pub made: Arc<Mutex<BTreeMap<String, Made>>>,
    /// How many volumes `CreateVolume` has made.
    pub creates: u64,
}

pub struct FakeHyperstor {
    /// `127.0.0.1:<port>`.
    pub addr: String,
    /// glidex's certificate and key, and the cluster's root.
    pub identity: Identity,
    pub state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeHyperstor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn op_pb(o: &FakeOp) -> pb::Operation {
    let state = match o.state {
        HsState::Running => pb::OperationState::OPERATION_STATE_RUNNING,
        HsState::Done => pb::OperationState::OPERATION_STATE_DONE,
        HsState::Failed => pb::OperationState::OPERATION_STATE_FAILED,
        HsState::Cancelled => pb::OperationState::OPERATION_STATE_CANCELLED,
    };
    pb::Operation {
        id: o.id.clone(),
        kind: "move".into(),
        target: move_target(&o.volume, o.pool),
        state: state.into(),
        done: o.done,
        total: o.total,
        message: o.message.clone(),
        ..Default::default()
    }
}

/// A Connect error: its code, as HTTP and in the body.
fn error(code: &'static str, message: &str) -> (u16, &'static str, Bytes) {
    let status = match code {
        "not_found" => 404,
        "unavailable" => 503,
        "unimplemented" => 501,
        "permission_denied" => 403,
        _ => 400,
    };
    let body = serde_json::json!({ "code": code, "message": message }).to_string();
    (status, "application/json", Bytes::from(body))
}

fn ok(m: &impl Message) -> (u16, &'static str, Bytes) {
    (200, "application/proto", Bytes::from(m.encode_to_vec()))
}

fn answer(state: &Mutex<State>, method: &str, body: &[u8]) -> (u16, &'static str, Bytes) {
    let mut s = state.lock().unwrap();
    s.calls.push(method.to_string());
    let bad = |e: buffa::DecodeError| error("invalid_argument", &e.to_string());
    if s.away {
        return error("unavailable", "the cluster can't be reached");
    }
    match method {
        "ListVolumes" => {
            let req = match pb::ListVolumesRequest::decode_from_slice(body) {
                Ok(r) => r,
                Err(e) => return bad(e),
            };
            ok(&pb::ListVolumesResponse {
                volumes: s
                    .volumes
                    .iter()
                    .filter(|(_, p)| **p == req.pool)
                    .map(|(id, p)| pb::Volume {
                        id: id.clone(),
                        pool: *p,
                        size: 1 << 30,
                        name: s.names.get(id).cloned().unwrap_or_else(|| id.clone()),
                        state: "active".into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
        }
        "MoveVolume" => {
            let req = match pb::MoveVolumeRequest::decode_from_slice(body) {
                Ok(r) => r,
                Err(e) => return bad(e),
            };
            if let Some((code, m)) = s.refuse_move.clone() {
                return error(code, &m);
            }
            match s.volumes.get(&req.id) {
                None => return error("not_found", &format!("no volume {}", req.id)),
                Some(p) if *p == req.pool => {
                    return error(
                        "invalid_argument",
                        &format!("volume {} is in pool {p} already", req.id),
                    );
                }
                Some(_) => {}
            }
            let o = FakeOp {
                id: format!("op-{}", s.ops.len() + 1),
                volume: req.id.clone(),
                pool: req.pool,
                state: HsState::Running,
                done: 0,
                total: 1024,
                message: format!("moving {} to pool {}", req.id, req.pool),
                switched: false,
                cancel_asked: false,
            };
            s.ops.push(o.clone());
            ok(&pb::MoveVolumeResponse {
                operation: buffa::MessageField::some(op_pb(&o)),
                ..Default::default()
            })
        }
        "GetOperation" => {
            let req = match pb::GetOperationRequest::decode_from_slice(body) {
                Ok(r) => r,
                Err(e) => return bad(e),
            };
            match s.ops.iter().find(|o| o.id == req.id) {
                Some(o) => ok(&op_pb(o)),
                None => error("not_found", &format!("no operation {}", req.id)),
            }
        }
        "ListOperations" => ok(&pb::ListOperationsResponse {
            // Newest first, as hyperstor lists them.
            operations: s.ops.iter().rev().map(op_pb).collect(),
            ..Default::default()
        }),
        "CancelOperation" => {
            let req = match pb::CancelOperationRequest::decode_from_slice(body) {
                Ok(r) => r,
                Err(e) => return bad(e),
            };
            let Some(o) = s.ops.iter_mut().find(|o| o.id == req.id) else {
                return error("not_found", &format!("no operation {}", req.id));
            };
            o.cancel_asked = true;
            if o.state == HsState::Running && !o.switched {
                o.state = HsState::Cancelled;
                o.message = "cancelled; it stays in its pool".into();
            }
            ok(&op_pb(o))
        }
        "CreateVolume" => {
            let req = match pb::CreateVolumeRequest::decode_from_slice(body) {
                Ok(r) => r,
                Err(e) => return bad(e),
            };
            if s.volumes.contains_key(&req.id) {
                return error("already_exists", &format!("volume {} exists", req.id));
            }
            s.volumes.insert(req.id.clone(), req.pool);
            s.names.insert(req.id.clone(), req.name.clone());
            s.creates += 1;
            let made = (req.size, s.creates, None);
            s.made.lock().unwrap().insert(req.id.clone(), made);
            ok(&pb::CreateVolumeResponse::default())
        }
        "DeleteVolume" => {
            let req = match pb::DeleteVolumeRequest::decode_from_slice(body) {
                Ok(r) => r,
                Err(e) => return bad(e),
            };
            if s.trashed_clones.get(&req.id).is_some_and(|c| !c.is_empty()) {
                return error(
                    "failed_precondition",
                    "the snapshot at epoch 1 has clones (or a rollback) that depend on it",
                );
            }
            let holder = s
                .made
                .lock()
                .unwrap()
                .get(&req.id)
                .and_then(|v| v.2.clone());
            if let Some(h) = holder {
                return error(
                    "failed_precondition",
                    &format!("volume {} is attached: held by {h}", req.id),
                );
            }
            s.made.lock().unwrap().remove(&req.id);
            let Some(pool) = s.volumes.remove(&req.id) else {
                return error("not_found", &format!("no volume {}", req.id));
            };
            if let Some(t) = s.trash.as_mut() {
                t.insert(req.id.clone(), pool);
            }
            s.names.remove(&req.id);
            s.snapshots.remove(&req.id);
            ok(&pb::DeleteVolumeResponse::default())
        }
        "ListSnapshots" => {
            let req = match pb::ListSnapshotsRequest::decode_from_slice(body) {
                Ok(r) => r,
                Err(e) => return bad(e),
            };
            ok(&pb::ListSnapshotsResponse {
                snapshots: s
                    .snapshots
                    .get(&req.id)
                    .into_iter()
                    .flatten()
                    .map(|(name, epoch)| pb::Snapshot {
                        epoch: *epoch,
                        name: name.clone(),
                        state: "active".into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
        }
        "CreateSnapshot" => {
            let req = match pb::CreateSnapshotRequest::decode_from_slice(body) {
                Ok(r) => r,
                Err(e) => return bad(e),
            };
            if !s.volumes.contains_key(&req.id) {
                return error("not_found", &format!("no volume {}", req.id));
            }
            let snaps = s.snapshots.entry(req.id.clone()).or_default();
            let epoch = snaps.len() as u64 + 1;
            snaps.push((req.name.clone(), epoch));
            ok(&pb::CreateSnapshotResponse {
                snapshot: buffa::MessageField::some(pb::Snapshot {
                    epoch,
                    name: req.name,
                    state: "active".into(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        }
        "ListTrash" => ok(&pb::ListTrashResponse {
            items: s
                .trash
                .iter()
                .flatten()
                .map(|(id, pool)| pb::TrashItem {
                    kind: "volume".into(),
                    id: id.clone(),
                    pool: *pool,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }),
        "PurgeFromTrash" => {
            let req = match pb::PurgeFromTrashRequest::decode_from_slice(body) {
                Ok(r) => r,
                Err(e) => return bad(e),
            };
            if s.refuse_purge {
                return error("unavailable", "the trash can't be reached");
            }
            let mut found = s
                .trash
                .as_mut()
                .is_some_and(|t| t.remove(&req.id).is_some());
            for clones in s.trashed_clones.values_mut() {
                let before = clones.len();
                clones.retain(|c| *c != req.id);
                found |= clones.len() != before;
            }
            if found {
                ok(&pb::PurgeFromTrashResponse::default())
            } else {
                error("not_found", "nothing in the trash")
            }
        }
        _ => error(
            "unimplemented",
            &format!("the fake doesn't answer {method}"),
        ),
    }
}

impl FakeHyperstor {
    /// A cluster on a free loopback port, with no volumes.
    pub async fn start() -> FakeHyperstor {
        let root = hyperstor_pki::new_root(CLUSTER).unwrap();
        let ca = hyperstor_pki::new_intermediate(&root, CLUSTER).unwrap();
        let who = |role, id: &str| Who {
            cluster: CLUSTER.into(),
            role,
            id: id.into(),
        };
        let server = hyperstor_pki::issue(
            &ca,
            &who(Role::Meta, "1"),
            &[std::net::Ipv4Addr::LOCALHOST.into()],
            &[],
            30,
        )
        .unwrap();
        let client = hyperstor_pki::issue(&ca, &who(Role::Mgmt, "glidex"), &[], &[], 30).unwrap();
        let cfg = hyperstor_pki::server_config(&server.cert, &server.key, &root.cert).unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let state: Arc<Mutex<State>> = Arc::default();
        let st = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    continue;
                };
                let (acceptor, st) = (acceptor.clone(), st.clone());
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            let st = st.clone();
                            async move {
                                let method = req
                                    .uri()
                                    .path()
                                    .rsplit('/')
                                    .next()
                                    .unwrap_or_default()
                                    .to_string();
                                let body = req
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|b| b.to_bytes())
                                    .unwrap_or_default();
                                let (status, kind, body) = answer(&st, &method, &body);
                                Ok::<_, std::convert::Infallible>(
                                    hyper::Response::builder()
                                        .status(status)
                                        .header(http::header::CONTENT_TYPE, kind)
                                        .body(Full::new(body))
                                        .unwrap(),
                                )
                            }
                        },
                    );
                    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(tls), svc)
                        .await;
                });
            }
        });
        FakeHyperstor {
            addr,
            identity: Identity {
                cert: client.cert,
                key: zeroize::Zeroizing::new(client.key),
                root: root.cert,
            },
            state,
            task,
        }
    }

    /// A hyperstor datastore's driver record for pool `pool` of this
    /// cluster (`cluster` names another cluster's identity instead).
    pub fn driver(&self, pool: u32, cluster: &str) -> DriverSpec {
        DriverSpec::Hyperstor {
            api: vec![self.addr.clone()],
            map: "127.0.0.1:1".into(),
            pool,
            identity: Some(HyperstorIdentity {
                cert: self.identity.cert.clone(),
                root: self.identity.root.clone(),
                name: format!("hyperstor://{cluster}/mgmt/glidex"),
                not_after: u64::MAX,
            }),
            mgmt_url: None,
            addresses_checked: None,
            node_paths: Default::default(),
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    pub fn ops(&self) -> Vec<FakeOp> {
        self.state.lock().unwrap().ops.clone()
    }

    pub fn pool_of(&self, volume: &str) -> Option<u32> {
        self.state.lock().unwrap().volumes.get(volume).copied()
    }

    pub fn add_volume(&self, volume: &str, pool: u32) {
        self.state
            .lock()
            .unwrap()
            .volumes
            .insert(volume.into(), pool);
    }

    /// Steps the running move `id`: `f` changes it as hyperstor would.
    fn step(&self, id: &str, f: impl FnOnce(&mut FakeOp, &mut BTreeMap<String, u32>)) {
        let mut s = self.state.lock().unwrap();
        let State { ops, volumes, .. } = &mut *s;
        let o = ops.iter_mut().find(|o| o.id == id).expect("an operation");
        f(o, volumes);
    }

    /// Its progress, in MiB.
    pub fn progress(&self, id: &str, done: u32) {
        self.step(id, |o, _| o.done = done);
    }

    /// Its switch: the volume is in its new pool from now on.
    pub fn switch(&self, id: &str) {
        self.step(id, |o, v| {
            o.switched = true;
            v.insert(o.volume.clone(), o.pool);
        });
    }

    /// Its end: done (switched first, if it wasn't), or failed with `why`.
    pub fn end(&self, id: &str, failed: Option<&str>) {
        self.step(id, |o, v| match failed {
            None => {
                o.switched = true;
                v.insert(o.volume.clone(), o.pool);
                o.done = o.total;
                o.state = HsState::Done;
                o.message = format!("volume {} moved to pool {}", o.volume, o.pool);
            }
            Some(why) => {
                o.state = HsState::Failed;
                o.message = why.into();
            }
        });
    }
}

/// An `hsctl` for tests: `write-volume` and `read-volume` on files named
/// for the volumes in `dir` (the script is `dir/hsctl`).
pub fn fake_ctl(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let ctl = dir.join("hsctl");
    let script = format!(
        r#"#!/bin/sh
# --map M <verb> --id V --offset O (--file F [--sparse] | --size S --out F)
shift 2; verb=$1; shift
vol= off=0 size= file= out=
while [ $# -gt 0 ]; do
  case "$1" in
    --id) vol=$2; shift 2;;
    --offset) off=$2; shift 2;;
    --size) size=$2; shift 2;;
    --file) file=$2; shift 2;;
    --out) out=$2; shift 2;;
    *) shift;;
  esac
done
v="{dir}/vol-$vol"
case "$verb" in
  write-volume) dd if="$file" of="$v" bs=4096 seek=$((off / 4096)) conv=notrunc,sparse status=none;;
  read-volume) [ -f "$v" ] || {{ echo "no volume $vol" >&2; exit 1; }}
    dd if="$v" of="$out" bs=4096 skip=$((off / 4096)) count=$((size / 4096)) status=none;;
  *) echo "the fake doesn't do $verb" >&2; exit 1;;
esac
"#,
        dir = dir.display()
    );
    std::fs::write(&ctl, script).unwrap();
    std::fs::set_permissions(&ctl, std::fs::Permissions::from_mode(0o755)).unwrap();
    ctl
}

/// A secrets key in memory: what a server's opens hyperstor identities'
/// keys with.
#[derive(Default)]
pub struct FakeSecrets(Mutex<std::collections::HashMap<(String, String), String>>);

impl crate::cluster::runtime::SecretsKey for FakeSecrets {
    fn kek(
        &self,
    ) -> (
        zeroize::Zeroizing<Vec<u8>>,
        Option<zeroize::Zeroizing<Vec<u8>>>,
    ) {
        (zeroize::Zeroizing::new(vec![7; 32]), None)
    }
    fn install_kek(&self, _: &[u8], _: Option<&[u8]>) -> Result<(), String> {
        Ok(())
    }
    fn can_rotate(&self) -> Result<(), String> {
        Ok(())
    }
    fn rewrap(&self) -> Result<usize, String> {
        Ok(0)
    }
    fn kek_id(&self) -> String {
        "test".into()
    }
    fn seal_value(&self, owner: &str, field: &str, value: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .insert((owner.into(), field.into()), value.into());
        Ok(())
    }
    fn open_value(
        &self,
        owner: &str,
        field: &str,
    ) -> Result<Option<zeroize::Zeroizing<String>>, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(&(owner.to_string(), field.to_string()))
            .map(|v| zeroize::Zeroizing::new(v.clone())))
    }
    fn forget_value(&self, owner: &str, field: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .remove(&(owner.to_string(), field.to_string()));
        Ok(())
    }
}
