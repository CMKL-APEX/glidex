//! Long operations (spec/34-operations.md) in an in-process cluster, where
//! the unit tests and the model can't reach: a migration's cancel across a
//! change of leader among three servers, a disk move's progress and cancel
//! with a copy slow enough to watch, and an image pull through its real
//! download, restarted by a change of leader.
//!
//! The harness is a small copy of `cluster_tests.rs`'s: this file is its
//! own test binary, so the slow `cp` it puts on `PATH` reaches no other
//! test.

mod common;
mod fake_vhost;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use glidex_control_plane::api::create_router;
use glidex_control_plane::cluster::Cluster;
use glidex_control_plane::cluster::manage::{self, InitOptions, JoinOptions};
use glidex_control_plane::config::Config;
use glidex_control_plane::images::qemu_img;
use glidex_control_plane::node::NodeRole;
use glidex_control_plane::operations::State;
use glidex_control_plane::state::VmManager;
use http_body_util::BodyExt;
use redb::ReadableTable as _;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tower::ServiceExt;

struct Cp {
    manager: Arc<VmManager>,
    router: axum::Router,
    addr: SocketAddr,
    _dir: tempfile::TempDir,
}

/// Stop the controllers while the test's runtime still runs (as in
/// `cluster_tests.rs`).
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

/// How long a test may take once it has its turn.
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

/// The directory of this process's stand-ins on `PATH`: the hypervisors a
/// machine lacks (as `cluster_tests.rs` adds them) and a `cp` that copies
/// slowly while [`slow_copies`] holds ([`FAKE_CP`]).
fn bin_dir() -> &'static Path {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("glidex-op-cluster-bin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut files: Vec<(&str, &str)> = vec![("cp", FAKE_CP)];
        for b in ["cloud-hypervisor", "qemu-system-x86_64"] {
            if glidex_control_plane::hypervisor::resolve_binary(b).is_none() {
                files.push((
                    b,
                    "#!/bin/sh\necho 'a stand-in for the cluster tests' >&2\nexit 1\n",
                ));
            }
        }
        for (name, body) in files {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let joined =
            std::env::join_paths(std::iter::once(dir.clone()).chain(std::env::split_paths(&path)))
                .unwrap();
        // SAFETY: test-only; set once, before any control plane is made,
        // and every test of this binary reads it the same way.
        unsafe {
            std::env::set_var("PATH", joined);
            // The pull's local plain-http server; the check in this process.
            std::env::set_var("GLIDEX_ALLOW_PRIVATE_IMAGE_URLS", "1");
            std::env::set_var("GLIDEX_IMAGE_CHECK", "in-process");
            std::env::set_var("GLIDEX_KERNEL_EXTRACTION", "off");
        }
        dir
    })
}

/// A `cp` that, while the file `slow` beside it holds `<bytes> <seconds>`,
/// copies `cp ... -- <from> <to>` itself, `<bytes>` at a time, each synced
/// and followed by a pause of `<seconds>`: a disk move's copy that takes as
/// long as a test needs to watch its progress or cancel it. Otherwise it is
/// the next `cp` on `PATH`.
const FAKE_CP: &str = r#"#!/usr/bin/python3
import os, sys, time
here = os.path.dirname(os.path.abspath(__file__))
args = sys.argv[1:]

def real():
    for d in os.environ.get("PATH", "").split(os.pathsep):
        if not d or os.path.abspath(d) == here:
            continue
        p = os.path.join(d, "cp")
        if os.path.isfile(p) and os.access(p, os.X_OK):
            os.execv(p, [p] + args)
    sys.exit("cp: no real cp on PATH")

try:
    with open(os.path.join(here, "slow")) as f:
        chunk, pause = f.read().split()
except FileNotFoundError:
    real()
if "--" not in args or len(args) != args.index("--") + 3:
    real()
src, dst = args[args.index("--") + 1:]
with open(src, "rb") as i, open(dst, "wb") as o:
    while True:
        b = i.read(int(chunk))
        if not b:
            break
        o.write(b)
        o.flush()
        os.fsync(o.fileno())
        time.sleep(float(pause))
"#;

/// While this is held, `cp` copies `chunk` bytes per `pause` ([`FAKE_CP`]).
struct SlowCopies;

fn slow_copies(chunk: u64, pause: f64) -> SlowCopies {
    std::fs::write(bin_dir().join("slow"), format!("{chunk} {pause}")).unwrap();
    SlowCopies
}

impl Drop for SlowCopies {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(bin_dir().join("slow"));
    }
}

/// The datastore root of this test process (spec/24-storage.md S11), set once.
fn datastore_root() -> &'static Path {
    static ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let d = tempfile::TempDir::new().unwrap();
        // SAFETY: test-only; every test sets it the same way before reading it.
        unsafe { std::env::set_var("GLIDEX_DATASTORE_ROOT", d.path()) };
        d
    })
    .path()
}

fn new_cp() -> Cp {
    bin_dir();
    datastore_root();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let dir = tempfile::tempdir().unwrap();
    let manager = common::with_db_path(dir.path().join("glidex.db")).unwrap();
    manager.configure(&test_config());
    let router = create_router(manager.clone());
    manager.set_api_router(router.clone());
    Cp {
        manager,
        router,
        addr: format!("127.0.0.1:{}", free_port()).parse().unwrap(),
        _dir: dir,
    }
}

