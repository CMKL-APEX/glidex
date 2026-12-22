//! OP4's operations (spec/34-operations.md D32–D38) in clusters of several
//! servers on one machine, joined over real mutual TLS: an evacuation and a
//! detach across a change of leader, the detach of a server, and a CA
//! rotation replaced because a server left while it ran.
//!
//! The harness is a small copy of `cluster_tests.rs`'s (each integration
//! test is its own crate). The process-wide identity in `authz` is shared by
//! the control planes, which is harmless here because authentication is off.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use glidex_control_plane::api::create_router;
use glidex_control_plane::cluster::Cluster;
use glidex_control_plane::cluster::manage::{self, InitOptions, JoinOptions};
use glidex_control_plane::config::Config;
use glidex_control_plane::models::{InstanceRef, Migration, MigrationPhase};
use glidex_control_plane::node::NodeRole;
use glidex_control_plane::operations::{Op, State, Work};
use glidex_control_plane::state::VmManager;
use http_body_util::BodyExt;
use redb::ReadableTable as _;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

struct Cp {
    manager: Arc<VmManager>,
    router: axum::Router,
    addr: SocketAddr,
    _dir: tempfile::TempDir,
}

/// Stop the controllers while the test's runtime still runs (as in
/// `cluster_tests.rs`): one caught in a status write to the leader would
/// otherwise keep the runtime's shutdown waiting for ever.
impl Drop for Cp {
    fn drop(&mut self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let m = self.manager.clone();
        tokio::task::block_in_place(|| {
            rt.block_on(async {
                let _ = tokio::time::timeout(Duration::from_secs(20), m.stop_controllers()).await;
            })
        });
    }
}

/// The identity in `authz` is process-wide, so these tests run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How long a test may take once it has its turn: longer than any one wait
/// in it, so a failing test still fails with its own message.
const TEST_DEADLINE: Duration = Duration::from_secs(120);

/// Take this test's turn and give it `TEST_DEADLINE`: a test still running
/// then aborts the run, rather than hang it.
async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    let turn = SERIAL.lock().await;
    thread_local! {
        static RUNNING: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> =
            const { std::cell::RefCell::new(None) };
    }
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    RUNNING.with(|r| *r.borrow_mut() = Some(tx));
    let name = std::thread::current()
        .name()
        .unwrap_or("a test")
        .to_string();
    std::thread::spawn(move || {
        if rx.recv_timeout(TEST_DEADLINE) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "{name} has not finished {TEST_DEADLINE:?} after it started; aborting"
            );
            std::process::abort();
        }
    });
    turn
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn test_config() -> Config {
    let mut c = Config::default();
    c.cluster.raft.heartbeat_ms = 100;
    c.cluster.raft.election_ms = (600, 1200);
    c.cluster.node_grace_secs = 8;
    c.reconcile.resync_secs = 5;
    c
}

/// Stand-in hypervisors on `PATH` where the machine has none: the scheduler
/// only places a VM where its hypervisor is, and these tests launch none.
fn hypervisors_on_path() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use std::os::unix::fs::PermissionsExt;
        let missing: Vec<&str> = ["cloud-hypervisor", "qemu-system-x86_64"]
            .into_iter()
            .filter(|b| glidex_control_plane::hypervisor::resolve_binary(b).is_none())
            .collect();
        if missing.is_empty() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "glidex-op4-cluster-tests-bin-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for b in missing {
            let p = dir.join(b);
            std::fs::write(
                &p,
                "#!/bin/sh\necho 'a stand-in for the cluster tests' >&2\nexit 1\n",
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let joined =
            std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(&path))).unwrap();
        // SAFETY: test-only; every test sets it the same way before reading it.
        unsafe { std::env::set_var("PATH", joined) };
    });
}

fn new_cp(cfg: &Config) -> Cp {
    hypervisors_on_path();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let dir = tempfile::tempdir().unwrap();
    let manager = common::with_db_path(dir.path().join("glidex.db")).unwrap();
    manager.configure(cfg);
    let router = create_router(manager.clone());
    manager.set_api_router(router.clone());
    Cp {
        manager,
        router,
        addr: format!("127.0.0.1:{}", free_port()).parse().unwrap(),
        _dir: dir,
    }
}