async fn call(cp: &Cp, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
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

/// `call`, again while it answers `503` (a write or a forward right after a
/// change of leader), for up to 30 s.
async fn call_settled(
    cp: &Cp,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(cp, method, uri, body.clone()).await;
        if s != StatusCode::SERVICE_UNAVAILABLE || tokio::time::Instant::now() > deadline {
            return (s, v);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A proto3 JSON 64-bit integer: a string or a number; left out at 0.
fn num(v: &Value) -> u64 {
    match v {
        Value::Null => 0,
        Value::String(s) => s.parse().unwrap_or_else(|_| panic!("not a number: {v}")),
        _ => v.as_u64().unwrap_or_else(|| panic!("not a number: {v}")),
    }
}

fn vm_of(v: &Value) -> &Value {
    assert!(v["vm"].is_object(), "not a VM answer: {v}");
    &v["vm"]
}

fn cluster(cp: &Cp) -> Arc<Cluster> {
    cp.manager.cluster().expect("clustered")
}

/// `n` servers in one cluster, each running its controllers.
async fn form(n: usize) -> Vec<Cp> {
    let cfg = test_config();
    let first = new_cp();
    manage::init(
        &first.manager,
        &cfg,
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
        let cp = new_cp();
        let token = manage::join_token(&cluster(&cps[0]), NodeRole::Server, 600, false, "test")
            .await
            .unwrap();
        manage::join(
            &cp.manager,
            &cfg,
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
    for cp in &cps {
        cp.manager.start_controllers();
    }
    cps
}

/// An agent named `name` joined through `server`, running its controllers
/// when `controllers` says so; without them the test plays its writes.
async fn agent(server: &Cp, name: &str, controllers: bool) -> Cp {
    let agent = new_cp();
    let token = manage::join_token(&cluster(server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &test_config(),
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
    if controllers {
        agent.manager.start_controllers();
    }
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

/// Moves the leadership from `cps[from]` to `cps[to]` (spec/14-clustering.md
/// D38), and waits until `to` leads.
async fn transfer_leader(cps: &[Cp], from: usize, to: usize) {
    let node = cluster(&cps[to]).identity.node_id.clone();
    let (s, v) = call_settled(
        &cps[from],
        "POST",
        "/cluster/transfer-leader",
        Some(json!({ "node": node })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(leader_index(cps, &[0, 1, 2]).await, to);
}

async fn wait_for<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !f().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A node's write of a VM's `status.migration`, made again while it is
/// refused as a conflict (the replica hasn't caught up with another write
/// of the VM), as `cluster_tests.rs`'s `target_writes`.
async fn node_writes(
    node: &VmManager,
    id: &str,
    what: &str,
    f: impl Fn(&mut glidex_control_plane::models::Migration),
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match node.write_migration(id, &f).await {
            Ok(_) => return,
            Err(e)
                if format!("{e:?}").contains("conflict: the VM changed")
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => panic!("{what}: {e:?}"),
        }
    }
}

fn operation(cp: &Cp, id: &str) -> glidex_control_plane::operations::Op {
    cp.manager
        .operations()
        .get(id)
        .unwrap()
        .expect("the operation")
}

/// The audit lines of operation `id`'s step `step` (`end`, `cancel`) in
/// `cp`'s store.
fn op_steps(cp: &Cp, id: &str, step: &str) -> Vec<Value> {
    let db = cp.manager.database();
    let txn = db.begin_read().unwrap();
    let t = txn
        .open_table(glidex_control_plane::store::TableId::Audit.definition())
        .unwrap();
    t.iter()
        .unwrap()
        .map(|r| serde_json::from_slice::<Value>(r.unwrap().1.value()).unwrap())
        .filter(|e| e["details"]["operation"] == id && e["details"]["step"] == step)
        .collect()
}

/// Waits for operation `id` to end on `cp`, and for its end's audit line
/// (written just after the record ends); checks the end is audited once.
async fn ended(cp: &Cp, id: &str) -> glidex_control_plane::operations::Op {
    wait_for("the operation's end", || async {
        !operation(cp, id).running()
    })
    .await;
    wait_for("the end's audit line", || async {
        !op_steps(cp, id, "end").is_empty()
    })
    .await;
    let ends = op_steps(cp, id, "end");
    assert_eq!(ends.len(), 1, "{id}: {ends:?}");
    operation(cp, id)
}

/// A migration's cancel across a change of leader among three servers
/// (spec/34-operations.md D21, D5): one asked on the old leader, whose
/// runner has asked the migration to cancel when the leadership moves, and
/// one asked through a follower after it moved. The new leader follows
/// both records to their ends without asking the first again: each ends
/// cancelled once, its cancel step audited once, and the VMs name no
/// operation. The nodes' writes are the test's, as in `cluster_tests.rs`'s
/// `a_migrations_operation_follows_its_record`.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_migrations_cancel_carries_across_a_change_of_leader() {
    use glidex_control_plane::models::{Migration, MigrationPhase};
    let _one = serial().await;
    let cps = form(3).await;
    let leader = leader_index(&cps, &[0, 1, 2]).await;
    let target = agent(&cps[leader], "agent1", false).await;
    let target_id = target.manager.local_node_id();
    wait_for("operations on every server", || async {
        cps.iter().all(|cp| cp.manager.operations_supported())
    })
    .await;
    // The source: a server other than the leader, which stays up.
    let source = (0..3).find(|i| *i != leader).unwrap();
    let source_id = cps[source].manager.local_node_id();
    let mut ids = Vec::new();
    for name in ["before", "after"] {
        let (s, v) = call_settled(
            &cps[leader],
            "POST",
            "/vms",
            Some(json!({ "name": name, "vcpu_count": 1, "mem_size_mib": 256,
                         "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
                         "firmware_path": "/path/to/CLOUDHV.fd",
                         "rootfs_path": "/path/to/disk.raw", "node": source_id })),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        ids.push(vm_of(&v)["id"].as_str().unwrap().to_string());
    }
    for id in &ids {
        wait_for("the VM placed", || async {
            cps[leader]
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
    let (before, after) = (&ids[0], &ids[1]);
    let start = |id: &str| {
        let (mgr, id, node) = (
            cps[leader].manager.clone(),
            id.to_string(),
            target_id.clone(),
        );
        async move {
            let mut p = mgr.get_vm(&id).await.unwrap().status.placement.unwrap();
            p.node = node.clone();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let m = Migration {
                target: node.clone(),
                phase: MigrationPhase::Preparing,
                started_at: now,
                updated_at: now,
                downtime_ms: 300,
                placement: Some(p),
                ..Default::default()
            };
            mgr.__start_migration_for_tests(&id, Some(&node), m, "user:test")
                .await
                .unwrap()
                .operation
                .expect("operations are on")
                .0
                .meta
                .id
        }
    };
    let phase = |mgr: Arc<VmManager>, id: String| async move {
        mgr.get_vm(&id)
            .await
            .ok()
            .and_then(|v| v.status.migration)
            .map(|m| m.phase)
    };
    let op_before = start(before).await;
    let op_after = start(after).await;
    for id in [before, after] {
        wait_for("the target to see the record", || async {
            phase(target.manager.clone(), id.clone()).await == Some(MigrationPhase::Preparing)
        })
        .await;
    }

    // The first cancelled on the old leader, whose runner asks it.
    let (s, v) = call(
        &cps[leader],
        "POST",
        &format!("/operations/{op_before}/cancel"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    wait_for("the old leader's runner to have asked", || async {
        operation(&cps[leader], &op_before).status.cursor == b"stop-asked"
    })
    .await;
    wait_for("the target to see Cancelling", || async {
        phase(target.manager.clone(), before.clone()).await == Some(MigrationPhase::Cancelling)
    })
    .await;

    // The leadership moves to the third server.
    let new_leader = (0..3).find(|i| *i != leader && *i != source).unwrap();
    transfer_leader(&cps, leader, new_leader).await;
    for id in [&op_before, &op_after] {
        assert!(operation(&cps[new_leader], id).running());
    }

    // The second cancelled through a follower (the old leader), forwarded to
    // the new one, whose runner asks it.
    let (s, v) = call_settled(
        &cps[leader],
        "POST",
        &format!("/operations/{op_after}/cancel"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["operation"]["cancel_requested_by"].is_string(), "{v}");
    wait_for("the target to see the second Cancelling", || async {
        phase(target.manager.clone(), after.clone()).await == Some(MigrationPhase::Cancelling)
    })
    .await;
    // The runner records that it asked after asking (`runner::acted`), so
    // the target can see Cancelling before the cursor moves (#872).
    wait_for("the new leader's runner to have asked", || async {
        operation(&cps[new_leader], &op_after).status.cursor == b"stop-asked"
    })
    .await;
    let m = cps[new_leader]
        .manager
        .get_vm(after)
        .await
        .unwrap()
        .status
        .migration
        .unwrap();
    assert!(
        m.cancel_asked && m.reason.starts_with("cancelled by"),
        "{m:?}"
    );

    // The nodes let go of both; the new leader ends them cancelled.
    for id in [before, after] {
        node_writes(&target.manager, id, "the target's release", |m| {
            m.target_released = true
        })
        .await;
        node_writes(&cps[source].manager, id, "the source's end", |m| {
            m.phase = MigrationPhase::Failed
        })
        .await;
    }
    for (id, vm) in [(&op_before, before), (&op_after, after)] {
        let o = ended(&cps[new_leader], id).await;
        assert_eq!(o.status.state, State::Cancelled, "{o:?}");
        assert!(o.status.message.starts_with("cancelled by"), "{o:?}");
        assert_eq!(o.status.phase, "failed", "{o:?}");
        let ends = op_steps(&cps[new_leader], id, "end");
        assert_eq!(ends[0]["principal"], json!({ "system": "migration" }));
        // Asked once: by the old leader's runner for the first, the new
        // one's for the second, and never again by the other.
        let cancels = op_steps(&cps[new_leader], id, "cancel");
        assert_eq!(cancels.len(), 1, "{id}: {cancels:?}");
        wait_for("the VM to name no operation", || async {
            cps[new_leader]
                .manager
                .get_vm(vm)
                .await
                .unwrap()
                .status
                .operation
                .is_none()
        })
        .await;
    }
    // Every server holds the same ends.
    for cp in &cps {
        wait_for("every server to have both ends", || async {
            !operation(cp, &op_before).running() && !operation(cp, &op_after).running()
        })
        .await;
        assert_eq!(
            operation(cp, &op_before),
            operation(&cps[new_leader], &op_before)
        );
        assert_eq!(
            operation(cp, &op_after),
            operation(&cps[new_leader], &op_after)
        );
    }
}

/// A server and an agent (`agent1`) running their controllers, a shared
/// datastore both reach (`shared-mv`), and a 1 GiB qcow2 disk on the
/// agent's own datastore with 8 MiB of data in it, under a VM there that
/// never starts. The disk's id, its file and the shared datastore's directory.
async fn disk_to_move() -> (Cp, Cp, String, PathBuf, PathBuf) {
    let root = datastore_root();
    let cps = form(1).await;
    let server = cps.into_iter().next().unwrap();
    let agent = agent(&server, "agent1", true).await;
    let shared = root.join(format!("shared-mv-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&shared).unwrap();
    let body =
        json!({ "name": "shared-mv", "path": shared, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone())).await;
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break;
    }
    wait_for("both nodes reaching shared-mv", || async {
        let (_, v) = call(&server, "GET", "/datastores/shared-mv", None).await;
        v["datastore"]["node_status"]
            .as_array()
            .is_some_and(|r| r.len() == 2 && r.iter().all(|r| r["reachable"] == true))
    })
    .await;
    wait_for("operations on", || async {
        server.manager.operations_supported()
    })
    .await;
    let (_, projects) = call(&server, "GET", "/projects", None).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let (s, d) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "mv", "project": project, "size_gib": 1 })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    let disk_id = d["disk"]["id"].as_str().unwrap().to_string();
    let vm = json!({ "name": "mv-vm", "vcpu_count": 1, "mem_size_mib": 256,
                     "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
                     "kernel_image_path": "/path/to/vmlinux", "root_disk": "mv", "node": "agent1" });
    let (s, v) = call(&server, "POST", "/vms", Some(vm)).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    wait_for("the disk made on the agent", || async {
        server
            .manager
            .images()
            .get_disk(&disk_id)
            .is_ok_and(|d| d.phase == glidex_control_plane::images::DiskPhase::Ready)
    })
    .await;
    let images = agent.manager.images();
    let path = images.disk_path(&images.get_disk(&disk_id).unwrap());
    // Data to copy, so the copy's progress is more than the qcow2 header.
    let out = qemu_io(&path, &["write", "-P", "0xab", "0", "8M"], false);
    assert!(out.contains("wrote 8388608/8388608 bytes"), "{out}");
    (server, agent, disk_id, path, shared)
}

/// `qemu-io -f qcow2 -c "<cmd>" <path>`, read-only when `read_only` says
/// so, through glidex's tool runner (#782); its output.
fn qemu_io(path: &Path, cmd: &[&str], read_only: bool) -> String {
    let tool = qemu_img::QEMU_IO.find().expect("qemu-io");
    let mut c = std::process::Command::new(tool);
    c.args(["-f", "qcow2"]);
    if read_only {
        c.arg("-r");
    }
    c.arg("-c").arg(cmd.join(" ")).arg(path);
    let out = qemu_img::run_command(&mut c).unwrap_or_else(|e| panic!("{c:?}: {e}"));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Starts the move of disk `mv` to `shared-mv`; its operation's id.
async fn start_move(server: &Cp, disk_id: &str) -> String {
    let (s, v) = call(
        server,
        "POST",
        "/disks/mv/move",
        Some(json!({ "datastore": "shared-mv" })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["operation"]["kind"], "move-disk", "{v}");
    assert_eq!(v["operation"]["target"], format!("disk:{disk_id}"), "{v}");
    v["operation"]["id"].as_str().unwrap().to_string()
}

/// A disk move's progress in a cluster (spec/34-operations.md D27): the
/// agent copies (a `cp` slowed to 512 KiB a quarter second, [`FAKE_CP`]),
/// records the bytes written in `moving.bytes` through the leader, and the
/// leader's operation shows them as `done` of the disk's size, through
/// `GET /operations/{id}`: several values, going up, never past the total,
/// while the phase is `copying`. It ends done, the data whole on the new
/// datastore.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_disk_moves_progress_is_the_movers_copy() {
    let _one = serial().await;
    let (server, agent, disk_id, old, _) = disk_to_move().await;
    let slow = slow_copies(512 * 1024, 0.25);
    let op = start_move(&server, &disk_id).await;

    let mut seen: Vec<u64> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let (s, v) = call(&server, "GET", &format!("/operations/{op}"), None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let o = &v["operation"];
        if o["state"] != "OPERATION_STATE_RUNNING" {
            break;
        }
        let (done, total) = (num(&o["done"]), num(&o["total"]));
        if done > 0 {
            assert_eq!(total, 1 << 30, "{v}");
            assert!(done <= total, "{v}");
            assert_eq!(o["phase"], "copying", "{v}");
            assert_eq!(o["unit"], "bytes", "{v}");
            if seen.last() != Some(&done) {
                seen.push(done);
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the move didn't end: {v}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(slow);
    assert!(seen.len() >= 2, "progress seen while copying: {seen:?}");
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
    // The copy writes the qcow2's 8 MiB of data, and the header.
    assert!(*seen.last().unwrap() <= 9 << 20, "{seen:?}");
    let o = ended(&server, &op).await;
    assert_eq!(o.status.state, State::Done, "{o:?}");
    assert_eq!(o.status.message, "moved to datastore shared-mv");
    assert!(o.status.done >= *seen.last().unwrap(), "never back: {o:?}");
    let d = server.manager.images().get_disk(&disk_id).unwrap();
    assert!(d.moving.is_none() && d.operation.is_none(), "{d:?}");
    let new = agent.manager.images().disk_path(&d);
    assert!(new.starts_with(datastore_root()), "{d:?}");
    assert_ne!(new, old);
    let out = qemu_io(&new, &["read", "-P", "0xab", "0", "8M"], true);
    assert!(
        out.contains("read 8388608/8388608 bytes") && !out.contains("failed"),
        "{out}"
    );
    wait_for("the agent's old file removed", || async { !old.exists() }).await;
}

/// A disk move's cancel in a cluster (spec/34-operations.md D26): while the
/// agent copies (a `cp` slowed to 128 KiB a half second, so the copy takes
/// over half a minute), `POST /operations/{id}/cancel` on the server; the
/// leader's runner asks the mover (`moving.cancel_asked`), the agent kills
/// its copy and removes it, and ends the move with the disk where it was.
/// The operation ends cancelled, its cancel and end audited once; the
/// disk names no operation, stays on the agent's datastore with its data,
/// and nothing of the copy is left on the shared one.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_disk_moves_cancel_stops_the_movers_copy() {
    let _one = serial().await;
    let (server, agent, disk_id, old, shared) = disk_to_move().await;
    let slow = slow_copies(128 * 1024, 0.5);
    let op = start_move(&server, &disk_id).await;
    // The copy is under way: its progress is recorded.
    wait_for("the copy's progress", || async {
        operation(&server, &op).status.done > 0
    })
    .await;
    let (s, v) = call(&server, "POST", &format!("/operations/{op}/cancel"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["operation"]["cancel_requested_by"].is_string(), "{v}");
    let o = ended(&server, &op).await;
    drop(slow);
    assert_eq!(o.status.state, State::Cancelled, "{o:?}");
    assert_eq!(o.status.phase, "cancelled", "{o:?}");
    assert_eq!(
        o.status.message, "cancelled; it stays on datastore local",
        "{o:?}"
    );
    assert!(o.status.done < 9 << 20, "stopped part way: {o:?}");
    assert_eq!(op_steps(&server, &op, "cancel").len(), 1);
    let ends = op_steps(&server, &op, "end");
    assert_eq!(ends[0]["principal"], json!({ "system": "disk-move" }));
    assert_eq!(ends[0]["action"], "moveDisk", "{ends:?}");
    let d = server.manager.images().get_disk(&disk_id).unwrap();
    assert!(d.moving.is_none() && d.operation.is_none(), "{d:?}");
    assert_eq!(d.datastore, "local", "{d:?}");
    let (_, dv) = call(&server, "GET", "/disks/mv", None).await;
    assert!(dv["disk"]["operation"].is_null(), "{dv}");
    // Its data where it was, and no copy left on the shared datastore.
    assert_eq!(agent.manager.images().disk_path(&d), old);
    let out = qemu_io(&old, &["read", "-P", "0xab", "0", "8M"], true);
    assert!(
        out.contains("read 8388608/8388608 bytes") && !out.contains("failed"),
        "{out}"
    );
    // (The volume's lock file stays, as every volume's does.)
    let left: Vec<PathBuf> = walk(&shared)
        .into_iter()
        .filter(|p| p.to_string_lossy().contains(&disk_id) && !p.starts_with(shared.join(".locks")))
        .collect();
    assert!(left.is_empty(), "the copy's files left: {left:?}");
}

/// What a move leaves and can't be removed at once (spec/24-storage.md
/// S54): the agent's old file is swapped for a directory while it is
/// copied, so its removal fails. The move ends done all the same; the disk
/// names the old copy and why it is there, and can't move back onto it.
/// Once the disk is the server's to act on, the agent still removes what
/// was left to it, and then the disk moves back, its data whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn an_old_copy_is_its_nodes_to_remove_until_it_is_gone() {
    let _one = serial().await;
    let (server, agent, disk_id, old, _) = disk_to_move().await;
    let (server_id, agent_id) = (
        server.manager.local_node_id(),
        agent.manager.local_node_id(),
    );
    wait_for("every node at the level", || async {
        server.manager.left_behind_supported()
    })
    .await;
    let slow = slow_copies(1024 * 1024, 0.25);
    let op = start_move(&server, &disk_id).await;
    wait_for("the copy's progress", || async {
        operation(&server, &op).status.done > 0
    })
    .await;
    // The copy reads on from the file it has open.
    let aside = old.with_extension("aside");
    std::fs::rename(&old, &aside).unwrap();
    std::fs::create_dir(&old).unwrap();
    let o = ended(&server, &op).await;
    drop(slow);
    assert_eq!(o.status.state, State::Done, "{o:?}");
    let disk = || server.manager.images().get_disk(&disk_id).unwrap();
    wait_for("why the old copy is still there", || async {
        disk().left_behind.iter().any(|l| l.failed.is_some())
    })
    .await;
    let d = disk();
    assert_eq!(d.left_behind.len(), 1, "{d:?}");
    let l = &d.left_behind[0];
    assert_eq!(l.datastore, "local", "{l:?}");
    assert_eq!(l.node.as_deref(), Some(agent_id.as_str()), "{l:?}");
    assert_eq!(l.by, agent_id, "{l:?}");
    let (_, v) = call(&server, "GET", "/disks/mv", None).await;
    assert_eq!(v["disk"]["status"], "ready", "{v}");
    assert_eq!(v["disk"]["left_behind"][0]["datastore"], "local", "{v}");
    assert!(v["disk"]["left_behind"][0]["reason"].is_string(), "{v}");
    let back = json!({ "datastore": "local", "wait_secs": 60 });
    let (s, v) = call(&server, "POST", "/disks/mv/move", Some(back.clone())).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    // Its VM placed on the server: the agent no longer acts on the disk.
    let (_, n) = call(&server, "GET", "/vms", None).await;
    let vm = n["vms"][0]["id"].as_str().unwrap_or_else(|| {
        n["vms"][0]["meta"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{n}"))
    });
    let place = |node: String| json!({ "node": node });
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{vm}/place"),
        Some(place(server_id.clone())),
    )
    .await;
    assert!(s.is_success(), "{v}");
    wait_for("the server acting on the disk", || async {
        disk().worker.as_deref() == Some(server_id.as_str())
    })
    .await;
    assert_eq!(disk().left_behind.len(), 1);

    // A file there again: the agent removes it, and the record forgets it.
    std::fs::remove_dir(&old).unwrap();
    std::fs::rename(&aside, &old).unwrap();
    wait_for("the old copy removed", || async {
        disk().left_behind.is_empty()
    })
    .await;
    assert!(!old.exists());

    // And back: what is there now is the disk's, and stays.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{vm}/place"),
        Some(place(agent_id.clone())),
    )
    .await;
    assert!(s.is_success(), "{v}");
    wait_for("the agent acting on the disk", || async {
        disk().worker.as_deref() == Some(agent_id.as_str())
    })
    .await;
    let (s, v) = call(&server, "POST", "/disks/mv/move", Some(back)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    wait_for("nothing left behind", || async {
        let d = disk();
        d.moving.is_none() && d.left_behind.is_empty()
    })
    .await;
    assert_eq!(disk().node.as_deref(), Some(agent_id.as_str()));
    tokio::time::sleep(Duration::from_secs(2)).await;
    let out = qemu_io(&old, &["read", "-P", "0xab", "0", "8M"], true);
    assert!(
        out.contains("read 8388608/8388608 bytes") && !out.contains("failed"),
        "{out}"
    );
}

/// [`disk_to_move`]'s cluster with a fake hyperstor, datastore `hs`, and a
/// `hyperstor-vhost` on each node, which both reach it through.
struct OnHyperstor {
    server: Cp,
    agent: Cp,
    disk: String,
    /// The disk's file on the agent.
    old: PathBuf,
    hs: glidex_control_plane::datastore::hyperstor_fake::FakeHyperstor,
    on_server: Arc<fake_vhost::FakeVhost>,
    on_agent: Arc<fake_vhost::FakeVhost>,
    _dir: tempfile::TempDir,
}

async fn with_hyperstor() -> OnHyperstor {
    use fake_vhost::FakeVhost;
    use glidex_control_plane::cluster::runtime::SecretsKey as _;
    use glidex_control_plane::datastore::hyperstor_fake::{CLUSTER, FakeHyperstor, FakeSecrets};
    use glidex_control_plane::datastore::record;
    let (server, agent, disk_id, old, _) = disk_to_move().await;
    let hs = FakeHyperstor::start().await;
    hs.state.lock().unwrap().trash = Some(Default::default());
    let volumes = hs.state.lock().unwrap().made.clone();
    let dir = tempfile::tempdir().unwrap();
    let node = |name: &str| {
        FakeVhost::start(
            &dir.path().join(name),
            &dir.path().join("data"),
            volumes.clone(),
        )
    };
    let (on_server, on_agent) = (node("s"), node("a"));
    for (cp, v) in [(&server, &on_server), (&agent, &on_agent)] {
        cp.manager.images().__set_vhost_dir_for_tests(v.dir.clone());
    }
    let secrets = Arc::new(FakeSecrets::default());
    let owner = record::hyperstor_secret_owner("hs");
    secrets.seal_value(&owner, "key", &hs.identity.key).unwrap();
    server.manager.set_secrets_key(secrets);
    let ds = record::Datastore {
        id: "hs".into(),
        name: "hs".into(),
        driver: hs.driver(1, CLUSTER),
        nodes: Vec::new(),
        default_for_disks: false,
        overcommit: true,
        created_at: 1,
    };
    record::put(&server.manager.database(), &ds, &record::root()).unwrap();
    wait_for("both nodes reaching hs", || async {
        for cp in [&server, &agent] {
            let m = cp.manager.clone();
            tokio::task::spawn_blocking(move || m.probe_datastores())
                .await
                .unwrap();
        }
        let rows = record::rows(&server.manager.database(), "hs").unwrap();
        rows.len() == 2 && rows.values().all(|r| r.reachable)
    })
    .await;
    OnHyperstor {
        server,
        agent,
        disk: disk_id,
        old,
        hs,
        on_server,
        on_agent,
        _dir: dir,
    }
}

/// Starts the move of disk `mv` to datastore `to`; its operation's id.
async fn move_to(server: &Cp, to: &str) -> String {
    let body = json!({ "datastore": to });
    let mut r = (StatusCode::CONFLICT, Value::Null);
    // Until the server knows every node runs this release.
    for _ in 0..100 {
        r = call(server, "POST", "/disks/mv/move", Some(body.clone())).await;
        if r.0 != StatusCode::CONFLICT {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(r.0, StatusCode::ACCEPTED, "{}", r.1);
    r.1["operation"]["id"].as_str().unwrap().to_string()
}

/// A disk of an agent's moves onto hyperstor (spec/24-storage.md §8.6), its
/// VM staying on the agent: the server makes the volume with glidex's
/// identity, the agent, which has none, copies through its own
/// `hyperstor-vhost`, and no data passes through the server's. First
/// cancelled part way, which leaves nothing, then whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn an_agents_disk_moves_onto_hyperstor_past_the_server() {
    use fake_vhost::Trouble;
    use glidex_control_plane::datastore::hyperstor::volume_id;
    let _one = serial().await;
    let w = with_hyperstor().await;
    let (server, hs, on_server, on_agent) = (&w.server, &w.hs, &w.on_server, &w.on_agent);
    let (disk_id, old) = (&w.disk, &w.old);
    let disk = || server.manager.images().get_disk(disk_id).unwrap();
    let volume = volume_id(&disk());

    on_agent.trouble(Trouble {
        pace: Duration::from_millis(500),
        ..Default::default()
    });
    let op = move_to(server, "hs").await;
    wait_for("the copy under way", || async {
        on_agent.served(&volume) > 2
    })
    .await;
    let (s, v) = call(server, "POST", &format!("/operations/{op}/cancel"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let o = ended(server, &op).await;
    assert_eq!(o.status.state, State::Cancelled, "{o:?}");
    let d = disk();
    assert!(d.moving.is_none() && d.left_behind.is_empty(), "{d:?}");
    assert_eq!(d.datastore, "local");
    assert!(old.exists() && on_agent.attached().is_empty());
    assert!(hs.pool_of(&volume).is_none());
    assert!(hs.state.lock().unwrap().trash.as_ref().unwrap().is_empty());

    let op = move_to(server, "hs").await;
    let o = ended(server, &op).await;
    assert_eq!(o.status.state, State::Done, "{o:?}");
    assert_eq!(o.status.message, "moved to datastore hs");
    assert_eq!(o.status.done, 1 << 30, "{o:?}");
    wait_for("the source gone, and a server its worker", || async {
        let d = disk();
        d.left_behind.is_empty() && d.worker == Some(server.manager.local_node_id())
    })
    .await;
    let d = disk();
    assert_eq!(
        (d.datastore.as_str(), d.node.as_deref()),
        ("hs", None),
        "{d:?}"
    );
    assert!(!old.exists() && on_agent.attached().is_empty());
    assert!(
        !on_server
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|a| a == "attach")
    );
    let f = std::fs::File::open(on_agent.file(&volume)).unwrap();
    assert_eq!(f.metadata().unwrap().len(), 1 << 30);
    use std::os::unix::fs::FileExt;
    let mut data = vec![0u8; 9 << 20];
    f.read_exact_at(&mut data, 0).unwrap();
    assert!(data[..8 << 20].iter().all(|b| *b == 0xab));
    assert!(data[8 << 20..].iter().all(|b| *b == 0));

    // And off it again, to the agent's own storage, where its VM is placed:
    // the agent copies, and the server deletes the volume it leaves.
    let op = move_to(server, "local").await;
    let o = ended(server, &op).await;
    assert_eq!(o.status.state, State::Done, "{o:?}");
    let d = disk();
    let agents = w.agent.manager.local_node_id();
    assert_eq!(
        (d.datastore.as_str(), d.node.as_deref()),
        ("local", Some(agents.as_str())),
        "{d:?}"
    );
    wait_for("the volume in the trash", || async {
        disk().left_behind.is_empty()
    })
    .await;
    let trash = hs.state.lock().unwrap().trash.clone().unwrap();
    assert!(trash.contains_key(&volume), "{trash:?}");
    assert!(hs.pool_of(&volume).is_none() && on_agent.attached().is_empty());
    let asked = on_server.asked.lock().unwrap().clone();
    assert!(!asked.iter().any(|a| a == "attach"), "{asked:?}");
    let events = server.manager.object_events("disk", disk_id).unwrap();
    assert!(
        !events.iter().any(|e| e.reason == "OldCopyNotRemoved"),
        "{events:?}"
    );
    let f = std::fs::File::open(w.agent.manager.images().disk_path(&d)).unwrap();
    assert_eq!(f.metadata().unwrap().len(), 1 << 30);
    let mut back = vec![0u8; 9 << 20];
    f.read_exact_at(&mut back, 0).unwrap();
    assert!(back == data, "what it read on hyperstor");
}

/// A mover that has lost the servers records its switch only for itself. It
/// keeps the source until the leader has taken that: here the leader takes a
/// cancel first, refuses the switch, and removes the volume, so the source is
/// the only copy there is.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_cut_off_mover_keeps_the_source_the_leader_goes_back_to() {
    use fake_vhost::Trouble;
    use glidex_control_plane::datastore::hyperstor::volume_id;
    let _one = serial().await;
    let w = with_hyperstor().await;
    let server = &w.server;
    let disk = |cp: &Cp| cp.manager.images().get_disk(&w.disk).unwrap();
    let volume = volume_id(&disk(server));
    w.on_agent.trouble(Trouble {
        pace: Duration::from_millis(300),
        ..Default::default()
    });
    let op = move_to(server, "hs").await;
    wait_for("the copy under way", || async {
        w.on_agent.served(&volume) > 2
    })
    .await;
    let link = w.agent.manager.node_link().unwrap();
    link.set_partitioned(true);
    let (s, v) = call(server, "POST", &format!("/operations/{op}/cancel"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    wait_for("the cancel recorded", || async {
        disk(server).moving.is_some_and(|m| m.cancel_asked)
    })
    .await;
    w.on_agent.pace(&volume, Duration::ZERO);
    wait_for("the agent's own switch", || async {
        disk(&w.agent).datastore == "hs"
    })
    .await;
    // Rounds enough to have removed it.
    for _ in 0..3 {
        let _ = w.agent.manager.reconcile_disk(&w.disk).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(w.old.exists(), "the source, while the leader hasn't said");
    link.set_partitioned(false);
    let o = ended(server, &op).await;
    assert_eq!(o.status.state, State::Cancelled, "{o:?}");
    let d = disk(server);
    assert_eq!(d.datastore, "local", "{d:?}");
    assert!(w.old.exists(), "its only copy");
    let out = qemu_io(&w.old, &["read", "-P", "0xab", "0", "8M"], true);
    assert!(out.contains("read 8388608/8388608 bytes"), "{out}");
    assert!(w.hs.pool_of(&volume).is_none());
    wait_for("nothing held, and the agent told", || async {
        w.on_agent.attached().is_empty() && disk(&w.agent).datastore == "local"
    })
    .await;
}

/// Every file under `dir`.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// An image server for one file, `GET /image.raw`, that sends it 64 KiB at
/// a time, a pause of 100 ms before each, until `fast` is set; each request
/// counted. No ETag: a download that starts again starts from zero.
struct SlowServer {
    base: String,
    fast: Arc<AtomicBool>,
    hits: Arc<AtomicUsize>,
}

async fn slow_server(data: Vec<u8>) -> SlowServer {
    use axum::response::IntoResponse;
    let fast = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let data = Arc::new(data);
    let (f, h) = (fast.clone(), hits.clone());
    let app = axum::Router::new().route(
        "/image.raw",
        axum::routing::get(move || {
            let (data, fast) = (data.clone(), f.clone());
            h.fetch_add(1, Ordering::SeqCst);
            async move {
                const CHUNK: usize = 64 * 1024;
                let len = data.len();
                let stream = futures_util::stream::unfold(0usize, move |at| {
                    let (data, fast) = (data.clone(), fast.clone());
                    async move {
                        if at >= data.len() {
                            return None;
                        }
                        if !fast.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        let end = (at + CHUNK).min(data.len());
                        let chunk = axum::body::Bytes::copy_from_slice(&data[at..end]);
                        Some((Ok::<_, std::io::Error>(chunk), end))
                    }
                });
                let mut resp = Body::from_stream(stream).into_response();
                resp.headers_mut()
                    .insert("content-length", len.to_string().parse().unwrap());
                resp
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    SlowServer {
        base: format!("http://{addr}"),
        fast,
        hits,
    }
}

/// A pull through its real download, across a real change of leader
/// (spec/34-operations.md D28, O12): `POST /images` from a URL on a local,
/// slow image server; the leader downloads, and its operation shows the
/// bytes received of the download's length. The leadership moves part way:
/// the new leader starts the download again from zero (a second request
/// to the server), and the operation's progress goes back, its message
/// saying "restarted on a new leader". The rest comes fast: the image is
/// checked and ready, and the operation ends done, once, with every byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_pull_restarts_on_a_new_leader_and_its_progress_goes_back() {
    let _one = serial().await;
    // 16 MiB of a raw disk that isn't all zeros: at the server's slow pace,
    // over 25 s to send.
    let mut data = vec![0u8; 16 << 20];
    for (i, b) in data.iter_mut().enumerate() {
        *b = (i / 4096 % 251) as u8;
    }
    let total = data.len() as u64;
    let server = slow_server(data).await;
    let cps = form(3).await;
    let leader = leader_index(&cps, &[0, 1, 2]).await;
    wait_for("pulls as operations on every server", || async {
        cps.iter()
            .all(|cp| cp.manager.import_operations_supported())
    })
    .await;

    let (s, v) = call_settled(
        &cps[leader],
        "POST",
        "/images",
        Some(json!({ "url": format!("{}/image.raw", server.base), "name": "slow" })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let image_id = v["image"]["id"].as_str().unwrap().to_string();
    let op = v["operation"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("an operation: {v}"))
        .to_string();
    assert_eq!(v["operation"]["kind"], "import-image", "{v}");

    // The leader's download, as the operation shows it (the download
    // records its progress every 5 s).
    wait_for("the first download's progress", || async {
        let o = operation(&cps[leader], &op);
        o.status.done > 0 && o.status.total == total
    })
    .await;
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    let first = operation(&cps[leader], &op);
    assert_eq!(first.status.phase, "downloading", "{first:?}");
    assert_eq!(first.status.message, "downloading slow", "{first:?}");
    assert!(first.status.done < total, "{first:?}");

    // The leadership moves: the new leader downloads it again, from zero.
    let new_leader = (0..3).find(|i| *i != leader).unwrap();
    transfer_leader(&cps, leader, new_leader).await;
    wait_for("the new leader's request", || async {
        server.hits.load(Ordering::SeqCst) >= 2
    })
    .await;
    wait_for("the progress back, saying why", || async {
        let o = operation(&cps[new_leader], &op);
        o.status.message.contains("restarted on a new leader")
    })
    .await;
    let back = operation(&cps[new_leader], &op);
    assert!(back.running(), "{back:?}");
    assert!(back.status.done < first.status.done, "{first:?} {back:?}");
    assert_eq!(
        back.status.message, "downloading slow (restarted on a new leader)",
        "{back:?}"
    );

    // The rest fast: checked, ready, and done with every byte.
    server.fast.store(true, Ordering::SeqCst);
    let o = ended(&cps[new_leader], &op).await;
    assert_eq!(o.status.state, State::Done, "{o:?}");
    assert_eq!((o.status.done, o.status.total), (total, total), "{o:?}");
    let ends = op_steps(&cps[new_leader], &op, "end");
    assert_eq!(ends[0]["principal"], json!({ "system": "image-import" }));
    let (s, v) = call_settled(
        &cps[new_leader],
        "GET",
        &format!("/images/{image_id}"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["status"]["state"], "IMAGE_STATE_READY", "{v}");
    assert!(v["image"]["operation"].is_null(), "{v}");
    let img = cps[new_leader]
        .manager
        .images()
        .get_image(&image_id)
        .unwrap();
    assert_eq!(img.virtual_size_bytes, total, "{img:?}");
    // The old leader's download doesn't come back over it: still ready a
    // while later, on every server.
    tokio::time::sleep(Duration::from_secs(6)).await;
    for cp in &cps {
        wait_for("every server to have it ready", || async {
            cp.manager
                .images()
                .get_image(&image_id)
                .is_ok_and(|i| i.status == glidex_control_plane::images::ImageStatus::Ready)
        })
        .await;
        assert_eq!(operation(cp, &op), o);
    }
}