async fn call_once(cp: &Cp, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = cp
        .router
        .clone()
        .oneshot(b.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A request, asked again while it answers 503: around a change of leader
/// a write or a linearizable read can find no leader for a moment.
async fn call(cp: &Cp, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call_once(cp, method, uri, body.clone()).await;
        if s != StatusCode::SERVICE_UNAVAILABLE || tokio::time::Instant::now() > deadline {
            return (s, v);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn vm_of(v: &Value) -> &Value {
    assert!(v["vm"].is_object(), "not a VM answer: {v}");
    &v["vm"]
}

/// A node's `status.ready` when it is Ready.
const READY: &str = "CONDITION_STATUS_TRUE";

fn cluster(cp: &Cp) -> Arc<Cluster> {
    cp.manager.cluster().expect("clustered")
}

/// `n` servers, each configured with `cfg`, in one cluster: the first three
/// are voters, a fourth a learner.
async fn form(n: usize, cfg: &Config) -> Vec<Cp> {
    let first = new_cp(cfg);
    manage::init(
        &first.manager,
        cfg,
        InitOptions {
            advertise: Some(first.addr),
            tunnel_ip: None,
            listen: Some(first.addr),
        },
    )
    .await
    .unwrap();
    first.manager.initialize().await.unwrap();
    let mut cps = vec![first];
    for _ in 1..n {
        let cp = new_cp(cfg);
        let token = manage::join_token(&cluster(&cps[0]), NodeRole::Server, 600, false, "test")
            .await
            .unwrap();
        manage::join(
            &cp.manager,
            cfg,
            JoinOptions {
                server: cps[0].addr,
                token,
                role: NodeRole::Server,
                advertise: Some(cp.addr),
                tunnel_ip: None,
                name: Some(format!("cp{}", cps.len() + 1)),
                listen: Some(cp.addr),
            },
        )
        .await
        .unwrap();
        cps.push(cp);
    }
    cps
}

/// An agent named `name` joined through `server`, its database initialized,
/// running no controllers.
async fn idle_agent(server: &Cp, name: &str, cfg: &Config) -> Cp {
    let agent = new_cp(cfg);
    let token = manage::join_token(&cluster(server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some(name.into()),
            listen: Some(agent.addr),
        },
    )
    .await
    .unwrap();
    assert!(
        agent
            .manager
            .node_link()
            .unwrap()
            .wait_ready(Duration::from_secs(20))
            .await
    );
    agent.manager.initialize().await.unwrap();
    agent
}

async fn leader_index(cps: &[Cp], among: &[usize]) -> usize {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        for &i in among {
            if cluster(&cps[i]).is_leader() {
                return i;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no leader among {among:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Moves the leadership from `from` to `to` (`POST /cluster/transfer-leader`).
async fn transfer_leader(cps: &[Cp], from: usize, to: usize) {
    let (s, v) = call(
        &cps[from],
        "POST",
        "/cluster/transfer-leader",
        Some(json!({ "node": cluster(&cps[to]).identity.node_id })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let all: Vec<usize> = (0..cps.len()).collect();
    assert_eq!(leader_index(cps, &all).await, to, "{v}");
}

async fn wait_until<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !f().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The node `key` (an id or a name) of `GET /nodes`, the live one first.
async fn node_json(cp: &Cp, key: &str) -> Value {
    let (s, v) = call(cp, "GET", "/nodes", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let all = v["nodes"].as_array().cloned().unwrap_or_default();
    let live = |n: &&Value| {
        !matches!(
            n["status"]["phase"].as_str(),
            Some("NODE_PHASE_REMOVED" | "NODE_PHASE_DEPARTED" | "NODE_PHASE_FORGOTTEN")
        )
    };
    all.iter()
        .find(|n| n["meta"]["id"] == key)
        .or_else(|| all.iter().filter(live).find(|n| n["spec"]["name"] == key))
        .or_else(|| all.iter().find(|n| n["spec"]["name"] == key))
        .cloned()
        .unwrap_or(Value::Null)
}

fn vm_body(name: &str, node: &str) -> Value {
    json!({ "name": name, "vcpu_count": 1, "mem_size_mib": 256, "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
            "firmware_path": "/path/to/CLOUDHV.fd", "rootfs_path": "/path/to/disk.raw", "node": node,
            "power": "POWER_STATE_RUNNING" })
}

/// A write of VM `id`'s `status.migration` through `by`, made again while
/// it meets a newer record than `by`'s replica has (as a node's controller
/// makes it again on a later round).
async fn writes_migration(
    by: &VmManager,
    id: &str,
    what: &str,
    f: impl Fn(&mut glidex_control_plane::models::Migration),
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match by.write_migration(id, &f).await {
            Ok(_) => return,
            Err(e)
                if (format!("{e:?}").contains("conflict: the VM changed")
                    || format!("{e:?}").to_lowercase().contains("leader"))
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => panic!("{what}: {e:?}"),
        }
    }
}

fn operation(cp: &Cp, id: &str) -> Op {
    cp.manager
        .operations()
        .get(id)
        .unwrap()
        .expect("the operation")
}

/// [`wait_until`] for an operation: on a timeout it says what the
/// operation and the CA state last showed, so a failure in CI says why.
async fn wait_for_op(what: &str, cp: &Cp, id: &str, f: impl Fn(&Op) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let o = operation(cp, id);
        if f(&o) {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            let ca = cluster(cp).ca_state().map(|s| {
                format!(
                    "signing {}, retiring {:?}, started at {}, retire at {:?}, covers {:?}",
                    s.signing_fp, s.retiring, s.started_at, s.retire_at, s.covers
                )
            });
            panic!(
                "timed out waiting for {what}: the operation is {:?} {} {}/{} {:?}; the CA state: {ca:?}",
                o.status.state, o.status.phase, o.status.done, o.status.total, o.status.message
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A task aborted when this drops.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The long operations' runner on each of `cps` (only the leader's steps
/// them), for tests whose control planes run no controllers.
fn run_operations(cps: &[Cp]) -> Vec<AbortOnDrop> {
    cps.iter()
        .map(|cp| {
            AbortOnDrop(tokio::spawn(glidex_control_plane::operations::runner::run(
                cp.manager.clone(),
            )))
        })
        .collect()
}

/// Waits until every one of `cps` sees the cluster at OP4's feature level
/// (D32): the leader raises it once every server has reported its own.
async fn wait_for_op4_level(cps: &[Cp]) {
    wait_until("OP4's feature level on every server", || async {
        cps.iter().all(|cp| cp.manager.op4_operations_supported())
    })
    .await;
}

/// The audit lines of `id`'s end in `cp`'s store.
fn op_ends(cp: &Cp, id: &str) -> Vec<Value> {
    let db = cp.manager.database();
    let txn = db.begin_read().unwrap();
    let t = txn
        .open_table(glidex_control_plane::store::TableId::Audit.definition())
        .unwrap();
    t.iter()
        .unwrap()
        .map(|r| serde_json::from_slice::<Value>(r.unwrap().1.value()).unwrap())
        .filter(|e| e["details"]["operation"] == id && e["details"]["step"] == "end")
        .collect()
}

/// The operations in `cp`'s store whose work `f` picks.
fn ops_where(cp: &Cp, f: impl Fn(&Work) -> bool) -> Vec<Op> {
    cp.manager
        .operations()
        .list()
        .unwrap()
        .into_iter()
        .filter(|o| f(&o.spec.work))
        .collect()
}

/// `id` ended, once, in every one of `cps`, the same record in each: the
/// end as the leader wrote it.
async fn ended_once_everywhere(cps: &[Cp], among: &[usize], id: &str) -> Op {
    wait_until("the operation's end on every server", || async {
        among.iter().all(|&i| {
            cps[i]
                .manager
                .operations()
                .get(id)
                .unwrap()
                .is_some_and(|o| !o.running())
        })
    })
    .await;
    let o = operation(&cps[among[0]], id);
    for &i in among {
        assert_eq!(operation(&cps[i], id), o, "server {i}'s replica");
    }
    wait_until("the end's audit line", || async {
        !op_ends(&cps[among[0]], id).is_empty()
    })
    .await;
    let ends = op_ends(&cps[among[0]], id);
    assert_eq!(ends.len(), 1, "ended once: {ends:?}");
    o
}

/// An evacuation (D33–D35) across two changes of leader, each while it
/// follows a child: the new leader resumes it from its record, follows the
/// same child, answers a repeated start with it (D6), and starts no VM
/// twice. Its children are stand-in migrations, as `cluster_tests.rs`'s
/// evacuation has (no cluster test runs a migration through `POST
/// /vms/{id}/migrate`'s checks: LM4's limit), each started before the
/// evacuation and answered to its start (D6); the third VM is refused by
/// the check, and the evacuation ends `failed`, listing it (O16).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn an_evacuation_resumes_on_a_new_leader_and_starts_each_vm_once() {
    let _one = serial().await;
    let cfg = test_config();
    let cps = form(3, &cfg).await;
    for cp in &cps {
        cp.manager.start_controllers();
    }
    wait_for_op4_level(&cps).await;
    let first = leader_index(&cps, &[0, 1, 2]).await;
    // The node evacuated is a server that never leads here; the leadership
    // goes between the other two.
    let source = (0..3).find(|i| *i != first).unwrap();
    let second = (0..3).find(|i| *i != first && *i != source).unwrap();
    let agent = idle_agent(&cps[first], "agent2", &cfg).await;
    let source_id = cps[source].manager.local_node_id();
    let agent_id = agent.manager.local_node_id();
    let mut ids = Vec::new();
    for name in ["a-moved", "b-moved", "c-refused"] {
        let (s, v) = call(&cps[first], "POST", "/vms", Some(vm_body(name, &source_id))).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        ids.push(vm_of(&v)["id"].as_str().unwrap().to_string());
    }
    for id in &ids {
        wait_until("the VMs placed", || async {
            cps[first]
                .manager
                .get_vm(id)
                .await
                .unwrap()
                .status
                .placement
                .is_some()
        })
        .await;
    }
    let (a, b, c) = (ids[0].clone(), ids[1].clone(), ids[2].clone());

    // Stand-in migrations of the first two to the agent, by a person,
    // started on the leader.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut theirs = Vec::new();
    for id in [&a, &b] {
        let mgr = &cps[first].manager;
        let mut p = mgr.get_vm(id).await.unwrap().status.placement.unwrap();
        p.node = agent_id.clone();
        let m = Migration {
            target: agent_id.clone(),
            phase: MigrationPhase::Preparing,
            started_at: now,
            updated_at: now,
            downtime_ms: 300,
            placement: Some(p),
            ..Default::default()
        };
        let op = mgr
            .__start_migration_for_tests(id, Some(&agent_id), m, "user:test")
            .await
            .unwrap()
            .operation
            .unwrap()
            .0
            .meta
            .id;
        theirs.push(op);
    }
    let received: InstanceRef = serde_json::from_value(json!({
        "instance_id": "received-1", "runner": { "kind": "detached" }, "boot_id": "b",
        "launched_generation": 1, "launched_at": 5,
    }))
    .unwrap();
    // A stand-in migration's writes to its end: the target's (the agent)
    // and the source's, each after the other saw the last. The leader of the
    // moment commits it.
    let to_the_end = |id: String| {
        let (src, tgt, received) = (
            cps[source].manager.clone(),
            agent.manager.clone(),
            received.clone(),
        );
        async move {
            let phase_seen = |p: Option<MigrationPhase>| {
                let (tgt, id) = (tgt.clone(), id.clone());
                async move {
                    wait_until("the target to see the record", || async {
                        tgt.get_vm(&id)
                            .await
                            .ok()
                            .and_then(|v| v.status.migration)
                            .is_some_and(|m| p.is_none_or(|p| m.phase == p))
                    })
                    .await
                }
            };
            phase_seen(None).await;
            writes_migration(&tgt, &id, "the target's ready", |m| {
                m.phase = MigrationPhase::Copying
            })
            .await;
            writes_migration(&src, &id, "the source's switch", |m| {
                m.sent = true;
                m.phase = MigrationPhase::Switching;
            })
            .await;
            phase_seen(Some(MigrationPhase::Switching)).await;
            writes_migration(&tgt, &id, "the target's received", |m| {
                m.received = Some(received.clone())
            })
            .await;
            writes_migration(&src, &id, "the source's release", |m| {
                m.source_released = true
            })
            .await;
        }
    };
    let child = |cp: &Cp, op: &str, i: usize| {
        let (r, op) = (cp.router.clone(), op.to_string());
        async move {
            let resp = r
                .oneshot(
                    Request::get(format!("/operations/{op}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            v["children"][i]["operation"].as_str().map(String::from)
        }
    };

    let (s, v) = call(
        &cps[first],
        "POST",
        &format!("/nodes/{source_id}/evacuate"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let op = v["operation"]["id"].as_str().unwrap().to_string();
    wait_until("a's migration followed as its child", || async {
        child(&cps[first], &op, 0).await.as_deref() == Some(theirs[0].as_str())
    })
    .await;

    // The first change of leader, while a's child copies.
    transfer_leader(&cps, first, second).await;
    // The new leader answers a repeated start with the running evacuation
    // (D6), and still follows the same child.
    let (s, v) = call(
        &cps[second],
        "POST",
        &format!("/nodes/{source_id}/evacuate"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["operation"]["id"], op.as_str(), "{v}");
    assert_eq!(v["children"][0]["operation"], theirs[0].as_str(), "{v}");
    to_the_end(a.clone()).await;
    wait_until("a's child to end done, on the new leader", || async {
        operation(&cps[second], &theirs[0]).status.state == State::Done
    })
    .await;
    // The new leader goes on to b, and finds its running migration.
    wait_until("b's migration followed as its child", || async {
        child(&cps[second], &op, 1).await.as_deref() == Some(theirs[1].as_str())
    })
    .await;

    // The second change, back, while b's child copies.
    transfer_leader(&cps, second, first).await;
    to_the_end(b.clone()).await;

    // Then c, which the check refuses: left, and it fails (O16).
    let o = ended_once_everywhere(&cps, &[first, second, source], &op).await;
    assert_eq!(o.status.state, State::Failed, "{o:?}");
    assert_eq!(o.status.phase, "left", "{o:?}");
    assert!(
        o.status.message.starts_with("1 VM still running on ")
            && o.status.message.contains("c-refused (it can't migrate: ")
            && o.status.message.ends_with("; 2 VMs moved"),
        "{}",
        o.status.message
    );
    assert_eq!((o.status.done, o.status.total), (3, 3));
    let (s, v) = call(&cps[first], "GET", &format!("/operations/{op}"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ch = v["children"].as_array().unwrap();
    for (i, outcome) in ["moved", "moved", "left"].into_iter().enumerate() {
        assert_eq!(ch[i]["outcome"], outcome, "{v}");
    }
    assert_eq!(ch[0]["operation"], theirs[0].as_str(), "{v}");
    assert_eq!(ch[1]["operation"], theirs[1].as_str(), "{v}");
    assert!(ch[2]["operation"].is_null(), "{v}");
    // Each VM started at most once: one `migrate` operation for each moved
    // VM (the person's), none for the refused one, and every one ended done.
    for (id, want) in [(&a, 1), (&b, 1), (&c, 0)] {
        let migrations = ops_where(
            &cps[first],
            |w| matches!(w, Work::Migrate { vm, .. } if vm == id),
        );
        assert_eq!(migrations.len(), want, "{id}: {migrations:?}");
        assert!(migrations.iter().all(|m| m.status.state == State::Done));
    }
    for id in [&a, &b] {
        let vm = cps[first].manager.get_vm(id).await.unwrap();
        assert_eq!(vm.status.placement.unwrap().node, agent_id, "{id} moved");
    }
    let r = cps[first].manager.get_vm(&c).await.unwrap();
    assert_eq!(r.status.placement.unwrap().node, source_id, "c stays");
    // The end is the evacuation's, and the node stays draining (D33).
    let ends = op_ends(&cps[first], &op);
    assert_eq!(ends[0]["principal"], json!({ "system": "evacuate" }));
    let n = cps[first].manager.nodes().get(&source_id).unwrap().unwrap();
    assert!(n.spec.unschedulable, "still draining");
}

/// A detach's operation (D36) across a change of leader, of an agent: the
/// new leader resumes it from its record and answers a repeated start with
/// it (D6); one cancelled through a follower after the change ends
/// `cancelled` and the agent stays; another, whose node takes its bundle
/// only after the change, commits through the new leader and ends `done`.
/// Each ends once. The agent is held from taking its bundle by a file where
/// its receipt goes: a node with a receipt on disk has nothing left to do.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_detach_resumes_on_a_new_leader_to_its_abort_or_its_commit() {
    use glidex_control_plane::cluster::departure::receipt_file;
    let _one = serial().await;
    let cfg = test_config();
    let cps = form(3, &cfg).await;
    let _runners = run_operations(&cps);
    wait_for_op4_level(&cps).await;
    let first = leader_index(&cps, &[0, 1, 2]).await;
    let agent = idle_agent(&cps[first], "agent1", &cfg).await;
    wait_until("the agent to be ready", || async {
        node_json(&cps[first], "agent1").await["status"]["ready"] == READY
    })
    .await;
    let hold = receipt_file(agent.manager.db_path().parent().unwrap());
    std::fs::write(&hold, b"held by the test").unwrap();

    // A detach on the first leader, frozen.
    let (s, p) = call(&cps[first], "POST", "/nodes/agent1/detach", Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let plan = p["plan"].as_str().unwrap().to_string();
    let op = p["operation"]["id"]
        .as_str()
        .expect("an operation")
        .to_string();
    wait_until("the operation to see the plan frozen", || async {
        operation(&cps[first], &op).status.phase == "frozen"
    })
    .await;

    // The leadership moves; the new leader answers a repeat with the same
    // plan and operation (D6).
    let second = (0..3).find(|i| *i != first).unwrap();
    let third = (0..3).find(|i| *i != first && *i != second).unwrap();
    transfer_leader(&cps, first, second).await;
    let (s, again) = call(
        &cps[second],
        "POST",
        "/nodes/agent1/detach",
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{again}");
    assert_eq!(again["plan"], plan.as_str(), "{again}");
    assert_eq!(again["operation"]["id"], op.as_str(), "{again}");
    // Cancelled through a follower: the new leader's runner aborts the plan.
    let (s, v) = call(
        &cps[third],
        "POST",
        &format!("/operations/{op}/cancel"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let o = ended_once_everywhere(&cps, &[0, 1, 2], &op).await;
    assert_eq!(
        (
            o.status.state,
            o.status.phase.as_str(),
            o.status.message.as_str()
        ),
        (
            State::Cancelled,
            "aborted",
            "aborted; agent1 stays in the cluster"
        ),
        "{o:?}"
    );
    assert_eq!(
        node_json(&cps[second], "agent1").await["status"]["phase"],
        "NODE_PHASE_ACTIVE"
    );
    let (_, deps) = call(&cps[second], "GET", "/departures", None).await;
    assert!(
        deps["departures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["plan"] == plan.as_str() && d["state"] == "DEPARTURE_STATE_ABORTED"),
        "{deps}"
    );

    // Another, started on this leader, frozen while the leadership moves
    // again; the node then takes its bundle and acknowledges it to the
    // leader of the moment.
    let (s, p) = call(
        &cps[second],
        "POST",
        "/nodes/agent1/detach",
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let op2 = p["operation"]["id"]
        .as_str()
        .expect("an operation")
        .to_string();
    assert_ne!(op2, op);
    wait_until("the second operation to see its plan frozen", || async {
        operation(&cps[second], &op2).status.phase == "frozen"
    })
    .await;
    transfer_leader(&cps, second, third).await;
    let (s, again) = call(&cps[third], "POST", "/nodes/agent1/detach", Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{again}");
    assert_eq!(again["operation"]["id"], op2.as_str(), "{again}");
    std::fs::remove_file(&hold).unwrap();
    let o = ended_once_everywhere(&cps, &[0, 1, 2], &op2).await;
    assert_eq!(
        (o.status.state, o.status.phase.as_str()),
        (State::Done, "committed"),
        "{o:?}"
    );
    assert_eq!(
        o.status.message,
        "agent1 left the cluster with 0 VMs, 0 disks and 0 images; it becomes a standalone host on its own"
    );
    // The agent keeps its receipt when the ack's answer reaches it, after
    // the cluster committed: the operation may end first.
    wait_until("the agent's receipt", || async {
        receipt_file(agent.manager.db_path().parent().unwrap()).exists()
    })
    .await;
    assert_eq!(
        node_json(&cps[third], "agent1").await["status"]["phase"],
        "NODE_PHASE_DEPARTED"
    );
}

/// The servers of a cluster of four (three voters, one learner), and which
/// is the learner.
fn learner_of(cps: &[Cp], lead: usize) -> usize {
    let lc = cluster(&cps[lead]);
    let voters = lc.node.as_ref().unwrap().voters();
    assert_eq!(voters.len(), 3, "{voters:?}");
    (0..cps.len())
        .find(|i| !voters.contains(&cluster(&cps[*i]).identity.raft_id))
        .expect("a learner")
}

/// A server's detach (D36, O19): one that would leave two voters is
/// refused, with no plan or operation; the learner's is followed by its
/// operation to the commit, which says a CA rotation follows, and the
/// leader then starts that rotation on its own (as `system:ca`), whose
/// `rotate-ca` operation ends `done` once the servers left renewed.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_server_detaches_and_the_leader_rotates_the_ca_after_it() {
    use glidex_control_plane::cluster::rotation::SYSTEM_CA;
    let _one = serial().await;
    let cfg = test_config();
    let cps = form(4, &cfg).await;
    let _runners = run_operations(&cps);
    wait_for_op4_level(&cps).await;
    let lead = leader_index(&cps, &[0, 1, 2, 3]).await;
    let learner = learner_of(&cps, lead);
    let lname = cluster(&cps[learner]).identity.name.clone();
    let lid = cluster(&cps[learner]).identity.node_id.clone();
    let voter = (0..4).find(|i| *i != lead && *i != learner).unwrap();
    let vname = cluster(&cps[voter]).identity.name.clone();
    let rest: Vec<usize> = (0..4).filter(|i| *i != learner).collect();
    wait_until("every server to be ready", || async {
        for cp in &cps {
            let name = cluster(cp).identity.name.clone();
            if node_json(&cps[lead], &name).await["status"]["ready"] != READY {
                return false;
            }
        }
        true
    })
    .await;
    let ca_before = cluster(&cps[lead]).signing_fp();

    // A voter's would leave two voters: refused, nothing frozen or begun.
    let (s, e) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{vname}/detach"),
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("that would leave 2 voters; voters are 1, 3 or 5"),
        "{e}"
    );
    assert_eq!(
        node_json(&cps[lead], &vname).await["status"]["phase"],
        "NODE_PHASE_ACTIVE"
    );
    assert!(cps[lead].manager.operations().list().unwrap().is_empty());

    // The learner's: frozen, taken, committed.
    let (s, p) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{lname}/detach"),
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let op = p["operation"]["id"]
        .as_str()
        .expect("an operation")
        .to_string();
    assert_eq!(p["operation"]["target"], format!("node:{lid}"), "{p}");
    let o = ended_once_everywhere(&cps, &rest, &op).await;
    assert_eq!(
        (o.status.state, o.status.phase.as_str(), o.status.message.as_str()),
        (
            State::Done,
            "committed",
            format!(
                "{lname} left the cluster with 0 VMs, 0 disks and 0 images; it becomes a standalone host on its own; a CA rotation follows, since it held the CA key"
            )
            .as_str()
        ),
        "{o:?}"
    );
    assert_eq!(
        node_json(&cps[lead], &lid).await["status"]["phase"],
        "NODE_PHASE_DEPARTED"
    );
    wait_until("the departed server to leave the group", || async {
        let l = cluster(&cps[lead]);
        let rid = cluster(&cps[learner]).identity.raft_id;
        let n = l.node.as_ref().unwrap();
        !n.voters().contains(&rid) && !n.learners().contains(&rid)
    })
    .await;
    // It holds the CA key no more than its certificate is good for: let it go.
    cluster(&cps[learner]).stop().await;

    // The leader's own rotation, after it: its own operation, as
    // `system:ca`, covering the server that left.
    wait_until("the leader's rotation to start", || async {
        !ops_where(&cps[lead], |w| matches!(w, Work::RotateCa { .. })).is_empty()
    })
    .await;
    let rotations = ops_where(&cps[lead], |w| matches!(w, Work::RotateCa { .. }));
    assert_eq!(rotations.len(), 1, "{rotations:?}");
    let rot = rotations[0].meta.id.clone();
    assert_eq!(rotations[0].meta.created_by, SYSTEM_CA, "{rotations:?}");
    let new_fp = cluster(&cps[lead]).signing_fp();
    assert_ne!(new_fp, ca_before);
    assert!(
        cluster(&cps[lead])
            .ca_state()
            .is_some_and(|s| s.covers.contains(&lid)),
        "the rotation covers the server that left"
    );
    let o = ended_once_everywhere(&cps, &rest, &rot).await;
    assert_eq!(
        (o.status.state, o.status.phase.as_str()),
        (State::Done, "retired"),
        "{o:?}"
    );
    assert_eq!(
        o.status.message,
        format!(
            "every node renewed from CA {}; the old CA is retired",
            &new_fp[..12]
        )
    );
    assert_eq!(
        (o.status.done, o.status.total),
        (3, 3),
        "the three servers left"
    );
    // The cluster still takes writes, from any server left.
    for &i in &rest {
        let (s, v) = call(
            &cps[i],
            "POST",
            "/projects",
            Some(json!({ "name": format!("after-{i}") })),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
    }
}

/// A person's CA rotation (D37) replaced because a server left while it ran
/// (O19): the leader starts a newer rotation covering the server, and the
/// running `rotate-ca` operation follows it, saying why, rather than a
/// second one starting; it ends once, at the newer rotation's end. An
/// agent stopped before the rotation never renews, which keeps the first
/// rotation running until the server has left, and the newer one until its
/// grace (the cluster's, short here) is over: it ends `done`, naming the
/// agent left.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_rotation_is_replaced_when_a_server_leaves_mid_rotation() {
    let _one = serial().await;
    let mut cfg = test_config();
    // The grace of the leader's own rotation.
    cfg.cluster.ca_rotation_grace_secs = 15;
    let cps = form(4, &cfg).await;
    let _runners = run_operations(&cps);
    wait_for_op4_level(&cps).await;
    let lead = leader_index(&cps, &[0, 1, 2, 3]).await;
    let learner = learner_of(&cps, lead);
    let lname = cluster(&cps[learner]).identity.name.clone();
    let lid = cluster(&cps[learner]).identity.node_id.clone();
    let rest: Vec<usize> = (0..4).filter(|i| *i != learner).collect();
    let agent = idle_agent(&cps[lead], "agent1", &cfg).await;
    cluster(&agent).stop().await;
    let ca_before = cluster(&cps[lead]).signing_fp();

    // A person's rotation, with a long grace.
    let (s, r) = call(
        &cps[lead],
        "POST",
        "/cluster/rotate-ca",
        Some(json!({ "grace_secs": 3600 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let first_fp = r["signing_ca"].as_str().unwrap().to_string();
    assert_ne!(first_fp, ca_before);
    let op = r["operation"]["id"]
        .as_str()
        .expect("an operation")
        .to_string();
    let by = operation(&cps[lead], &op).meta.created_by;
    wait_for_op(
        "the servers to renew from the first CA",
        &cps[lead],
        &op,
        |o| o.status.phase == "renewing" && o.status.done >= 3,
    )
    .await;
    assert!(operation(&cps[lead], &op).running(), "the agent holds it");

    // A server leaves meanwhile (removed: empty, it goes at once).
    let (s, v) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{lname}/remove"),
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["phase"], "NODE_PHASE_REMOVED", "{v}");
    cluster(&cps[learner]).stop().await;

    // The leader rotates again, covering it; the running operation follows
    // the newer CA, its progress going back, and says why.
    wait_until("the leader's newer rotation", || async {
        cluster(&cps[lead]).signing_fp() != first_fp
    })
    .await;
    let new_fp = cluster(&cps[lead]).signing_fp();
    assert!(
        cluster(&cps[lead])
            .ca_state()
            .is_some_and(|s| s.covers.contains(&lid)),
        "the newer rotation covers the server that left"
    );
    // The three servers left renew from it; the agent never does.
    wait_for_op(
        "the operation to follow the newer CA",
        &cps[lead],
        &op,
        |o| {
            o.running()
                && (o.status.done, o.status.total) == (3, 4)
                && o.status.message.starts_with(&format!(
                    "3 of 4 nodes renewed from CA {}; the old CA is retired at ",
                    &new_fp[..12]
                ))
                && o.status
                    .message
                    .ends_with("(started again with a newer CA: a server left)")
        },
    )
    .await;
    let rotations = ops_where(&cps[lead], |w| matches!(w, Work::RotateCa { .. }));
    assert_eq!(rotations.len(), 1, "no second operation: {rotations:?}");

    // It ends once, at the newer rotation's grace, naming the agent left.
    let o = ended_once_everywhere(&cps, &rest, &op).await;
    assert_eq!(
        (o.status.state, o.status.phase.as_str()),
        (State::Done, "retired"),
        "{o:?}"
    );
    assert_eq!(
        o.status.message,
        "the old CA is retired; agent1 still holds a certificate from it and needs a rejoin token (started again with a newer CA: a server left)"
    );
    // The count at the end leaves out the node that didn't renew.
    assert_eq!((o.status.done, o.status.total), (3, 4), "{o:?}");
    assert_eq!(o.meta.created_by, by, "still the person's");
    let ends = op_ends(&cps[lead], &op);
    assert_eq!(ends[0]["principal"], json!({ "system": "ca" }));
    for &i in &rest {
        let c = cluster(&cps[i]);
        assert!(
            c.ca_state()
                .is_some_and(|s| s.signing_fp == new_fp && s.retiring.is_empty()),
            "server {i}"
        );
    }
}
