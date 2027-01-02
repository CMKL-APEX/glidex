//! Three control planes on one machine, each with its own directory and
//! ports, joined over real mutual TLS (spec/14-clustering.md §17 C2): writes
//! through any of them reach the leader, reads see them, and killing the
//! leader doesn't stop the cluster.
//!
//! The process-wide identity in `authz` is shared by the three, which is
//! harmless here because authentication is off.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use glidex_control_plane::api::create_router;
use glidex_control_plane::cluster::Cluster;
use glidex_control_plane::cluster::manage::{self, InitOptions, JoinOptions};
use glidex_control_plane::config::Config;
use glidex_control_plane::node::{NodePhase, NodeRole};
use glidex_control_plane::state::VmManager;
use glidex_raftstore::openraft::async_runtime::WatchReceiver;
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
    /// Holds this control plane's secrets key (spec/19-tenancy.md §13), for
    /// the tests that need one (`with_secrets`).
    secrets: Option<Arc<glidex_control_plane::auth::AuthService>>,
    _dir: tempfile::TempDir,
}

/// `cp` with an auth service on its store whose secrets key sits beside
/// it, given to the manager the way the control plane does.
fn with_secrets(mut cp: Cp) -> Cp {
    let mut cfg = test_config();
    cfg.auth.secrets_key = Some(cp._dir.path().join("secrets.kek"));
    let auth =
        glidex_control_plane::auth::AuthService::disabled_with(cp.manager.database(), cfg).unwrap();
    cp.manager.set_secrets_key(auth.clone());
    cp.secrets = Some(auth);
    cp
}

/// Stop the controllers while the test's runtime still runs. One caught in
/// a status write to the leader (`NodeLink::submit` blocks on the runtime)
/// would otherwise keep the runtime's shutdown waiting for ever.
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

/// How long a test may take once it has its turn, its runtime's shutdown
/// included: a few times the slowest, and longer than any one wait in it,
/// so a failing test still fails with its own message.
const TEST_DEADLINE: Duration = Duration::from_secs(180);

/// Take this test's turn (`SERIAL`) and give it `TEST_DEADLINE`: a test
/// still running then aborts the run, rather than hang it until CI gives up.
async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    let turn = SERIAL.lock().await;
    // The test's thread holds the sender; it goes when the thread ends,
    // after the runtime has shut down.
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
            // Not eprintln!: the test harness captures this thread's output.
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
    // Longer than an agent's 5 s heartbeat plus the leader's 2 s liveness
    // tick: shorter, and a live node flaps between ready and unreachable.
    c.cluster.node_grace_secs = 8;
    c
}

/// Nodes report the hypervisors they find on `PATH`, and the scheduler only
/// places a VM where its hypervisor is. These tests never launch one, so on
/// a machine without them (a CI runner) stand-ins on `PATH` are enough; a
/// machine that has them keeps its own.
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
        let dir =
            std::env::temp_dir().join(format!("glidex-cluster-tests-bin-{}", std::process::id()));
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

fn new_cp() -> Cp {
    hypervisors_on_path();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let dir = tempfile::tempdir().unwrap();
    let manager = common::with_db_path(dir.path().join("glidex.db")).unwrap();
    let router = create_router(manager.clone());
    manager.set_api_router(router.clone());
    Cp {
        manager,
        router,
        addr: format!("127.0.0.1:{}", free_port()).parse().unwrap(),
        secrets: None,
        _dir: dir,
    }
}

async fn call(
    cp: &Cp,
    method: &str,
    uri: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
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

/// A proto3 JSON 64-bit integer: a string (`"100000"`) or a number; left
/// out (null) at its default, 0.
fn num(v: &Value) -> u64 {
    match v {
        Value::Null => 0,
        Value::String(s) => s.parse().unwrap_or_else(|_| panic!("not a number: {v}")),
        _ => v.as_u64().unwrap_or_else(|| panic!("not a number: {v}")),
    }
}

/// The copies of the image in a `GET /images/{id}` answer (`{image}`);
/// proto3 JSON leaves an empty list out.
fn image_copies(v: &Value) -> Vec<Value> {
    assert!(v["image"].is_object(), "not an image: {v}");
    v["image"]["copies"].as_array().cloned().unwrap_or_default()
}

/// The VM in a `{vm}` answer (`POST /vms`, `GET /vms/{id}`, ...), in the
/// proto3 JSON shape (spec/18-grpc.md §9.1).
fn vm_of(v: &Value) -> &Value {
    assert!(v["vm"].is_object(), "not a VM answer: {v}");
    &v["vm"]
}

/// A node's `status.ready` when it is Ready.
const READY: &str = "CONDITION_STATUS_TRUE";

/// The nodes of a `GET /nodes` answer (`{nodes}`); proto3 JSON leaves an
/// empty list out.
fn nodes_of(v: &Value) -> Vec<Value> {
    assert!(v.is_object(), "not a node list: {v}");
    v["nodes"].as_array().cloned().unwrap_or_default()
}

/// An RFC 3339 time in UTC, as proto3 JSON writes a Timestamp
/// (`2026-10-17T08:00:00Z`, maybe with a fraction).
fn is_time(v: &Value) -> bool {
    let Some(t) = v.as_str() else { return false };
    let b = t.as_bytes();
    t.len() >= 20
        && t.ends_with('Z')
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && t[..4].parse::<u32>().is_ok_and(|y| y >= 1970)
}

fn cluster(cp: &Cp) -> Arc<Cluster> {
    cp.manager.cluster().expect("clustered")
}

async fn form(n: usize) -> Vec<Cp> {
    form_with(n, new_cp).await
}

/// `form`, each control plane made by `make`.
async fn form_with(n: usize, make: impl Fn() -> Cp) -> Vec<Cp> {
    let cfg = test_config();
    let first = make();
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
        let cp = make();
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
    cps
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

/// POST /projects until it is accepted (a write right after an election can
/// answer 503 while the new leader settles).
async fn create_project(cp: &Cp, name: &str) -> (StatusCode, Value) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(cp, "POST", "/projects", Some(json!({ "name": name })), &[]).await;
        if s != StatusCode::SERVICE_UNAVAILABLE || tokio::time::Instant::now() > deadline {
            return (s, v);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// GET /projects, read through the leader (linearizable). Retries a 503:
/// the leader confirms its leadership with a heartbeat round before it
/// answers, and on a loaded runner that round can time out (100 ms here),
/// so the read answers `cluster_unavailable` and asks for a retry.
async fn project_names(cp: &Cp) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (s, v) = loop {
        let (s, v) = call(cp, "GET", "/projects", None, &[]).await;
        if s == StatusCode::SERVICE_UNAVAILABLE && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        break (s, v);
    };
    assert_eq!(s, StatusCode::OK, "{v}");
    v["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn three_control_planes_survive_losing_the_leader() {
    let _one = serial().await;
    let cps = form(3).await;

    for (i, cp) in cps.iter().enumerate() {
        let m = cluster(cp)
            .node
            .as_ref()
            .unwrap()
            .raft
            .metrics()
            .borrow_watched()
            .clone();
        eprintln!(
            "cp{} snapshot={:?} purged={:?} applied={:?} last_log={:?}",
            i + 1,
            m.snapshot,
            m.purged,
            m.last_applied,
            m.last_log_index
        );
    }
    // The group has three voters and one leader everyone agrees on.
    let status = manage::status_of(&cluster(&cps[0]));
    assert_eq!(
        status["raft"]["voters"].as_array().unwrap().len(),
        3,
        "{status}"
    );
    let leader = leader_index(&cps, &[0, 1, 2]).await;
    let follower = (0..3).find(|i| *i != leader).unwrap();
    assert!(!cluster(&cps[follower]).is_leader());

    // A write through a follower is forwarded; a read through the other
    // follower sees it (linearizable).
    let (s, v) = call(
        &cps[follower],
        "POST",
        "/projects",
        Some(json!({ "name": "alpha" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let other = (0..3).find(|i| *i != leader && *i != follower).unwrap();
    assert!(
        project_names(&cps[other])
            .await
            .contains(&"alpha".to_string())
    );
    assert!(
        project_names(&cps[leader])
            .await
            .contains(&"alpha".to_string())
    );

    // Kill the leader: the other two elect one and writes continue.
    cluster(&cps[leader]).stop().await;
    let rest: Vec<usize> = (0..3).filter(|i| *i != leader).collect();
    let new_leader = leader_index(&cps, &rest).await;
    assert_ne!(new_leader, leader);
    let via = rest.iter().copied().find(|i| *i != new_leader).unwrap();
    let (s, v) = create_project(&cps[via], "beta").await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    for &i in &rest {
        let names = project_names(&cps[i]).await;
        assert!(
            names.contains(&"alpha".to_string()) && names.contains(&"beta".to_string()),
            "{i}: {names:?}"
        );
    }
    for (i, cp) in cps.iter().enumerate() {
        let d = cp.manager.database().dump().unwrap();
        let dp = d
            .iter()
            .flat_map(|(_, r)| r.iter())
            .find(|(k, _)| k == "default_project")
            .map(|(_, v)| String::from_utf8_lossy(v).into_owned());
        eprintln!(
            "cp{} default_project={:?} leader={} applied={}",
            i + 1,
            dp,
            i == leader,
            cp.manager.database().revision()
        );
    }
    let (a, b) = (
        cps[rest[0]].manager.database().dump().unwrap(),
        cps[rest[1]].manager.database().dump().unwrap(),
    );
    if a != b {
        for ((ta, ra), (tb, rb)) in a.iter().zip(b.iter()) {
            for (k, v) in ra {
                if rb.iter().find(|(k2, _)| k2 == k).map(|(_, v2)| v2) != Some(v) {
                    eprintln!(
                        "DIFF in {ta:?} {tb:?}: {k} {:?}",
                        String::from_utf8_lossy(v)
                    );
                }
            }
        }
        panic!("the replicas differ");
    }
}

/// A write that waits for its change takes as long as it asks through a
/// follower too: a 15 s stop forwarded to the leader is answered, not cut
/// off at the follower's usual 10 s as if the leader had gone (a 503
/// `leader_changed` that made a client stop the VM again).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_forwarded_wait_outlasts_the_usual_forward_timeout() {
    let _one = serial().await;
    let cps = form(2).await;
    let lead = leader_index(&cps, &[0, 1]).await;
    let (leader, follower) = (&cps[lead], &cps[1 - lead]);
    // No controllers run here, so the VM never reaches what is asked and a
    // wait runs its whole length.
    let node = follower.manager.local_node_id();
    let (s, vm) = call(
        leader,
        "POST",
        "/vms",
        Some(vm_body("slow-stop", &node)),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    let (s, v) = call(leader, "POST", &format!("/vms/{id}/start"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");

    let began = std::time::Instant::now();
    let (s, v) = call(
        follower,
        "POST",
        &format!("/vms/{id}/stop?wait=15"),
        Some(json!({})),
        &[],
    )
    .await;
    let took = began.elapsed();
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert!(took >= Duration::from_secs(14), "answered after {took:?}");
}

/// Leadership moves to another voter on request (spec/14-clustering.md
/// D38): to the one named, with writes running that all land; then, asked
/// through a follower with none named, to another. Afterwards the old leader
/// can get a rejoin token, which it couldn't while it led (#652).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn leadership_moves_to_another_voter_on_request() {
    let _one = serial().await;
    let cps = form(3).await;
    let id = |i: usize| cluster(&cps[i]).identity.node_id.clone();
    let name = |i: usize| cluster(&cps[i]).identity.name.clone();
    let leader = leader_index(&cps, &[0, 1, 2]).await;
    let target = (0..3).find(|i| *i != leader).unwrap();
    let writer = (0..3).find(|i| *i != leader && *i != target).unwrap();

    // Refused: the leader itself, and a node that isn't one.
    for (node, why) in [
        (id(leader), "already leads"),
        ("nope".into(), "no node nope"),
    ] {
        let (s, v) = call(
            &cps[leader],
            "POST",
            "/cluster/transfer-leader",
            Some(json!({ "node": node })),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT, "{v}");
        assert!(v.to_string().contains(why), "{v}");
    }

    let writes = async {
        let mut made = Vec::new();
        for i in 0..6 {
            let p = format!("during-{i}");
            let (s, v) = create_project(&cps[writer], &p).await;
            assert_eq!(s, StatusCode::CREATED, "{p}: {v}");
            made.push(p);
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        made
    };
    let moved = call(
        &cps[leader],
        "POST",
        "/cluster/transfer-leader",
        Some(json!({ "node": id(target) })),
        &[],
    );
    let (made, (s, v)) = tokio::join!(writes, moved);
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["to"], json!(name(target)), "{v}");
    assert_eq!(v["from"], json!(name(leader)), "{v}");
    assert!(cluster(&cps[target]).is_leader());
    for (i, cp) in cps.iter().enumerate() {
        let names = project_names(cp).await;
        for p in &made {
            assert!(names.contains(p), "{i} lacks {p}: {names:?}");
        }
    }

    // #652: the old leader can rejoin now. The token is issued by the new
    // leader, wherever it is asked.
    let (s, t) = call(
        &cps[leader],
        "POST",
        &format!("/nodes/{}/rejoin-token", name(leader)),
        Some(json!({ "raft_intact": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{t}");

    // None named, through a follower: forwarded to the leader, which hands
    // over to the other voter.
    let (s, v) = call(
        &cps[writer],
        "POST",
        "/cluster/transfer-leader",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["from"], json!(name(target)), "{v}");
    assert_ne!(v["to"], json!(name(target)), "{v}");
    let now = leader_index(&cps, &[0, 1, 2]).await;
    assert_ne!(now, target);
    assert_eq!(v["to"], json!(name(now)), "{v}");
}

/// Servers heartbeat the leader like any node (spec/14-clustering.md §7.2):
/// past the grace, the followers are still Ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn servers_stay_ready_past_the_grace() {
    let _one = serial().await;
    let cps = form(3).await;
    let lead = leader_index(&cps, &[0, 1, 2]).await;
    // The grace and two liveness rounds.
    let grace = test_config().cluster.node_grace_secs;
    tokio::time::sleep(Duration::from_secs(grace + 4)).await;
    let (s, v) = call(&cps[lead], "GET", "/nodes", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let nodes = nodes_of(&v);
    assert_eq!(nodes.len(), 3, "{v}");
    assert!(nodes.iter().all(|n| n["status"]["ready"] == READY), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn rpc_reads_are_answered_by_the_server_that_takes_them() {
    let _one = serial().await;
    let cps = form(2).await;
    let leader = leader_index(&cps, &[0, 1]).await;
    let follower = 1 - leader;
    // Every RPC is a POST: the operation's kind (READ), not the method,
    // keeps it on the follower (spec/18-grpc.md G-D6). Forwarded, it would
    // report the leader's node id.
    let (s, v) = call(
        &cps[follower],
        "POST",
        "/glidex.system.v1.SystemService/GetServerInfo",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["node_id"],
        cluster(&cps[follower]).identity.node_id.as_str(),
        "{v}"
    );
    assert_eq!(
        v["cluster_id"],
        cluster(&cps[leader]).identity.cluster_id.as_str(),
        "{v}"
    );
    // Health is always this server's own.
    let (s, _) = call(
        &cps[follower],
        "POST",
        "/grpc.health.v1.Health/Check",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

/// Every server ends up with the cluster's secrets key, so any of them can
/// open the connector secrets in the replicated store (spec/19-tenancy.md §13).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_new_server_receives_the_secrets_key() {
    let _one = serial().await;
    let cps = form_with(2, || with_secrets(new_cp())).await;
    let secrets = |i: usize| cps[i].secrets.as_ref().unwrap();
    let first = secrets(0).connectors.kek_id();
    wait_for(
        "the second server holds the first one's secrets key",
        || {
            let ok = secrets(1).connectors.kek_id() == first;
            async move { ok }
        },
    )
    .await;
    // The key file on disk is the cluster's too.
    let disk = std::fs::read(cps[1]._dir.path().join("secrets.kek")).unwrap();
    assert_eq!(disk, *secrets(0).connectors.kek_bytes());
}

/// The browser's account list (`/auth/accounts…`) and passkey ceremonies
/// work through a follower's UI as on the leader's: the forward carries
/// the `Origin` they require and the cookies they read (a load balancer
/// sends browsers to any server).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn account_changes_through_a_follower_reach_the_leader_with_their_cookies() {
    let _one = serial().await;
    let cps = form(2).await;
    let leader = leader_index(&cps, &[0, 1]).await;
    let follower = 1 - leader;
    let browser = [
        ("origin", "https://glidex.test"),
        ("x-forwarded-host", "glidex.test"),
        ("x-forwarded-proto", "https"),
        ("cookie", "gx_accounts=d:acme"),
    ];
    let add = |cp: &Cp| {
        let router = ui_router(cp, None);
        async move { via_ui_with(&router, "POST", "/auth/accounts/add", &browser, None).await }
    };
    let (s, _, on_leader) = add(&cps[leader]).await;
    assert_eq!(s, StatusCode::OK, "{on_leader}");
    assert_eq!(
        on_leader["accounts"].as_array().map(Vec::len),
        Some(1),
        "{on_leader}"
    );
    // An election right after forming can answer 503 for a moment.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (s, headers, via_follower) = loop {
        let r = add(&cps[follower]).await;
        if r.0 == StatusCode::SERVICE_UNAVAILABLE && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        break r;
    };
    assert_eq!(s, StatusCode::OK, "{via_follower}");
    assert_eq!(via_follower, on_leader);
    assert!(
        headers
            .get_all("set-cookie")
            .iter()
            .any(|c| c.to_str().unwrap().starts_with("gx_accounts=")),
        "{headers:?}"
    );

    // A passkey ceremony needs the page's origin too: its challenge names it.
    let router = ui_router(&cps[follower], None);
    let (s, headers, options) = via_ui_with(
        &router,
        "POST",
        "/auth/passkeys/login/start",
        &browser,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{options}");
    assert_eq!(options["publicKey"]["rpId"], "glidex.test", "{options}");
    assert!(headers.get("set-cookie").is_some(), "{headers:?}");
}

/// A console ticket is the leader's: another server redeems it there,
/// once, and only for the principal and VM it was issued for
/// (spec/11-security.md decision 21). Behind a load balancer the ticket
/// and the WebSocket may reach different servers.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn console_tickets_are_the_leaders_and_redeemed_once_from_any_server() {
    let _one = serial().await;
    let cps = form(2).await;
    let leader = leader_index(&cps, &[0, 1]).await;
    let follower = 1 - leader;
    let auths: Vec<_> = cps
        .iter()
        .map(|cp| {
            let auth = glidex_control_plane::auth::AuthService::disabled_with(
                cp.manager.database(),
                Config::default(),
            )
            .unwrap();
            cp.manager
                .set_api_app(Arc::new(glidex_control_plane::api::App {
                    manager: cp.manager.clone(),
                    auth: auth.clone(),
                }));
            auth
        })
        .collect();
    let p = glidex_control_plane::auth::Principal::system();
    let other = glidex_control_plane::authz::Ent::User("someone-else".into());
    let redeem = |who: &glidex_control_plane::authz::Ent, vm: &str, t: &str| {
        let c = cluster(&cps[follower]);
        let (who, vm, t) = (who.clone(), vm.to_string(), t.to_string());
        async move { c.redeem_console_ticket(&who, &vm, &t).await.unwrap() }
    };

    let t = auths[leader].issue_ticket(&p, "vm-1");
    assert!(!redeem(&other, "vm-1", &t).await, "another principal's");
    let t = auths[leader].issue_ticket(&p, "vm-1");
    assert!(!redeem(&p.cedar(), "vm-2", &t).await, "another VM's");
    let t = auths[leader].issue_ticket(&p, "vm-1");
    assert!(redeem(&p.cedar(), "vm-1", &t).await);
    assert!(!redeem(&p.cedar(), "vm-1", &t).await, "used once");
    // A ticket the follower kept itself isn't the leader's.
    let t = auths[follower].issue_ticket(&p, "vm-1");
    assert!(!redeem(&p.cedar(), "vm-1", &t).await);
}

/// A gRPC write sent to a follower is forwarded to the leader, and the
/// leader's status comes back in the HTTP/2 trailers (spec/18-grpc.md §8).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn rpc_writes_on_a_follower_reach_the_leader_with_their_trailers() {
    use buffa::Message;
    use glidex_api::proto::glidex::tenancy::v1::{CreateTenantRequest, CreateTenantResponse};
    let _one = serial().await;
    let cps = form(2).await;
    let leader = leader_index(&cps, &[0, 1]).await;
    let follower = 1 - leader;
    let grpc = |cp: &Cp, slug: &str| {
        let msg = CreateTenantRequest {
            slug: slug.into(),
            ..Default::default()
        }
        .encode_to_vec();
        let mut body = vec![0u8];
        body.extend_from_slice(&(msg.len() as u32).to_be_bytes());
        body.extend_from_slice(&msg);
        let req = Request::post("/glidex.tenancy.v1.TenantService/CreateTenant")
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(Body::from(body))
            .unwrap();
        cp.router.clone().oneshot(req)
    };
    // A write right after an election can answer 503 while the new leader
    // settles (as create_project knows); retry those. A 503 after the
    // write was applied makes the retry a duplicate (ABORTED, 10).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut retried = false;
    let (headers, collected) = loop {
        let resp = grpc(&cps[follower], "acme").await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let collected = resp.into_body().collect().await.unwrap();
        if status == StatusCode::SERVICE_UNAVAILABLE && tokio::time::Instant::now() < deadline {
            retried = true;
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&collected.to_bytes())
        );
        break (headers, collected);
    };
    let trailers = collected
        .trailers()
        .cloned()
        .expect("gRPC trailers came back through the forward");
    let grpc_status = trailers
        .get("grpc-status")
        .map(|v| v.to_str().unwrap().to_string());
    let id = if grpc_status.as_deref() == Some("10") && retried {
        let (s, v) = call(&cps[leader], "GET", "/tenants/acme", None, &[]).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["tenant"]["id"].as_str().unwrap().to_string()
    } else {
        assert_eq!(
            grpc_status.as_deref(),
            Some("0"),
            "headers {headers:?} trailers {trailers:?}"
        );
        let b = collected.to_bytes();
        let created = CreateTenantResponse::decode_from_slice(&b[5..]).unwrap();
        created.tenant.as_option().unwrap().id.clone()
    };
    // Written once, through Raft: both servers have it.
    for cp in &cps {
        let (s, v) = call(cp, "GET", &format!("/tenants/{id}"), None, &[]).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["tenant"]["slug"], "acme");
    }
    // An error is forwarded the same way: a duplicate is ABORTED (10).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let resp = loop {
        let resp = grpc(&cps[follower], "acme").await.unwrap();
        if resp.status() == StatusCode::SERVICE_UNAVAILABLE
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        break resp;
    };
    let headers = resp.headers().clone();
    let collected = resp.into_body().collect().await.unwrap();
    let status = collected
        .trailers()
        .and_then(|t| t.get("grpc-status").cloned())
        .or_else(|| headers.get("grpc-status").cloned());
    assert_eq!(status.as_ref().map(|v| v.to_str().unwrap()), Some("10"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn reads_without_a_quorum_fail_unless_stale_is_asked_for() {
    let _one = serial().await;
    let cps = form(3).await;
    let leader = leader_index(&cps, &[0, 1, 2]).await;
    let (s, _) = call(
        &cps[leader],
        "POST",
        "/projects",
        Some(json!({ "name": "kept" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let rest: Vec<usize> = (0..3).filter(|i| *i != leader).collect();
    // Wait for both followers to have it, then take both servers down.
    for &i in &rest {
        assert!(project_names(&cps[i]).await.contains(&"kept".to_string()));
    }
    let survivor = rest[0];
    cluster(&cps[leader]).stop().await;
    cluster(&cps[rest[1]]).stop().await;
    // One server of three: no quorum.
    let (s, v) = call(&cps[survivor], "GET", "/projects", None, &[]).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"], "cluster_unavailable");
    // A stale read is allowed and says which revision it saw.
    let resp = cps[survivor]
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects")
                .header("x-glidex-consistency", "local")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().contains_key("x-glidex-revision"));
    let (s, v) = call(
        &cps[survivor],
        "POST",
        "/projects",
        Some(json!({ "name": "nope" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_join_needs_the_right_token_and_the_pinned_ca() {
    let _one = serial().await;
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
    let c = cluster(&first);
    let good = manage::join_token(&c, NodeRole::Server, 600, false, "test")
        .await
        .unwrap();

    // A token for another CA's hash is refused before anything is sent.
    let evil = format!("{}.{}", &good[..good.rfind('.').unwrap()], "0".repeat(64));
    let cp = new_cp();
    let err = manage::join(
        &cp.manager,
        &cfg,
        JoinOptions {
            server: first.addr,
            token: evil,
            role: NodeRole::Server,
            advertise: Some(cp.addr),
            tunnel_ip: None,
            name: Some("cp2".into()),
            listen: Some(cp.addr),
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("not the one the token names"), "{err}");

    // An agent token can't bring in a server.
    let agent = manage::join_token(&c, NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    let err = manage::join(
        &cp.manager,
        &cfg,
        JoinOptions {
            server: first.addr,
            token: agent,
            role: NodeRole::Server,
            advertise: Some(cp.addr),
            tunnel_ip: None,
            name: Some("cp2".into()),
            listen: Some(cp.addr),
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("token is for"), "{err}");

    // The good token works once.
    manage::join(
        &cp.manager,
        &cfg,
        JoinOptions {
            server: first.addr,
            token: good.clone(),
            role: NodeRole::Server,
            advertise: Some(cp.addr),
            tunnel_ip: None,
            name: Some("cp2".into()),
            listen: Some(cp.addr),
        },
    )
    .await
    .unwrap();
    let again = new_cp();
    let err = manage::join(
        &again.manager,
        &cfg,
        JoinOptions {
            server: first.addr,
            token: good,
            role: NodeRole::Server,
            advertise: Some(again.addr),
            tunnel_ip: None,
            name: Some("cp3".into()),
            listen: Some(again.addr),
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("already used"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_new_cluster_starts_from_a_snapshot() {
    let _one = serial().await;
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
    let (s, _) = call(
        &first,
        "POST",
        "/projects",
        Some(json!({ "name": "survivor" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let old = first.manager.db_path().to_path_buf();
    let snap = old.with_extension("snap");
    manage::export_snapshot(&first.manager.database(), &snap).unwrap();
    cluster(&first).stop().await;

    // Recover on a fresh disk: the identity and certificates are copied, the
    // database is rebuilt from the snapshot.
    let fresh = tempfile::tempdir().unwrap();
    let db_path = fresh.path().join("glidex.db");
    let src = old.parent().unwrap().join("cluster");
    let dst = fresh.path().join("cluster");
    std::fs::create_dir_all(&dst).unwrap();
    for f in ["identity.json", "node.crt", "node.key", "ca.crt", "ca.key"] {
        std::fs::copy(src.join(f), dst.join(f)).unwrap();
    }
    manage::force_new_cluster(&db_path, Some(&snap), &cfg.cluster)
        .await
        .unwrap();
    // Not the default :8842: the machine running the tests may be a cluster node itself.
    let mut cfg = cfg.clone();
    cfg.cluster.listen = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let netd = common::no_netd(&db_path);
    let manager = VmManager::open(db_path, netd, &cfg).await.unwrap();
    let router = create_router(manager.clone());
    manager.set_api_router(router.clone());
    let cp = Cp {
        manager,
        router,
        addr: "127.0.0.1:1".parse().unwrap(),
        secrets: None,
        _dir: fresh,
    };
    let c = cluster(&cp);
    c.wait_for_leader(Duration::from_secs(20)).await.unwrap();
    assert!(project_names(&cp).await.contains(&"survivor".to_string()));
    let (s, v) = create_project(&cp, "after").await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
}

fn vm_body(name: &str, node: &str) -> Value {
    json!({ "name": name, "vcpu_count": 1, "mem_size_mib": 256, "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
            "firmware_path": "/path/to/CLOUDHV.fd", "rootfs_path": "/path/to/disk.raw", "node": node })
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

/// A migration target's write of the VM's `status.migration`, as the
/// target's controller makes it: the source's own writes of the VM go on
/// during a migration, so a write from a replica that hasn't caught up with
/// one is refused as a conflict, and made again on a later round.
async fn target_writes(
    target: &VmManager,
    id: &str,
    what: &str,
    f: impl Fn(&mut glidex_control_plane::models::Migration),
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match target.write_migration(id, &f).await {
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

/// Waits out a new disk's create: the disk controller makes it after
/// `POST /disks` returns, and until then a VM that claims it is refused
/// as busy.
async fn disk_created(cp: &Cp, id: &str) {
    wait_for(&format!("disk {id}'s create"), || async {
        let (_, v) = call(cp, "GET", &format!("/disks/{id}"), None, &[]).await;
        v["disk"].is_object() && v["disk"]["busy_op"].is_null()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_vm_placed_on_an_agent_is_that_agents_and_its_status_comes_back() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();

    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
            listen: Some(agent.addr),
        },
    )
    .await
    .unwrap();
    let link = agent
        .manager
        .node_link()
        .expect("an agent has a link")
        .clone();
    assert!(link.wait_ready(Duration::from_secs(20)).await);
    agent.manager.initialize().await.unwrap();
    agent.manager.start_controllers();

    // The agent is a node of the cluster, and answers heartbeats.
    let (s, nodes) = call(&server, "GET", "/nodes", None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        nodes_of(&nodes)
            .iter()
            .any(|n| n["spec"]["name"] == "agent1" && n["spec"]["role"] == "NODE_ROLE_AGENT"),
        "{nodes}"
    );

    // A VM pinned to the agent shows up in its cache and is its own.
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_body("on-agent", "agent1")),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let vm = vm_of(&vm).clone();
    let id = vm["id"].as_str().unwrap().to_string();
    let agent_node = agent.manager.local_node_id();
    assert_eq!(vm["node"], agent_node.as_str(), "{vm}");
    wait_for("the VM in the agent's cache", || async {
        agent.manager.list_vms().await.iter().any(|v| v.id == id)
    })
    .await;
    // ... but not in the server's own work: the server's controller leaves it alone.
    assert!(!server.manager.list_vms().await.is_empty());

    // The agent's controller reconciles it and its status reaches the server.
    wait_for("the controller's status on the server", || async {
        let (_, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
        num(&vm_of(&v)["observed_generation"]) >= 1
    })
    .await;

    // A node may write its VMs' status, and nothing else: the server refuses
    // a spec change from the agent's identity.
    let c = cluster(&agent);
    let mut spec_change = agent
        .manager
        .list_vms()
        .await
        .into_iter()
        .find(|v| v.id == id)
        .unwrap();
    spec_change.spec.power = glidex_control_plane::models::PowerState::Running;
    let ws = {
        let rec = serde_json::to_vec(&spec_change).unwrap();
        glidex_control_plane::store::WriteSet {
            format: 1,
            origin: glidex_control_plane::store::Origin::Controller,
            ops: vec![glidex_control_plane::store::Op::Put {
                table: glidex_control_plane::store::TableId::Vms,
                key: id.as_bytes().to_vec(),
                value: rec,
            }],
        }
    };
    let r = c
        .client
        .request(
            &server.addr.to_string(),
            hyper::Method::POST,
            "/cluster/v1/status-write",
            &[("content-type", "application/json".into())],
            serde_json::to_vec(&ws).unwrap().into(),
        )
        .await
        .unwrap();
    assert_eq!(
        r.status,
        StatusCode::CONFLICT,
        "{}",
        String::from_utf8_lossy(&r.body)
    );

    // Partitioned from every server, the agent keeps working from its cache
    // and queues what it writes; when the servers are back, the queue drains.
    link.set_partitioned(true);
    let before = {
        let (_, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
        num(&vm_of(&v)["resource_version"])
    };
    agent.manager.__touch_status_for_tests(&id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (_, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
    assert_eq!(
        num(&vm_of(&v)["resource_version"]),
        before,
        "the server saw a write the agent could not send"
    );
    let local = agent
        .manager
        .list_vms()
        .await
        .into_iter()
        .find(|v| v.id == id)
        .unwrap();
    assert_eq!(
        local.status.launch_failures, 1,
        "the agent's cache didn't take its own write"
    );
    link.set_partitioned(false);
    wait_for("the queued write to reach the server", || async {
        let (_, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
        num(&vm_of(&v)["resource_version"]) > before
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_silent_node_is_unreachable_not_gone() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
            listen: Some(agent.addr),
        },
    )
    .await
    .unwrap();
    let link = agent.manager.node_link().unwrap().clone();
    assert!(link.wait_ready(Duration::from_secs(20)).await);
    agent.manager.initialize().await.unwrap();
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_body("quiet", "agent1")),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();

    let ready = |nodes: &Value| {
        nodes_of(nodes)
            .iter()
            .find(|n| n["spec"]["name"] == "agent1")
            .map(|n| n["status"]["ready"].as_str().unwrap().to_string())
    };
    wait_for("the agent to be Ready", || async {
        ready(&call(&server, "GET", "/nodes", None, &[]).await.1).as_deref() == Some(READY)
    })
    .await;

    link.set_partitioned(true);
    wait_for("the agent to be Unknown", || async {
        ready(&call(&server, "GET", "/nodes", None, &[]).await.1).as_deref()
            == Some("CONDITION_STATUS_UNKNOWN")
    })
    .await;
    // Its VMs say so, and nothing was stopped or moved.
    let (_, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
    let v = vm_of(&v).clone();
    assert!(
        v["conditions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["kind"] == "Ready" && c["reason"] == "NodeUnreachable"),
        "{v}"
    );
    assert_eq!(v["node"], agent.manager.local_node_id().as_str());

    link.set_partitioned(false);
    wait_for("the agent to be Ready again", || async {
        ready(&call(&server, "GET", "/nodes", None, &[]).await.1).as_deref() == Some(READY)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_server_relays_the_console_log_of_a_vm_on_an_agent() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_body("chatty", "agent1")),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    // The server answers at once; the agent serves the relay from its own
    // copy, which follows a moment later.
    wait_for("the agent's copy of the VM, placed", || async {
        agent
            .manager
            .get_vm(&id)
            .await
            .is_ok_and(|v| v.status.placement.is_some())
    })
    .await;

    // The log lives on the agent's disk (here, the same machine).
    let paths = glidex_control_plane::paths::vm_paths(&id);
    std::fs::create_dir_all(&paths.dir).unwrap();
    std::fs::write(&paths.log, b"booting...\nlogin: ").unwrap();
    let resp = server
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/vms/{id}/console/log"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"booting...\nlogin: ");

    // The live console is a raw stream through the node API.
    let listener = tokio::net::UnixListener::bind(&paths.console_socket).unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    let mut stream = cluster(&server)
        .client
        .upgrade(
            &agent.addr.to_string(),
            &format!("/cluster/v1/vms/{id}/console"),
        )
        .await
        .unwrap();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream.write_all(b"ls\n").await.unwrap();
    let mut buf = [0u8; 3];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"ls\n");
    // Another VM's console isn't served by this node.
    assert!(
        cluster(&server)
            .client
            .upgrade(&agent.addr.to_string(), "/cluster/v1/vms/nope/console")
            .await
            .is_err()
    );

    // `VmService.Console` on the server reaches it through the agent too
    // (a Connect bidi stream; the frames go in as the body streams).
    let frame = |v: serde_json::Value| {
        let msg = v.to_string();
        let mut f = vec![0u8];
        f.extend_from_slice(&(msg.len() as u32).to_be_bytes());
        f.extend_from_slice(msg.as_bytes());
        bytes::Bytes::from(f)
    };
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(4);
    tx.send(Ok(frame(json!({"open": {"id": id}}))))
        .await
        .unwrap();
    // "ls\n", base64 (proto JSON bytes).
    tx.send(Ok(frame(json!({"input": "bHMK"})))).await.unwrap();
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let resp = server
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/glidex.vm.v1.VmService/Console")
                .header("content-type", "application/connect+json")
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let mut got = Vec::new();
    use base64::Engine;
    while !got.ends_with(b"ls\n") {
        let f = tokio::time::timeout(Duration::from_secs(10), body.frame())
            .await
            .expect("console output within 10 s")
            .expect("the stream is open")
            .unwrap();
        let Ok(data) = f.into_data() else { continue };
        let mut at = 0;
        while at + 5 <= data.len() {
            let len = u32::from_be_bytes([data[at + 1], data[at + 2], data[at + 3], data[at + 4]])
                as usize;
            let m: serde_json::Value = serde_json::from_slice(&data[at + 5..at + 5 + len]).unwrap();
            if let Some(o) = m["output"].as_str() {
                got.extend(base64::engine::general_purpose::STANDARD.decode(o).unwrap());
            }
            at += 5 + len;
        }
    }
    drop(tx);
    std::fs::remove_dir_all(&paths.dir).unwrap();
}

/// A server relays a VM's live stats from its node, with the points only
/// the node has yet (spec/13-metering.md §9.4, D19).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_server_relays_live_stats_with_the_nodes_open_hour() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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
    // The node's meter, with its own ledger; no rounds, so no samples.
    let metering = glidex_control_plane::config::MeteringConfig {
        enabled: false,
        ..Default::default()
    };
    agent.manager.start_metering(&metering).unwrap();
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_body("metered", "agent1")),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    // The server answers at once; the agent serves the relay from its own
    // copy, which follows a moment later.
    wait_for("the agent's copy of the VM, placed", || async {
        agent
            .manager
            .get_vm(&id)
            .await
            .is_ok_and(|v| v.status.placement.is_some())
    })
    .await;

    let (s, stats) = call(&server, "GET", &format!("/vms/{id}/stats"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{stats}");
    assert!(
        stats["open_hour"].is_object(),
        "the node's open hour: {stats}"
    );
}

/// spec/14-clustering.md §9.2.1–3: copies on chosen nodes, letting one go, a
/// file a node already has adopted instead of copied, the rest reported and
/// deleted on request, and images of another architecture kept off nodes.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn image_copies_go_where_they_are_wanted_and_spare_files_are_used() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let mut cfg = test_config();
    cfg.reconcile.resync_secs = 2;
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    server.manager.start_controllers();
    let agent = new_cp();
    agent.manager.configure(&cfg);
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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
    agent.manager.start_controllers();
    let host_arch = glidex_control_plane::images::catalog::Arch::host()
        .unwrap()
        .as_str();
    let other_arch = if host_arch == "x86_64" {
        "aarch64"
    } else {
        "x86_64"
    };
    wait_until("the agent's arch", || async {
        node_json(&server, "agent1").await["status"]["features"]["arch"] == host_arch
    })
    .await;

    // Two images the server holds: one of this host's architecture, one of another.
    let put_image = |id: &str, arch: &str, data: &[u8]| {
        let sha = glidex_control_plane::cluster::pki::hex(&Sha256::digest(data));
        let img = json!({
            "id": id, "name": id, "kind": "disk", "source": { "kind": "url", "url": "http://example.invalid/x", "expected_sha256": sha },
            "status": { "state": "ready" }, "format": "qcow2", "virtual_size_bytes": 1048576, "file_size_bytes": data.len(), "sha256": sha,
            "arch": arch, "created_at": 1,
        });
        let path = server.manager.images().image_path(id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();
        server
            .manager
            .database()
            .write(
                Origin::Api,
                |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                    tx.open_table(TableId::Images.definition())?
                        .insert(id, img.to_string().as_bytes())?;
                    Ok(())
                },
            )
            .unwrap();
    };
    // The agent already has the first one's file, under another name (a
    // host that joined), and an unrelated file.
    let data = vec![3u8; 50_000];
    let agent_dir = agent
        .manager
        .images()
        .image_path("x")
        .parent()
        .unwrap()
        .to_path_buf();
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join("from-before.qcow2"), &data).unwrap();
    std::fs::write(agent_dir.join("stray.qcow2"), b"nothing the cluster has").unwrap();
    put_image("img-here", host_arch, &data);
    put_image("img-other", other_arch, b"another architecture");

    // Adopted, not copied: the file it had becomes its copy (§9.2.3).
    let here = agent.manager.images().image_path("img-here");
    wait_until("the agent to adopt its file", || async { here.exists() }).await;
    assert!(
        !agent_dir.join("from-before.qcow2").exists(),
        "renamed into place"
    );
    wait_until("both copies of img-here ready", || async {
        let c = server.manager.image_caches("img-here");
        c.len() == 2
            && c.iter().all(|(_, r)| {
                r.phase == glidex_control_plane::controller::image_cache::CachePhase::Ready
            })
    })
    .await;

    // A host that left and joined again: a tombstone has the same name, and
    // the live node is the one a name means.
    let store = glidex_control_plane::node::NodeStore::new(server.manager.database());
    let mut ghost = store
        .get(&cluster(&agent).identity.node_id)
        .unwrap()
        .unwrap();
    ghost.meta.id = "00000000-dead-4000-8000-000000000000".into();
    ghost.status.phase = glidex_control_plane::node::NodePhase::Removed;
    store.put(&ghost).unwrap();

    // Another architecture: not copied there, and not placed there (§9.2.1).
    let (s, e) = call(
        &server,
        "POST",
        "/images/img-other/copies",
        Some(json!({ "node": "agent1" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(e["message"].as_str().unwrap().contains(other_arch), "{e}");
    let (s, v) = call(
        &server,
        "POST",
        "/scheduler/preview",
        Some(json!({ "vcpu_count": 1, "mem_size_mib": 256, "image": "img-other" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["pick"].is_null(), "{v}");
    assert!(
        v["nodes"].as_array().unwrap().iter().all(|n| n["refused"]
            .as_str()
            .unwrap_or_default()
            .contains(&format!("the VM's image is {other_arch}"))),
        "{v}"
    );

    // The server lets its copy go; the last one can't (§9.2.2).
    let server_id = cluster(&server).identity.node_id.clone();
    let agent_id = cluster(&agent).identity.node_id.clone();
    let (s, e) = call(
        &server,
        "DELETE",
        &format!("/images/img-here/copies/{server_id}"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{e}");
    let server_file = server.manager.images().image_path("img-here");
    wait_until("the server's copy to go", || async {
        !server_file.exists() && server.manager.image_caches("img-here").len() == 1
    })
    .await;
    // Another node has the only copy: the image is ready, not missing, even
    // after a restart checked the server's own files.
    let mut img = server.manager.images().get_image("img-here").unwrap();
    img.status = glidex_control_plane::images::ImageStatus::Missing;
    server.manager.images().put_image(&img).unwrap();
    wait_until("the image ready again", || async {
        server
            .manager
            .images()
            .get_image("img-here")
            .unwrap()
            .status
            == glidex_control_plane::images::ImageStatus::Ready
    })
    .await;
    let (s, e) = call(
        &server,
        "DELETE",
        "/images/img-here/copies/agent1",
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(
        e["message"].as_str().unwrap().contains("last ready copy"),
        "{e}"
    );
    // And comes back when pinned again.
    let (s, v) = call(
        &server,
        "POST",
        "/images/img-here/copies",
        Some(json!({ "node": server_id })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    wait_until("the server's copy back", || async { server_file.exists() }).await;
    let (_, v) = call(&server, "GET", "/images/img-here", None, &[]).await;
    let copies = image_copies(&v);
    let pinned: Vec<&Value> = copies.iter().filter(|c| c["pinned"] == true).collect();
    assert_eq!(
        (pinned.len(), pinned[0]["node"].as_str()),
        (1, Some(server_id.as_str())),
        "{v}"
    );
    let _ = agent_id;

    // The rest is reported, and deleted when asked (§9.2.3). (Nodes report
    // every two minutes: report now.)
    let m = agent.manager.clone();
    tokio::task::spawn_blocking(move || m.report_self())
        .await
        .unwrap()
        .unwrap();
    wait_until("the stray file reported", || async {
        node_json(&server, "agent1").await["status"]["features"]["spare_image_files"]
            .as_array()
            .is_some_and(|f| f.iter().any(|f| f["name"] == "stray.qcow2"))
    })
    .await;
    let agent_node = node_json(&server, "agent1").await["meta"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (s, v) = call(
        &server,
        "POST",
        &format!("/nodes/{agent_node}/spare-image-files/delete"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    wait_until("the stray file gone", || async {
        !agent_dir.join("stray.qcow2").exists()
    })
    .await;
    assert!(here.exists(), "the adopted copy stays");

    // The agent leaves with its files and never drops its copy: the copy is
    // no longer counted, and deleting the image doesn't wait for it.
    let (_, v) = call(&server, "GET", "/images/img-here", None, &[]).await;
    assert!(
        image_copies(&v)
            .iter()
            .any(|c| c["node"] == agent_node.as_str()),
        "{v}"
    );
    cluster(&agent).stop().await;
    let store = glidex_control_plane::node::NodeStore::new(server.manager.database());
    let mut gone = store.get(&agent_node).unwrap().unwrap();
    gone.status.phase = glidex_control_plane::node::NodePhase::Departed;
    store.put(&gone).unwrap();
    let (_, v) = call(&server, "GET", "/images/img-here", None, &[]).await;
    assert!(
        !image_copies(&v)
            .iter()
            .any(|c| c["node"] == agent_node.as_str()),
        "a node that left has no copy: {v}"
    );
    let (s, v) = call(&server, "DELETE", "/images/img-here", None, &[]).await;
    assert!(s.is_success(), "{s} {v}");
    wait_until(
        "the image deleted though the agent left with a copy",
        || async {
            call(&server, "GET", "/images/img-here", None, &[]).await.0 == StatusCode::NOT_FOUND
        },
    )
    .await;
    assert!(server.manager.image_caches("img-here").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_node_copies_an_image_it_needs_from_a_holder_and_checks_it() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let mut cfg = test_config();
    cfg.reconcile.resync_secs = 5;
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    server.manager.start_controllers();
    let agent = new_cp();
    agent.manager.configure(&cfg);
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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
    agent.manager.start_controllers();

    // An image the server holds: record and file.
    let data = vec![7u8; 100_000];
    let sha = glidex_control_plane::cluster::pki::hex(&Sha256::digest(&data));
    let img_id = "img-1";
    let img = json!({
        "id": img_id, "name": "base", "kind": "disk", "source": { "kind": "url", "url": "http://example.invalid/x", "expected_sha256": sha },
        "status": { "state": "ready" }, "format": "qcow2", "virtual_size_bytes": 1048576, "file_size_bytes": data.len(), "sha256": sha,
        "arch": "x86_64", "created_at": 1,
    });
    let server_path = server.manager.images().image_path(img_id);
    std::fs::create_dir_all(server_path.parent().unwrap()).unwrap();
    std::fs::write(&server_path, &data).unwrap();
    let agent_id = agent.manager.local_node_id();
    let disk = json!({ "id": "d1", "name": "d1", "project": "", "format": "qcow2", "size_bytes": 0,
        "origin": { "kind": "image", "image_id": img_id, "mode": "linked" }, "created_at": 1, "phase": "pending", "node": agent_id });
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Images.definition())?
                    .insert(img_id, img.to_string().as_bytes())?;
                tx.open_table(TableId::Disks.definition())?
                    .insert("d1", disk.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();

    // The agent fetches it, verifies it, and says it has it.
    let agent_path = agent.manager.images().image_path(img_id);
    wait_for("the agent's copy", || async { agent_path.exists() }).await;
    assert_eq!(std::fs::read(&agent_path).unwrap(), data);
    wait_for("both copies recorded", || async {
        let c = server.manager.image_caches(img_id);
        c.len() == 2
            && c.iter().all(|(_, r)| {
                r.phase == glidex_control_plane::controller::image_cache::CachePhase::Ready
            })
    })
    .await;
    // The image says where its copies are (spec/16-clustering-ui.md §5.3).
    let (s, v) = call(&server, "GET", &format!("/images/{img_id}"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let copies = image_copies(&v);
    assert_eq!(copies.len(), 2, "{v}");
    assert!(
        copies
            .iter()
            .all(|c| c["state"] == "ready" && num(&c["bytes"]) == data.len() as u64),
        "{v}"
    );
    assert!(copies.iter().any(|c| c["node_name"] == "agent1"), "{v}");
}

/// A server that isn't the leader does a node's work too: its image
/// copies, disks and VM status are written through the leader, as an
/// agent's are (spec/14-clustering.md §8.3).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_follower_server_writes_its_status_through_the_leader() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let cps = form(2).await;
    for cp in &cps[1..] {
        cp.manager.initialize().await.unwrap();
    }
    for cp in &cps {
        cp.manager.start_controllers();
    }
    let lead = leader_index(&cps, &[0, 1]).await;
    let (leader, follower) = (&cps[lead], &cps[1 - lead]);

    let data = vec![5u8; 64 * 1024];
    let sha = glidex_control_plane::cluster::pki::hex(&Sha256::digest(&data));
    let img_id = "img-f";
    let img = json!({
        "id": img_id, "name": "base-f", "kind": "disk", "source": { "kind": "url", "url": "http://example.invalid/x", "expected_sha256": sha },
        "status": { "state": "ready" }, "format": "qcow2", "virtual_size_bytes": 1048576, "file_size_bytes": data.len(), "sha256": sha,
        "arch": "x86_64", "created_at": 1,
    });
    let path = leader.manager.images().image_path(img_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &data).unwrap();
    let disk = json!({ "id": "df", "name": "df", "project": "", "format": "qcow2", "size_bytes": 0,
        "origin": { "kind": "image", "image_id": img_id, "mode": "linked" }, "created_at": 1, "phase": "pending",
        "node": follower.manager.local_node_id() });
    leader
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Images.definition())?
                    .insert(img_id, img.to_string().as_bytes())?;
                tx.open_table(TableId::Disks.definition())?
                    .insert("df", disk.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();

    let copy = follower.manager.images().image_path(img_id);
    wait_for("the follower's copy", || async { copy.exists() }).await;
    let me = follower.manager.local_node_id();
    wait_for("the follower's copy recorded", || async {
        leader.manager.image_caches(img_id).iter().any(|(n, r)| {
            *n == me && r.phase == glidex_control_plane::controller::image_cache::CachePhase::Ready
        })
    })
    .await;
    // So are its disks (the image is no real qcow2, so making the disk
    // fails, but the follower's controller says so) and VMs.
    wait_for("the follower's disk controller's status", || async {
        leader
            .manager
            .images()
            .get_disk("df")
            .is_ok_and(|d| d.phase != glidex_control_plane::images::DiskPhase::Pending)
    })
    .await;
    // The scheduler needs the follower's capacity. Its node record brings
    // it, at start once its own record has reached it, then every two
    // minutes; ask now rather than wait.
    wait_for("the follower's capacity on the leader", || async {
        let _ = follower.manager.report_self();
        let (_, v) = call(leader, "GET", "/nodes", None, &[]).await;
        nodes_of(&v)
            .iter()
            .any(|n| n["meta"]["id"] == me.as_str() && num(&n["status"]["capacity"]["cpus"]) > 0)
    })
    .await;
    let (s, vm) = call(
        leader,
        "POST",
        "/vms",
        Some(vm_body("on-follower", &me)),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    wait_for("the follower's VM status on the leader", || async {
        let (_, v) = call(leader, "GET", &format!("/vms/{id}"), None, &[]).await;
        num(&vm_of(&v)["observed_generation"]) >= 1
    })
    .await;
}

/// `call` with a raw body and headers of its own (an upload's ranges).
async fn call_bytes(
    cp: &Cp,
    method: &str,
    uri: &str,
    body: Vec<u8>,
    headers: &[(&str, String)],
) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, v);
    }
    let resp = cp
        .router
        .clone()
        .oneshot(b.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// spec/36-image-service.md IM1 in a cluster: an upload is staged on the
/// server that led when it started; once another leads, the ranges, the
/// reads and the finish sent to the new leader are forwarded to the
/// staging node, where the image is checked and installed. Publishing it
/// through the new leader, which has no files, makes a cluster image whose
/// file the staging node links from the project image's, and the leader
/// waits for that link rather than call the image missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn an_upload_is_staged_on_its_server_and_published_by_a_link() {
    use glidex_control_plane::controller::image_cache::CachePhase;
    use glidex_control_plane::images::ImageStatus;
    use std::os::unix::fs::MetadataExt;
    if !glidex_control_plane::images::qemu_img::QEMU_IMG.available() {
        eprintln!("qemu-img not available: skipped");
        return;
    }
    let _one = serial().await;
    // Three servers: with two, the second isn't a voter to lead.
    let cps = form(3).await;
    for cp in &cps[1..] {
        cp.manager.initialize().await.unwrap();
    }
    for cp in &cps {
        cp.manager.start_controllers();
    }
    let lead = leader_index(&cps, &[0, 1, 2]).await;
    // `stager` leads when the upload starts; `leader` leads after.
    // `other` neither leads nor stages, as a server a browser talks to may.
    let (stager, leader) = (&cps[lead], &cps[(lead + 1) % 3]);
    let other = &cps[(lead + 2) % 3];
    let staging = stager.manager.local_node_id();

    let (s, v) = create_project(stager, "pa").await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let pa = v["project"]["id"]
        .as_str()
        .expect("a project id")
        .to_string();

    // A raw disk image of 2 MiB, started (through either server) on the
    // leader.
    let data: Vec<u8> = (0..2u32 << 20).map(|i| (i % 251) as u8).collect();
    let sha = {
        use sha2::Digest;
        glidex_control_plane::cluster::pki::hex(&sha2::Sha256::digest(&data))
    };
    let (s, v) = call(
        leader,
        "POST",
        &format!("/projects/{pa}/images/uploads"),
        Some(json!({ "name": "up", "size_bytes": data.len(), "sha256": sha })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["image"]["id"].as_str().unwrap().to_string();
    assert_eq!(v["image"]["upload"]["node"], staging.as_str(), "{v}");

    // The second half before leadership moves; the first after, through
    // the new leader, which forwards it and reads what came.
    let mib = 1usize << 20;
    let uri = format!("/images/uploads/{id}");
    let range = |from: usize, to: usize| {
        (
            data[from..to].to_vec(),
            [(
                "content-range",
                format!("bytes {}-{}/{}", from, to - 1, data.len()),
            )],
        )
    };
    let (body, hd) = range(mib, 2 * mib);
    let (s, v) = call_bytes(stager, "PUT", &uri, body, &hd).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    let to = cluster(leader).identity.node_id.clone();
    let (s, v) = call(
        stager,
        "POST",
        "/cluster/transfer-leader",
        Some(json!({ "node": to })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(cluster(leader).is_leader());

    for (cp, from, to) in [(leader, 0, mib / 2), (other, mib / 2, mib)] {
        let (body, hd) = range(from, to);
        let (s, v) = call_bytes(cp, "PUT", &uri, body, &hd).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    for cp in [leader, other] {
        let (s, v) = call(cp, "GET", &uri, None, &[]).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(num(&v["received_bytes"]), data.len() as u64, "{v}");
    }

    // Finished through the new leader: checked and installed where staged.
    let (s, v) = call(leader, "POST", &format!("{uri}/finish"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["status"]["state"], "IMAGE_STATE_READY", "{v}");
    let staged = stager.manager.images().image_path(&id);
    assert!(staged.exists(), "installed where it was staged");
    assert!(
        !leader.manager.images().image_path(&id).exists(),
        "nothing on the leader"
    );
    wait_for("the stager's copy recorded", || async {
        leader
            .manager
            .image_caches(&id)
            .iter()
            .any(|(n, r)| *n == staging && r.phase == CachePhase::Ready)
    })
    .await;

    // Published through the leader, which has no file: the stager links it.
    let (s, v) = call(
        leader,
        "POST",
        &format!("/images/{id}/publish"),
        Some(json!({ "name": "up-pub" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let pid = v["image"]["id"].as_str().unwrap().to_string();
    assert!(
        v["image"]["project"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "{v}"
    );
    let linked = stager.manager.images().image_path(&pid);
    wait_for("the stager's link", || async { linked.exists() }).await;
    let (a, b) = (
        std::fs::metadata(&staged).unwrap(),
        std::fs::metadata(&linked).unwrap(),
    );
    assert_eq!((a.dev(), a.ino()), (b.dev(), b.ino()), "a link, not a copy");
    wait_for("the published image's copy recorded", || async {
        leader
            .manager
            .image_caches(&pid)
            .iter()
            .any(|(n, r)| *n == staging && r.phase == CachePhase::Ready)
    })
    .await;
    assert_eq!(
        leader.manager.images().get_image(&pid).unwrap().status,
        ImageStatus::Ready,
        "the leader waited for the link"
    );
    // Found by name as a cluster image; the project image stays its own.
    let (s, v) = call(leader, "GET", "/images/up-pub", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = call(leader, "GET", &format!("/images/{id}"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["project"], pa.as_str(), "{v}");

    // The project image deleted: the published one keeps its file and copy.
    let (s, v) = call(leader, "DELETE", &format!("/images/{id}"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("the project image gone", || async {
        call(leader, "GET", &format!("/images/{id}"), None, &[])
            .await
            .0
            == StatusCode::NOT_FOUND
    })
    .await;
    assert!(!staged.exists(), "the project image's link went");
    assert_eq!(
        std::fs::metadata(&linked).unwrap().ino(),
        b.ino(),
        "the same file"
    );
    assert_eq!(
        leader.manager.images().get_image(&pid).unwrap().status,
        ImageStatus::Ready
    );
    assert!(
        leader
            .manager
            .image_caches(&pid)
            .iter()
            .any(|(n, r)| *n == staging && r.phase == CachePhase::Ready)
    );
}

/// A VM boots through its node's own copy of a firmware image, not the
/// path on the server that created it (each test node has its own image
/// directory), and waits for that copy (spec/24-storage.md §15).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_vm_boots_through_its_nodes_copy_of_the_firmware() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let (server, agent) = server_and_agent().await;

    // A firmware image only the server holds.
    let data = vec![9u8; 4096];
    let sha = glidex_control_plane::cluster::pki::hex(&Sha256::digest(&data));
    let fw_id = "fw-1";
    let img = json!({
        "id": fw_id, "name": "fw-ch", "kind": "firmware", "hypervisor": "cloudhypervisor",
        "source": { "kind": "firmware", "key": "test", "url": "http://example.invalid/fw", "version": "1" },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": data.len(), "file_size_bytes": data.len(),
        // The nodes' own arch: a node copies only firmware it can boot.
        "sha256": sha, "arch": std::env::consts::ARCH, "created_at": 1,
    });
    let server_path = server.manager.images().firmware_path(fw_id);
    std::fs::create_dir_all(server_path.parent().unwrap()).unwrap();
    std::fs::write(&server_path, &data).unwrap();
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Images.definition())?
                    .insert(fw_id, img.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    // The write reaches the server's cache asynchronously.
    wait_for("the firmware record on the server", || async {
        server.manager.images().get_image(fw_id).is_ok()
    })
    .await;

    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(json!({ "name": "fw-vm", "vcpu_count": 1, "mem_size_mib": 64, "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
                     "firmware": "fw-ch", "rootfs_path": "/path/to/disk.raw", "node": "agent1" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    let (s, v) = call(&server, "POST", &format!("/vms/{id}/start"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");

    // The agent copies the firmware it needs, then launches through it.
    let agent_path = agent.manager.images().firmware_path(fw_id);
    assert_ne!(agent_path, server_path);
    wait_for("the agent's firmware copy", || async {
        agent_path.exists()
    })
    .await;
    let launch = wait_for_launch_file(&agent, &id).await;
    let argv: Vec<String> = serde_json::from_value(launch["argv"].clone()).unwrap();
    let argv = argv.join(" ");
    assert!(
        argv.contains(agent_path.to_str().unwrap()),
        "launched without the agent's copy: {argv}"
    );
    assert!(
        !argv.contains(server_path.to_str().unwrap()),
        "launched through the server's path: {argv}"
    );
}

/// A VM whose firmware its node can't get yet waits with `ImageNotCached`
/// (spec/36-image-service.md §8), and launches by itself once it can: the
/// waiting VM queues the image, so the node fetches it again before its
/// failed fetch's 30 s retry, then queues the VM.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_vm_waits_for_its_firmware_with_image_not_cached() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let (server, agent) = server_and_agent().await;

    let data = vec![5u8; 4096];
    let sha = glidex_control_plane::cluster::pki::hex(&Sha256::digest(&data));
    let fw_id = "fw-late";
    let img = json!({
        "id": fw_id, "name": "fw-late", "kind": "firmware", "hypervisor": "cloudhypervisor",
        "source": { "kind": "firmware", "key": "test", "url": "http://example.invalid/fw", "version": "1" },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": data.len(), "file_size_bytes": data.len(),
        "sha256": sha, "arch": std::env::consts::ARCH, "created_at": 1,
    });
    let put = |img: &Value| {
        server
            .manager
            .database()
            .write(
                Origin::Api,
                |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                    tx.open_table(TableId::Images.definition())?
                        .insert(fw_id, img.to_string().as_bytes())?;
                    Ok(())
                },
            )
            .unwrap();
    };
    // The server holds other bytes than the record's digest: the agent's
    // fetch fails its check.
    let server_path = server.manager.images().firmware_path(fw_id);
    std::fs::create_dir_all(server_path.parent().unwrap()).unwrap();
    std::fs::write(&server_path, vec![6u8; 4096]).unwrap();
    put(&img);
    wait_for("the firmware record on the server", || async {
        server.manager.images().get_image(fw_id).is_ok()
    })
    .await;

    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(json!({ "name": "fw-late-vm", "vcpu_count": 1, "mem_size_mib": 64, "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
                     "firmware": "fw-late", "rootfs_path": "/path/to/disk.raw", "node": "agent1" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    let (s, v) = call(&server, "POST", &format!("/vms/{id}/start"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");

    wait_for("the VM waiting with ImageNotCached", || async {
        let (_, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
        vm_of(&v)["conditions"].as_array().is_some_and(|cs| {
            cs.iter()
                .any(|c| c["kind"] == "DisksReady" && c["reason"] == "ImageNotCached")
        })
    })
    .await;

    // The right bytes on the server: the agent fetches them and launches,
    // well inside the failed fetch's retry.
    std::fs::write(&server_path, &data).unwrap();
    let fixed = std::time::Instant::now();
    let agent_path = agent.manager.images().firmware_path(fw_id);
    let launch = wait_for_launch_file(&agent, &id).await;
    let argv: Vec<String> = serde_json::from_value(launch["argv"].clone()).unwrap();
    assert!(
        argv.join(" ").contains(agent_path.to_str().unwrap()),
        "launched without the agent's copy: {argv:?}"
    );
    assert!(
        fixed.elapsed() < Duration::from_secs(25),
        "launched {:?} after the fix",
        fixed.elapsed()
    );
}

/// A node copies a firmware image's variable-store template only if it
/// matches the digest the image records: a holder can't hand other nodes a
/// template of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_firmware_template_copy_is_checked_against_its_digest() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let (server, agent) = server_and_agent().await;
    let hex = |d: &[u8]| glidex_control_plane::cluster::pki::hex(&Sha256::digest(d));
    let agent_id = agent.manager.local_node_id();

    let code = vec![9u8; 4096];
    let vars = vec![7u8; 1024];
    // `good` holds the template it records; `bad` holds another one.
    for (id, held) in [("fw-good", vars.clone()), ("fw-bad", vec![6u8; 1024])] {
        let img = json!({
            "id": id, "name": id, "kind": "firmware", "hypervisor": "qemu",
            "source": { "kind": "firmware", "key": "test", "url": "http://example.invalid/fw", "version": "1" },
            "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": code.len(), "file_size_bytes": code.len(),
            "sha256": hex(&code), "vars_sha256": hex(&vars), "arch": "x86_64", "created_at": 1,
            "pinned": [agent_id],
        });
        let images = server.manager.images();
        std::fs::create_dir_all(images.firmware_path(id).parent().unwrap()).unwrap();
        std::fs::write(images.firmware_path(id), &code).unwrap();
        std::fs::write(images.firmware_vars_template(id), &held).unwrap();
        server
            .manager
            .database()
            .write(
                Origin::Api,
                |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                    tx.open_table(TableId::Images.definition())?
                        .insert(id, img.to_string().as_bytes())?;
                    Ok(())
                },
            )
            .unwrap();
    }

    let row = |id: &'static str| {
        let db = agent.manager.database();
        let agent_id = agent_id.clone();
        async move {
            let txn = db.begin_read().unwrap();
            txn.open_table(TableId::ImageCaches.definition())
                .ok()
                .and_then(|t| {
                    let v = t.get(format!("{id}/{agent_id}").as_str()).ok().flatten()?;
                    serde_json::from_slice::<Value>(v.value()).ok()
                })
                .unwrap_or(Value::Null)
        }
    };
    wait_for("the agent's copy of the matching template", || async {
        row("fw-good").await["phase"] == "Ready"
    })
    .await;
    assert_eq!(
        std::fs::read(agent.manager.images().firmware_vars_template("fw-good")).unwrap(),
        vars
    );
    // The row as it was when failed: a retry may rewrite it before a
    // second read (#512).
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let r = loop {
        let r = row("fw-bad").await;
        if r["phase"] == "Failed" {
            break r;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for the agent refusing the other template: {r}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        r["error"]
            .as_str()
            .is_some_and(|e| e.contains("does not match")),
        "{r}"
    );
    assert!(
        !agent
            .manager
            .images()
            .firmware_vars_template("fw-bad")
            .exists()
    );
    // Nor is there ever a half copy, through the retries that follow: the
    // code file goes in place only with its checked template.
    let until = std::time::Instant::now() + Duration::from_secs(6);
    while std::time::Instant::now() < until {
        assert_ne!(row("fw-bad").await["phase"], "Ready");
        assert!(!agent.manager.images().firmware_path("fw-bad").exists());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Joins another agent, `name`, to `server`'s cluster, without starting
/// its controllers: nothing acts on what is placed there.
async fn idle_agent(server: &Cp, name: &str) -> Cp {
    let mut cfg = test_config();
    cfg.reconcile.resync_secs = 5;
    let agent = new_cp();
    agent.manager.configure(&cfg);
    let token = manage::join_token(&cluster(server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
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

/// A server, running its controllers, alone in its cluster.
async fn lone_server() -> Cp {
    lone_server_with(|_| {}).await
}

/// [`lone_server`] with `tune` applied to its configuration.
async fn lone_server_with(tune: impl Fn(&mut Config)) -> Cp {
    let mut cfg = test_config();
    cfg.reconcile.resync_secs = 5;
    tune(&mut cfg);
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    server.manager.start_controllers();
    server
}

/// A server and an agent named `agent1`, both running their controllers.
async fn server_and_agent() -> (Cp, Cp) {
    server_and_agent_with(|_| {}).await
}

/// [`server_and_agent`] with `tune` applied to both configurations.
async fn server_and_agent_with(tune: impl Fn(&mut Config)) -> (Cp, Cp) {
    let server = lone_server_with(&tune).await;
    let mut cfg = test_config();
    cfg.reconcile.resync_secs = 5;
    tune(&mut cfg);
    let agent = new_cp();
    agent.manager.configure(&cfg);
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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
    agent.manager.start_controllers();
    (server, agent)
}

/// Shrinking or extending the root of a disk on another node is checked
/// there, not by reading a file the server doesn't have (spec/24-storage.md
/// §8.2).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn disk_edits_are_checked_on_the_disks_node() {
    use glidex_control_plane::store::{Origin, TableId};
    let _one = serial().await;
    let (server, agent) = server_and_agent().await;

    // A raw disk with no partition table, on the agent only.
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"].as_array().unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let size = 4 * 1024 * 1024u64;
    let disk = json!({ "id": "dr", "name": "dr", "project": project, "format": "raw", "size_bytes": size,
        "origin": { "kind": "blank" }, "created_at": 1, "phase": "ready", "node": agent.manager.local_node_id() });
    let record: glidex_control_plane::images::Disk = serde_json::from_value(disk.clone()).unwrap();
    let agent_path = agent.manager.images().disk_path(&record);
    std::fs::create_dir_all(agent_path.parent().unwrap()).unwrap();
    std::fs::File::create(&agent_path)
        .unwrap()
        .set_len(size)
        .unwrap();
    assert!(!server.manager.images().disk_path(&record).exists());
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Disks.definition())?
                    .insert("dr", disk.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    wait_for("the disk on the server and the agent", || async {
        server.manager.images().get_disk("dr").is_ok()
            && agent.manager.images().get_disk("dr").is_ok()
    })
    .await;

    // Accepted by the server; refused by the agent, which has the file.
    let (s, v) = call(
        &server,
        "POST",
        "/disks/dr/resize",
        Some(json!({ "size_bytes": size / 2 })),
        &[],
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("the agent's verdict on the shrink", || async {
        server
            .manager
            .images()
            .get_disk("dr")
            .is_ok_and(|d| d.conditions.iter().any(|c| c.reason == "ResizeInvalid"))
    })
    .await;
    let (s, v) = call(
        &server,
        "POST",
        "/disks/dr/extend-root",
        Some(json!({ "mode": "EXTEND_MODE_OFFLINE" })),
        &[],
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("the agent to take up the extend-root", || async {
        server
            .manager
            .images()
            .get_disk("dr")
            .is_ok_and(|d| d.applied_extend_root_seq == 1)
    })
    .await;
    assert_eq!(std::fs::metadata(&agent_path).unwrap().len(), size);
}

/// A node-local disk no VM has placed is bound to no node, so no node makes
/// it; deleting it is the leader's, and the record goes (10-images.md
/// §6.5). It used to stay `deleting` for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn an_unbound_disk_is_deleted_by_the_leader() {
    let _one = serial().await;
    let (server, _agent) = server_and_agent().await;
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let (s, v) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "unbound", "project": project, "size_gib": 1 })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["disk"]["id"].as_str().unwrap().to_string();
    let d = server.manager.images().get_disk(&id).unwrap();
    assert!(d.node.is_none(), "{d:?}");
    assert_eq!(d.phase, glidex_control_plane::images::DiskPhase::Pending);

    let (s, v) = call(&server, "DELETE", &format!("/disks/{id}"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("the unbound disk's record to go", || async {
        server.manager.images().get_disk(&id).is_err()
    })
    .await;
}

/// A datastore on some nodes, at each one's own path: each node says what
/// it finds there through the leader, and a VM whose disk is on it goes to
/// a node that reaches it (spec/24-storage.md S2, S14).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_disk_on_a_datastore_goes_where_the_datastore_is() {
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent().await;
    let agent_id = agent.manager.local_node_id();
    let agent_dir = root.join(format!("agent-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&agent_dir).unwrap();

    // On the agent only, at a path of its own (the default doesn't exist).
    let body = json!({ "name": "fast", "path": root.join("nowhere"), "nodes": ["agent1"],
                       "node_paths": { "agent1": agent_dir } });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let ds = loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
        // Until the leader has seen every server's feature level.
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break v["datastore"].clone();
    };
    assert_eq!(ds["nodes"], json!([agent_id]), "{ds}");
    wait_for("the agent's row", || async {
        let (_, v) = call(&server, "GET", "/datastores/fast", None, &[]).await;
        v["datastore"]["node_status"].as_array().is_some_and(|r| {
            r.iter()
                .any(|r| r["node"] == agent_id.as_str() && r["reachable"] == true)
        })
    })
    .await;
    let (_, v) = call(&server, "GET", "/datastores/fast", None, &[]).await;
    let rows = v["datastore"]["node_status"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "only the agent is on it: {v}");
    assert_eq!(rows[0]["path"], agent_dir.to_str().unwrap(), "{v}");

    // An unbound disk on it pulls its VM to the agent, where it is made.
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let (s, d) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "fd", "project": project, "size_gib": 1, "datastore": "fast" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    assert_eq!(d["disk"]["datastore"], ds["id"], "{d}");
    let mut vm = vm_unpinned("on-fast");
    vm["data_disks"] = json!(["fd"]);
    let (s, v) = call(&server, "POST", "/vms", Some(vm), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(vm_of(&v)["node"], agent_id.as_str(), "{v}");
    wait_for("the disk's file at the agent's path", || async {
        std::fs::read_dir(agent_dir.join("disks"))
            .map(|d| {
                d.flatten()
                    .any(|e| e.file_name().to_string_lossy().ends_with(".qcow2"))
            })
            .unwrap_or(false)
    })
    .await;
}

/// The images' home (spec/36-image-service.md I6): a shared-dir datastore
/// named by name, refused for a node-local one or one that doesn't exist;
/// the home datastore can't be deleted until the home is cleared.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn the_images_home_is_a_shared_datastore() {
    let _one = serial().await;
    let root = datastore_root();
    let server = lone_server().await;
    let made = |name: &str, shared: bool| {
        let dir = root.join(format!("{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&dir).unwrap();
        let mut body = json!({ "name": name, "path": dir });
        if shared {
            body["driver"] = json!("DATASTORE_DRIVER_SHARED_DIR");
        }
        body
    };
    for body in [made("home-nfs", true), made("home-plain", false)] {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
            if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            assert_eq!(s, StatusCode::CREATED, "{v}");
            break;
        }
    }
    let uri = "/cluster/settings/images";
    let (s, v) = call(&server, "GET", uri, None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["settings"]["home"].as_str().unwrap_or_default(),
        "",
        "{v}"
    );

    let put = |home: &str| Some(json!({ "home": home }));
    let (s, v) = call(&server, "PUT", uri, put("home-plain"), &[]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("shared-dir or hyperstor"),
        "{v}"
    );
    let (s, v) = call(&server, "PUT", uri, put("nowhere"), &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let (s, v) = call(&server, "PUT", uri, put("home-nfs"), &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = v["settings"]["home"].as_str().unwrap().to_string();
    assert_ne!(id, "home-nfs", "kept by id: {v}");
    assert_eq!(v["settings"]["home_name"], "home-nfs", "{v}");
    assert!(is_time(&v["settings"]["updated_at"]), "{v}");
    let (_, v) = call(&server, "GET", uri, None, &[]).await;
    assert_eq!(v["settings"]["home"], id.as_str(), "{v}");

    let (s, v) = call(&server, "DELETE", "/datastores/home-nfs", None, &[]).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("images' home"),
        "{v}"
    );
    let (s, v) = call(&server, "PUT", uri, put(""), &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["settings"]["home"].as_str().unwrap_or_default(),
        "",
        "{v}"
    );
    let (s, v) = call(&server, "DELETE", "/datastores/home-nfs", None, &[]).await;
    assert!(s.is_success(), "{s} {v}");
}

/// The images' home on a shared-dir datastore (spec/36-image-service.md
/// §7): an image that was ready before the home was set gets its home copy,
/// checked and marked; moving the home makes the new copy and lets the old
/// one go once no linked disk there uses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn every_image_gets_a_copy_in_the_images_home() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let root = datastore_root();
    let server = lone_server().await;
    let mut dirs = Vec::new();
    for name in ["home-a", "home-b"] {
        let dir = root.join(format!("{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&dir).unwrap();
        let body = json!({ "name": name, "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
            if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            assert_eq!(s, StatusCode::CREATED, "{v}");
            break;
        }
        wait_for("the server reaching it", || async {
            let (_, v) = call(&server, "GET", &format!("/datastores/{name}"), None, &[]).await;
            v["datastore"]["node_status"]
                .as_array()
                .is_some_and(|r| r.iter().any(|r| r["reachable"] == true))
        })
        .await;
        dirs.push(dir);
    }

    // An image the server holds, ready before any home.
    let data = vec![4u8; 70_000];
    let sha = glidex_control_plane::cluster::pki::hex(&Sha256::digest(&data));
    let id = "img-home";
    let img = json!({
        "id": id, "name": "homed", "kind": "disk", "source": { "kind": "url", "url": "http://example.invalid/x", "expected_sha256": sha },
        "status": { "state": "ready" }, "format": "qcow2", "virtual_size_bytes": 1048576, "file_size_bytes": data.len(), "sha256": sha,
        "arch": "x86_64", "created_at": 1,
    });
    let path = server.manager.images().image_path(id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &data).unwrap();
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Images.definition())?
                    .insert(id, img.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    let set_home = |name: &'static str| {
        let server = &server;
        async move {
            let (s, v) = call(
                server,
                "PUT",
                "/cluster/settings/images",
                Some(json!({ "home": name })),
                &[],
            )
            .await;
            assert_eq!(s, StatusCode::OK, "{v}");
        }
    };
    let file_in = |dir: &std::path::Path| dir.join("images").join(format!("{id}.qcow2"));
    let copies = || async {
        let (_, v) = call(&server, "GET", &format!("/images/{id}"), None, &[]).await;
        image_copies(&v)
    };

    set_home("home-a").await;
    wait_for("the home copy in home-a", || async {
        copies()
            .await
            .iter()
            .any(|c| c["datastore_name"] == "home-a" && c["state"] == "ready" && c["home"] == true)
    })
    .await;
    assert_eq!(
        std::fs::read(file_in(&dirs[0])).unwrap(),
        data,
        "a checked copy"
    );

    // A linked disk on home-a keeps its copy once the home moves.
    let ds_a = call(&server, "GET", "/datastores/home-a", None, &[])
        .await
        .1["datastore"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let disk = json!({ "id": "d-home", "name": "d-home", "project": "", "format": "qcow2", "size_bytes": 0,
        "origin": { "kind": "image", "image_id": id, "mode": "linked" }, "created_at": 1, "phase": "failed",
        "datastore": ds_a });
    let put_disk = |v: Option<&Value>| {
        server
            .manager
            .database()
            .write(
                Origin::Api,
                |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                    let mut t = tx.open_table(TableId::Disks.definition())?;
                    match v {
                        Some(v) => {
                            t.insert("d-home", v.to_string().as_bytes())?;
                        }
                        None => {
                            t.remove("d-home")?;
                        }
                    }
                    Ok(())
                },
            )
            .unwrap()
    };
    put_disk(Some(&disk));
    set_home("home-b").await;
    wait_for("the home copy in home-b", || async {
        copies()
            .await
            .iter()
            .any(|c| c["datastore_name"] == "home-b" && c["state"] == "ready" && c["home"] == true)
    })
    .await;
    assert_eq!(std::fs::read(file_in(&dirs[1])).unwrap(), data);
    // home-a's copy stays for its linked disk, no longer the home's.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let now = copies().await;
    assert!(
        now.iter()
            .any(|c| c["datastore_name"] == "home-a" && c["home"] != true),
        "{now:?}"
    );
    assert!(file_in(&dirs[0]).exists());
    // Once the disk is gone, it goes.
    put_disk(None);
    wait_for("home-a's copy let go", || async {
        !file_in(&dirs[0]).exists()
            && !copies()
                .await
                .iter()
                .any(|c| c["datastore_name"] == "home-a")
    })
    .await;
}

/// With the images' home on a shared datastore (spec/36-image-service.md
/// IM2 task 3): once the home copy is ready the server lets its own copy
/// go, so the bytes are stored once, the image stays ready, and a node
/// that wants a copy fills it from the home.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn nodes_fill_their_copies_from_the_images_home() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent().await;
    let agent_id = agent.manager.local_node_id();
    let dir = root.join(format!("home-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&dir).unwrap();
    let body = json!({ "name": "home", "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break;
    }
    wait_for("both nodes reaching it", || async {
        let (_, v) = call(&server, "GET", "/datastores/home", None, &[]).await;
        v["datastore"]["node_status"]
            .as_array()
            .is_some_and(|r| r.len() == 2 && r.iter().all(|r| r["reachable"] == true))
    })
    .await;

    // An image only the server holds.
    let data = vec![6u8; 90_000];
    let sha = glidex_control_plane::cluster::pki::hex(&Sha256::digest(&data));
    let id = "img-filled";
    let img = json!({
        "id": id, "name": "filled", "kind": "disk", "source": { "kind": "url", "url": "http://example.invalid/x", "expected_sha256": sha },
        "status": { "state": "ready" }, "format": "qcow2", "virtual_size_bytes": 1048576, "file_size_bytes": data.len(), "sha256": sha,
        "arch": std::env::consts::ARCH, "created_at": 1,
    });
    let on_server = server.manager.images().image_path(id);
    std::fs::create_dir_all(on_server.parent().unwrap()).unwrap();
    std::fs::write(&on_server, &data).unwrap();
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Images.definition())?
                    .insert(id, img.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    let image = || async {
        call(&server, "GET", &format!("/images/{id}"), None, &[])
            .await
            .1
    };
    wait_for("the server's copy", || async {
        image_copies(&image().await)
            .iter()
            .any(|c| c["node"].is_string() && c["state"] == "ready")
    })
    .await;

    let (s, v) = call(
        &server,
        "PUT",
        "/cluster/settings/images",
        Some(json!({ "home": "home" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    wait_for("the home copy, and the server's let go", || async {
        let c = image_copies(&image().await);
        c.iter()
            .any(|c| c["datastore_name"] == "home" && c["state"] == "ready")
            && !c.iter().any(|c| c["node"].is_string())
            && !on_server.exists()
    })
    .await;
    // Stored once, and still ready.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let v = image().await;
    assert_eq!(v["image"]["status"]["state"], "IMAGE_STATE_READY", "{v}");
    assert!(!on_server.exists());

    // A node that wants a copy fills it from the home.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/images/{id}/copies"),
        Some(json!({ "node": "agent1" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    wait_for("the agent's copy", || async {
        image_copies(&image().await)
            .iter()
            .any(|c| c["node"] == agent_id.as_str() && c["state"] == "ready")
    })
    .await;
    assert_eq!(
        std::fs::read(agent.manager.images().image_path(id)).unwrap(),
        data
    );
    assert!(!on_server.exists(), "the server's copy came back");
}

/// A node copies a kernel image and its initramfs from a peer, each into
/// a file of its own: both once went through `<id>.cache.part`, the
/// initramfs overwriting the kernel, so the copy always failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_kernel_and_its_initramfs_are_copied_from_a_peer() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let (server, agent) = server_and_agent().await;
    let agent_id = agent.manager.local_node_id();
    let hex = |d: &[u8]| glidex_control_plane::cluster::pki::hex(&Sha256::digest(d));
    let (kernel, initrd) = (vec![1u8; 30_000], vec![2u8; 20_000]);
    let k = json!({
        "id": "k-peer", "name": "k-peer", "kind": "kernel",
        "source": { "kind": "url", "url": "http://example.invalid/k", "expected_sha256": hex(&kernel) },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": kernel.len(), "file_size_bytes": kernel.len(),
        "sha256": hex(&kernel), "initrd": { "sha256": hex(&initrd), "size_bytes": initrd.len() },
        "arch": std::env::consts::ARCH, "created_at": 1, "pinned": [agent_id],
    });
    let images = server.manager.images();
    std::fs::create_dir_all(images.kernel_path("k-peer").parent().unwrap()).unwrap();
    std::fs::write(images.kernel_path("k-peer"), &kernel).unwrap();
    std::fs::write(images.kernel_initrd_path("k-peer"), &initrd).unwrap();
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Images.definition())?
                    .insert("k-peer", k.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    wait_for("the agent's copy", || async {
        let (_, v) = call(&server, "GET", "/images/k-peer", None, &[]).await;
        image_copies(&v)
            .iter()
            .any(|c| c["node"] == agent_id.as_str() && c["state"] == "ready")
    })
    .await;
    let on_agent = agent.manager.images();
    assert_eq!(
        std::fs::read(on_agent.kernel_path("k-peer")).unwrap(),
        kernel
    );
    assert_eq!(
        std::fs::read(on_agent.kernel_initrd_path("k-peer")).unwrap(),
        initrd
    );
}

/// Firmware and kernel images in a `shared-dir` images' home
/// (spec/36-image-service.md I16, IM3 task 2): every file of each (a
/// kernel's initramfs, a firmware's template) gets its home copy, checked;
/// the server's copies go once the home's are ready; a node that wants one
/// fills every file from the home.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn firmware_and_kernels_are_kept_in_the_images_home() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent().await;
    let agent_id = agent.manager.local_node_id();
    let dir = root.join(format!("home-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&dir).unwrap();
    let body = json!({ "name": "home", "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break;
    }
    wait_for("both nodes reaching it", || async {
        let (_, v) = call(&server, "GET", "/datastores/home", None, &[]).await;
        v["datastore"]["node_status"]
            .as_array()
            .is_some_and(|r| r.len() == 2 && r.iter().all(|r| r["reachable"] == true))
    })
    .await;

    // A kernel with its initramfs and a firmware with its template, only
    // the server holding them.
    let hex = |d: &[u8]| glidex_control_plane::cluster::pki::hex(&Sha256::digest(d));
    let arch = std::env::consts::ARCH;
    let (kernel, initrd) = (vec![1u8; 30_000], vec![2u8; 20_000]);
    let (code, vars) = (vec![3u8; 8192], vec![4u8; 4096]);
    let k = json!({
        "id": "k-home", "name": "k-home", "kind": "kernel",
        "source": { "kind": "url", "url": "http://example.invalid/k", "expected_sha256": hex(&kernel) },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": kernel.len(), "file_size_bytes": kernel.len(),
        "sha256": hex(&kernel), "initrd": { "sha256": hex(&initrd), "size_bytes": initrd.len() },
        "arch": arch, "created_at": 1,
    });
    let fw = json!({
        "id": "fw-home", "name": "fw-home", "kind": "firmware", "hypervisor": "qemu",
        "source": { "kind": "firmware", "key": "test", "url": "http://example.invalid/fw", "version": "1" },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": code.len(), "file_size_bytes": code.len(),
        "sha256": hex(&code), "vars_sha256": hex(&vars), "arch": arch, "created_at": 1,
    });
    let images = server.manager.images();
    let on_server = [
        (images.kernel_path("k-home"), kernel.clone()),
        (images.kernel_initrd_path("k-home"), initrd.clone()),
        (images.firmware_path("fw-home"), code.clone()),
        (images.firmware_vars_template("fw-home"), vars.clone()),
    ];
    for (p, d) in &on_server {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, d).unwrap();
    }
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                let mut t = tx.open_table(TableId::Images.definition())?;
                t.insert("k-home", k.to_string().as_bytes())?;
                t.insert("fw-home", fw.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    let copies = |id: &'static str| {
        let server = &server;
        async move {
            image_copies(
                &call(server, "GET", &format!("/images/{id}"), None, &[])
                    .await
                    .1,
            )
        }
    };
    for id in ["k-home", "fw-home"] {
        wait_for("the server's copy", || async {
            copies(id)
                .await
                .iter()
                .any(|c| c["node"].is_string() && c["state"] == "ready")
        })
        .await;
    }

    let (s, v) = call(
        &server,
        "PUT",
        "/cluster/settings/images",
        Some(json!({ "home": "home" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    for id in ["k-home", "fw-home"] {
        wait_for("the home copy, and the server's let go", || async {
            let c = copies(id).await;
            c.iter().any(|c| {
                c["datastore_name"] == "home" && c["state"] == "ready" && c["home"] == true
            }) && !c.iter().any(|c| c["node"].is_string())
        })
        .await;
    }
    // Every file in the home, as the node names it; none left on the server.
    let home_files = dir.join("images");
    for (name, d) in [
        ("k-home.kernel", &kernel),
        ("k-home.initrd", &initrd),
        ("fw-home.fd", &code),
        ("fw-home.vars.fd", &vars),
    ] {
        assert_eq!(&std::fs::read(home_files.join(name)).unwrap(), d, "{name}");
    }
    for (p, _) in &on_server {
        assert!(!p.exists(), "{} stayed on the server", p.display());
    }

    // The agent fills every file from the home.
    for id in ["k-home", "fw-home"] {
        let (s, v) = call(
            &server,
            "POST",
            &format!("/images/{id}/copies"),
            Some(json!({ "node": "agent1" })),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::ACCEPTED, "{v}");
        wait_for("the agent's copy", || async {
            copies(id)
                .await
                .iter()
                .any(|c| c["node"] == agent_id.as_str() && c["state"] == "ready")
        })
        .await;
    }
    let on_agent = agent.manager.images();
    for (p, d) in [
        (on_agent.kernel_path("k-home"), &kernel),
        (on_agent.kernel_initrd_path("k-home"), &initrd),
        (on_agent.firmware_path("fw-home"), &code),
        (on_agent.firmware_vars_template("fw-home"), &vars),
    ] {
        assert_eq!(&std::fs::read(&p).unwrap(), d, "{}", p.display());
    }
}

/// Idle node copies (spec/36-image-service.md I17, IM3 task 3): two nodes
/// holding a kernel nothing there needs both mark their copies idle; the
/// leader lets one go and keeps the other, the last copy of the bytes, and
/// the image stays ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn idle_copies_go_but_never_the_last() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let (server, agent) = server_and_agent_with(|c| c.reconcile.image_idle_secs = Some(2)).await;
    // The setting: 7 days unless set, 1 to 3650, kept by a PUT without it.
    let put = |v: Value| {
        let server = &server;
        async move { call(server, "PUT", "/cluster/settings/images", Some(v), &[]).await }
    };
    let (_, v) = call(&server, "GET", "/cluster/settings/images", None, &[]).await;
    assert_eq!(v["settings"]["cache_idle_days"], 7, "{v}");
    for bad in [0, 3651] {
        let (s, v) = put(json!({ "home": "", "cache_idle_days": bad })).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }
    let (s, v) = put(json!({ "home": "", "cache_idle_days": 3 })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["settings"]["cache_idle_days"], 3, "{v}");
    let (_, v) = put(json!({ "home": "" })).await;
    assert_eq!(v["settings"]["cache_idle_days"], 3, "{v}");
    let hex = |d: &[u8]| glidex_control_plane::cluster::pki::hex(&Sha256::digest(d));
    let kernel = vec![7u8; 30_000];
    let k = json!({
        "id": "k-idle", "name": "k-idle", "kind": "kernel",
        "source": { "kind": "url", "url": "http://example.invalid/k", "expected_sha256": hex(&kernel) },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": kernel.len(), "file_size_bytes": kernel.len(),
        "sha256": hex(&kernel), "arch": std::env::consts::ARCH, "created_at": 1,
    });
    // Both nodes hold the file (the agent's adopted as one it already had).
    for cp in [&server, &agent] {
        let p = cp.manager.images().kernel_path("k-idle");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &kernel).unwrap();
    }
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Images.definition())?
                    .insert("k-idle", k.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    let node_copies = || async {
        let (_, v) = call(&server, "GET", "/images/k-idle", None, &[]).await;
        (
            v["image"]["status"]["state"].clone(),
            image_copies(&v)
                .into_iter()
                .filter(|c| c["node"].is_string() && c["state"] == "ready")
                .count(),
        )
    };
    wait_for("both copies", || async { node_copies().await.1 == 2 }).await;
    // Idle after 2 s: one goes.
    wait_for("one idle copy let go", || async {
        node_copies().await.1 == 1
    })
    .await;
    // The other is the last: it stays, and the image is ready.
    tokio::time::sleep(Duration::from_secs(8)).await;
    let (state, n) = node_copies().await;
    assert_eq!(n, 1, "the last copy went");
    assert_eq!(state, "IMAGE_STATE_READY");
    let held = [&server, &agent]
        .iter()
        .filter(|cp| cp.manager.images().kernel_path("k-idle").exists())
        .count();
    assert_eq!(held, 1, "the files of exactly one node stay");
    // The API marks the kept copy idle.
    let (_, v) = call(&server, "GET", "/images/k-idle", None, &[]).await;
    assert!(
        image_copies(&v)
            .iter()
            .any(|c| c["node"].is_string() && c["idle"] == true),
        "{v}"
    );
}

/// A copy its node needs is kept past the idle time (spec/36-image-service.md
/// I17): two nodes hold a kernel, a VM on the agent boots it; the server's
/// copy goes idle and is let go, the agent's is never marked idle and stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_needed_copy_is_kept_past_the_idle_time() {
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let (server, agent) = server_and_agent_with(|c| c.reconcile.image_idle_secs = Some(2)).await;
    let agent_id = agent.manager.local_node_id();
    let hex = |d: &[u8]| glidex_control_plane::cluster::pki::hex(&Sha256::digest(d));
    let kernel = vec![8u8; 30_000];
    let k = json!({
        "id": "k-needed", "name": "k-needed", "kind": "kernel",
        "source": { "kind": "url", "url": "http://example.invalid/k", "expected_sha256": hex(&kernel) },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": kernel.len(), "file_size_bytes": kernel.len(),
        "sha256": hex(&kernel), "arch": std::env::consts::ARCH, "created_at": 1,
    });
    for cp in [&server, &agent] {
        let p = cp.manager.images().kernel_path("k-needed");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &kernel).unwrap();
    }
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Images.definition())?
                    .insert("k-needed", k.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(
            json!({ "name": "needs-k", "vcpu_count": 1, "mem_size_mib": 64,
                     "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR", "kernel": "k-needed",
                     "rootfs_path": "/path/to/disk.raw", "node": "agent1" }),
        ),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let copies = || async {
        let (_, v) = call(&server, "GET", "/images/k-needed", None, &[]).await;
        image_copies(&v)
            .into_iter()
            .filter(|c| c["node"].is_string())
            .collect::<Vec<Value>>()
    };
    // The server's copy, which nothing there needs, goes.
    wait_for("the server's idle copy let go", || async {
        let c = copies().await;
        c.len() == 1 && c[0]["node"] == agent_id.as_str()
    })
    .await;
    // The agent's stays, never idle, well past the 2 s.
    let until = std::time::Instant::now() + Duration::from_secs(8);
    while std::time::Instant::now() < until {
        let c = copies().await;
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(c[0]["state"], "ready", "{c:?}");
        assert!(c[0]["idle"].is_null(), "{c:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(agent.manager.images().kernel_path("k-needed").exists());
    assert!(!server.manager.images().kernel_path("k-needed").exists());
}

/// IM3's acceptance (spec/36-image-service.md §11, IM3 task 4): with a
/// `shared-dir` images' home, a kernel and its initramfs uploaded on the
/// server are kept in the home (the staging copy let go); a VM booting it
/// on a node that never had it waits with `ImageNotCached` and starts once
/// that node's copy, filled from the home, is ready. Once the VM is
/// deleted, the node's copy goes idle and is let go; the image stays ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_kernel_from_the_home_boots_and_its_idle_copy_goes() {
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent_with(|c| c.reconcile.image_idle_secs = Some(2)).await;
    let agent_id = agent.manager.local_node_id();
    let hex = |d: &[u8]| glidex_control_plane::cluster::pki::hex(&Sha256::digest(d));

    // The home: a shared-dir datastore both nodes reach.
    let dir = root.join(format!("home-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&dir).unwrap();
    let body = json!({ "name": "home", "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break;
    }
    wait_for("both nodes reaching it", || async {
        let (_, v) = call(&server, "GET", "/datastores/home", None, &[]).await;
        v["datastore"]["node_status"]
            .as_array()
            .is_some_and(|r| r.len() == 2 && r.iter().all(|r| r["reachable"] == true))
    })
    .await;
    let (s, v) = call(
        &server,
        "PUT",
        "/cluster/settings/images",
        Some(json!({ "home": "home" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // A stand-in kernel of this host's architecture (never booted), with
    // an initramfs, uploaded into a project and staged on the server.
    let mut kernel = vec![0u8; 32 * 1024];
    let arch = if cfg!(target_arch = "aarch64") {
        kernel[0x38..0x3c].copy_from_slice(b"ARM\x64");
        "ARCH_AARCH64"
    } else {
        kernel[0x202..0x206].copy_from_slice(b"HdrS");
        kernel[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes());
        kernel[0x236..0x238].copy_from_slice(&0x7fu16.to_le_bytes());
        "ARCH_X86_64"
    };
    let initrd: Vec<u8> = (0..5000u32).map(|i| (i % 7) as u8).collect();
    let both: Vec<u8> = kernel.iter().chain(&initrd).copied().collect();
    let (s, v) = create_project(&server, "pk").await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let pk = v["project"]["id"].as_str().unwrap().to_string();
    let (s, v) = call(
        &server,
        "POST",
        &format!("/projects/{pk}/images/uploads"),
        Some(json!({
            "name": "vmlinuz", "kind": "IMAGE_KIND_KERNEL", "arch": arch,
            "size_bytes": kernel.len(), "sha256": hex(&kernel),
            "initrd_size_bytes": initrd.len(), "initrd_sha256": hex(&initrd),
            "cmdline": "console=ttyS0",
        })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["image"]["id"].as_str().unwrap().to_string();
    let uri = format!("/images/uploads/{id}");
    let range = [(
        "content-range",
        format!("bytes 0-{}/{}", both.len() - 1, both.len()),
    )];
    let (s, v) = call_bytes(&server, "PUT", &uri, both.clone(), &range).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = call(&server, "POST", &format!("{uri}/finish"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["status"]["state"], "IMAGE_STATE_READY", "{v}");
    let staged = server.manager.images().kernel_path(&id);

    // Kept in the home, the staging copy let go.
    let image = || async {
        call(&server, "GET", &format!("/images/{id}"), None, &[])
            .await
            .1
    };
    wait_for("the home copy, and the staging copy let go", || async {
        let c = image_copies(&image().await);
        c.iter()
            .any(|c| c["datastore_name"] == "home" && c["state"] == "ready" && c["home"] == true)
            && !c.iter().any(|c| c["node"].is_string())
            && !staged.exists()
    })
    .await;
    let home_initrd = dir.join("images").join(format!("{id}.initrd"));
    assert_eq!(std::fs::read(&home_initrd).unwrap(), initrd);
    assert!(!agent.manager.images().kernel_path(&id).exists());

    // Until the agent can fill its copy, the VM waits: the home's
    // initramfs holds other bytes for now, so the agent's fill fails its
    // check.
    // (Home copies are read-only: the test lifts that for its writes.)
    let mode = std::fs::metadata(&home_initrd).unwrap().permissions();
    let rewrite = |d: &[u8]| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&home_initrd, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&home_initrd, d).unwrap();
        std::fs::set_permissions(&home_initrd, mode.clone()).unwrap();
    };
    rewrite(&vec![1u8; initrd.len()]);
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(
            json!({ "name": "boots-home", "project": pk, "vcpu_count": 1, "mem_size_mib": 64,
                     "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR", "kernel": "vmlinuz",
                     "rootfs_path": "/path/to/disk.raw", "node": "agent1" }),
        ),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let vm_id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    let (s, v) = call(&server, "POST", &format!("/vms/{vm_id}/start"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("the VM waiting with ImageNotCached", || async {
        let (_, v) = call(&server, "GET", &format!("/vms/{vm_id}"), None, &[]).await;
        vm_of(&v)["conditions"].as_array().is_some_and(|cs| {
            cs.iter()
                .any(|c| c["kind"] == "DisksReady" && c["reason"] == "ImageNotCached")
        })
    })
    .await;

    // The home's bytes right again: the agent fills its copy from the home
    // and the VM starts with it.
    rewrite(&initrd);
    let on_agent = agent.manager.images();
    let launch = wait_for_launch_file(&agent, &vm_id).await;
    let argv: Vec<String> = serde_json::from_value(launch["argv"].clone()).unwrap();
    assert!(
        argv.join(" ")
            .contains(on_agent.kernel_path(&id).to_str().unwrap()),
        "launched without the agent's copy: {argv:?}"
    );
    assert_eq!(std::fs::read(on_agent.kernel_path(&id)).unwrap(), kernel);
    assert_eq!(
        std::fs::read(on_agent.kernel_initrd_path(&id)).unwrap(),
        initrd
    );
    let copies = image_copies(&image().await);
    let nodes: Vec<&Value> = copies.iter().filter(|c| c["node"].is_string()).collect();
    assert_eq!(nodes.len(), 1, "only the agent's copy: {copies:?}");
    assert_eq!(nodes[0]["node"], agent_id.as_str());
    assert_eq!(nodes[0]["state"], "ready");
    assert!(!staged.exists(), "the server never got a copy back");

    // The VM deleted: the agent's copy goes idle after the test's 2 s and
    // is let go, the home keeping the bytes.
    let (s, v) = call(&server, "DELETE", &format!("/vms/{vm_id}"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("the agent's idle copy let go", || async {
        !image_copies(&image().await)
            .iter()
            .any(|c| c["node"].is_string())
            && !on_agent.kernel_path(&id).exists()
            && !on_agent.kernel_initrd_path(&id).exists()
    })
    .await;
    let v = image().await;
    assert_eq!(v["image"]["status"]["state"], "IMAGE_STATE_READY", "{v}");
    assert!(
        image_copies(&v)
            .iter()
            .any(|c| c["datastore_name"] == "home" && c["state"] == "ready"),
        "{v}"
    );
    assert_eq!(std::fs::read(&home_initrd).unwrap(), initrd);
}

/// IM2's acceptance (spec/36-image-service.md §11, IM2 task 5): with a
/// `shared-dir` images' home, an image uploaded on the server is stored
/// once, in the home (the server's staging copy is let go once the home
/// copy is ready), and a disk made from it on a node that never had it
/// gets its copy from the home: no other node holds one meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn an_uploaded_image_is_kept_in_the_home_and_used_from_it() {
    if !glidex_control_plane::images::qemu_img::QEMU_IMG.available() {
        eprintln!("qemu-img not available: skipped");
        return;
    }
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent().await;
    let (server_id, agent_id) = (
        server.manager.local_node_id(),
        agent.manager.local_node_id(),
    );

    // The home: a shared-dir datastore both nodes reach.
    let dir = root.join(format!("home-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&dir).unwrap();
    let body = json!({ "name": "home", "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break;
    }
    wait_for("both nodes reaching it", || async {
        let (_, v) = call(&server, "GET", "/datastores/home", None, &[]).await;
        v["datastore"]["node_status"]
            .as_array()
            .is_some_and(|r| r.len() == 2 && r.iter().all(|r| r["reachable"] == true))
    })
    .await;
    let (s, v) = call(
        &server,
        "PUT",
        "/cluster/settings/images",
        Some(json!({ "home": "home" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // A raw disk image of 2 MiB uploaded into a project, staged and
    // installed on the server.
    let (s, v) = create_project(&server, "pa").await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let pa = v["project"]["id"].as_str().unwrap().to_string();
    let data: Vec<u8> = (0..2u32 << 20).map(|i| (i % 251) as u8).collect();
    let sha = {
        use sha2::Digest;
        glidex_control_plane::cluster::pki::hex(&sha2::Sha256::digest(&data))
    };
    let (s, v) = call(
        &server,
        "POST",
        &format!("/projects/{pa}/images/uploads"),
        Some(json!({ "name": "up", "size_bytes": data.len(), "sha256": sha })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["image"]["id"].as_str().unwrap().to_string();
    assert_eq!(v["image"]["upload"]["node"], server_id.as_str(), "{v}");
    let uri = format!("/images/uploads/{id}");
    let range = [(
        "content-range",
        format!("bytes 0-{}/{}", data.len() - 1, data.len()),
    )];
    let (s, v) = call_bytes(&server, "PUT", &uri, data.clone(), &range).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = call(&server, "POST", &format!("{uri}/finish"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["status"]["state"], "IMAGE_STATE_READY", "{v}");
    let staged = server.manager.images().image_path(&id);
    let in_home = dir.join("images").join(format!("{id}.qcow2"));
    assert!(!agent.manager.images().image_path(&id).exists());

    // Stored once: the home copy ready, the staging copy let go.
    let image = || async {
        call(&server, "GET", &format!("/images/{id}"), None, &[])
            .await
            .1
    };
    wait_for("the home copy, and the staging copy let go", || async {
        let c = image_copies(&image().await);
        c.iter()
            .any(|c| c["datastore_name"] == "home" && c["state"] == "ready" && c["home"] == true)
            && !c.iter().any(|c| c["node"].is_string())
            && !staged.exists()
    })
    .await;
    assert!(in_home.exists());
    let v = image().await;
    assert_eq!(v["image"]["status"]["state"], "IMAGE_STATE_READY", "{v}");

    // A disk from it on the agent, which never had it: its copy comes
    // from the home, as no node holds one.
    let (s, d) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "from-home", "project": pa, "image": id, "node": "agent1" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    let disk = d["disk"]["id"].as_str().unwrap().to_string();
    wait_for("the disk made, or failed", || async {
        let (_, d) = call(&server, "GET", &format!("/disks/{disk}"), None, &[]).await;
        matches!(
            d["disk"]["phase"].as_str(),
            Some("DISK_PHASE_READY" | "DISK_PHASE_FAILED")
        )
    })
    .await;
    let (_, d) = call(&server, "GET", &format!("/disks/{disk}"), None, &[]).await;
    assert_eq!(d["disk"]["phase"], "DISK_PHASE_READY", "{d}");
    let copies = image_copies(&image().await);
    let nodes: Vec<&Value> = copies.iter().filter(|c| c["node"].is_string()).collect();
    assert_eq!(nodes.len(), 1, "only the agent's copy: {copies:?}");
    assert_eq!(nodes[0]["node"], agent_id.as_str());
    assert_eq!(nodes[0]["state"], "ready");
    assert_eq!(
        std::fs::read(agent.manager.images().image_path(&id)).unwrap(),
        std::fs::read(&in_home).unwrap(),
        "the home copy's bytes"
    );
    assert!(!staged.exists(), "the server never got a copy back");
}

/// A shared datastore (spec/24-storage.md S3): claimed by one node and found
/// by the other through its marker; a disk on it is bound to no node, made
/// by its worker, and its worker follows the VM that uses it (S6).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_shared_datastore_serves_every_node_and_its_disks_follow_their_vm() {
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent().await;
    let agent_id = agent.manager.local_node_id();
    let server_id = server.manager.local_node_id();
    let dir = root.join(format!("nfs-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&dir).unwrap();

    let body = json!({ "name": "nfs", "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break;
    }
    wait_for("both nodes reaching it", || async {
        let (_, v) = call(&server, "GET", "/datastores/nfs", None, &[]).await;
        v["datastore"]["node_status"]
            .as_array()
            .is_some_and(|r| r.len() == 2 && r.iter().all(|r| r["reachable"] == true))
    })
    .await;
    assert!(dir.join(".glidex-datastore").exists());

    // Made by its first worker, bound to no node.
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let (s, d) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "sd", "project": project, "size_gib": 1, "datastore": "nfs" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    let id = d["disk"]["id"].as_str().unwrap().to_string();
    assert!(d["disk"]["node"].is_null(), "{d}");
    assert_eq!(
        d["disk"]["worker"],
        server_id.as_str(),
        "the leader reaches it: {d}"
    );
    let file = dir.join("disks").join(format!("{id}.qcow2"));
    wait_for("the disk's file", || async { file.exists() }).await;
    // The file appears before the create ends; until then a VM is refused.
    disk_created(&server, &id).await;

    // A VM on the agent takes it: its worker becomes the agent; the disk
    // stays bound to no node.
    let mut vm = vm_body("on-nfs", "agent1");
    vm["data_disks"] = json!(["sd"]);
    let (s, v) = call(&server, "POST", "/vms", Some(vm), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let disk = server.manager.images().get_disk(&id).unwrap();
    assert_eq!(disk.worker.as_deref(), Some(agent_id.as_str()), "{disk:?}");
    assert!(disk.node.is_none());
    // The agent knows it is now its own, and the server that it isn't.
    wait_for("the agent's copy naming it the worker", || async {
        agent
            .manager
            .images()
            .get_disk(&id)
            .is_ok_and(|d| d.worker.as_deref() == Some(agent_id.as_str()))
    })
    .await;

    // Started, the VM's shim holds the disk's lock (S16).
    let vm_id = vm_of(&v)["id"].as_str().unwrap().to_string();
    let (s, r) = call(&server, "POST", &format!("/vms/{vm_id}/start"), None, &[]).await;
    assert!(s.is_success(), "{s} {r}");
    let launch = wait_for_launch_file(&agent, &vm_id).await;
    let lock = dir.join(".locks").join(format!("{id}.lock"));
    assert_eq!(launch["volume_locks"], json!([lock]), "{launch}");
}

/// A disk deleted while its shared datastore is away stays, says why, and
/// goes once the datastore is back: tried by its worker, or, with no node
/// left to work on it, said by the leader (spec/24-storage.md S42).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_disk_deleted_while_its_datastore_is_away_goes_when_it_is_back() {
    let _one = serial().await;
    let root = datastore_root();
    let server = lone_server().await;
    let dir = root.join(format!("away-{}", uuid::Uuid::new_v4().simple()));
    let unmounted = dir.with_extension("unmounted");
    std::fs::create_dir(&dir).unwrap();
    let body = json!({ "name": "away", "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break;
    }
    let reachable = async |want: bool| {
        wait_for("the probe's answer", || async {
            let m = server.manager.clone();
            tokio::task::spawn_blocking(move || m.probe_datastores())
                .await
                .unwrap();
            let (_, v) = call(&server, "GET", "/datastores/away", None, &[]).await;
            v["datastore"]["node_status"].as_array().is_some_and(|r| {
                !r.is_empty() && r.iter().all(|r| (r["reachable"] == true) == want)
            })
        })
        .await;
    };
    reachable(true).await;

    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let mut ids = Vec::new();
    for name in ["worked", "unworked"] {
        let (s, d) = call(
            &server,
            "POST",
            "/disks",
            Some(json!({ "name": name, "project": project, "size_gib": 1, "datastore": "away" })),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{d}");
        let id = d["disk"]["id"].as_str().unwrap().to_string();
        disk_created(&server, &id).await;
        ids.push(id);
    }
    let why = |id: &str| {
        let d = server.manager.images().get_disk(id).unwrap();
        d.conditions
            .iter()
            .find(|c| c.kind == "Ready" && c.reason == "DeleteFailed")
            .map(|c| c.message.clone())
    };

    std::fs::rename(&dir, &unmounted).unwrap();
    // Its worker tries, and says what is wrong.
    let (s, v) = call(&server, "DELETE", &format!("/disks/{}", ids[0]), None, &[]).await;
    assert_eq!(s, StatusCode::ACCEPTED, "still there: {v}");
    assert_eq!(v["disk"]["deleting"], true, "{v}");
    assert!(why(&ids[0]).is_some(), "{v}");
    // No node works on this one, and none can.
    reachable(false).await;
    let mut d = server.manager.images().get_disk(&ids[1]).unwrap();
    d.worker = None;
    server.manager.images().put_disk(&d).unwrap();
    let (s, v) = call(&server, "DELETE", &format!("/disks/{}", ids[1]), None, &[]).await;
    assert_eq!(s, StatusCode::ACCEPTED, "still there: {v}");
    let said = why(&ids[1]).expect("the leader says why");
    assert!(said.contains("no node reaches datastore away"), "{said}");

    std::fs::rename(&unmounted, &dir).unwrap();
    reachable(true).await;
    for id in &ids {
        wait_for("the disk to go", || async {
            let (s, _) = call(&server, "DELETE", &format!("/disks/{id}"), None, &[]).await;
            s == StatusCode::NOT_FOUND || s == StatusCode::NO_CONTENT
        })
        .await;
        assert!(
            !dir.join("disks").join(format!("{id}.qcow2")).exists(),
            "its file went too"
        );
    }
}

/// A linked disk on a shared datastore, made by a node that doesn't have
/// the image (the agent, the only node on the datastore): it brings the
/// image into the datastore from the server, and the disk overlays that
/// copy (spec/24-storage.md S8, S9).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_worker_puts_the_image_in_a_shared_datastore_for_a_linked_disk() {
    use glidex_control_plane::store::{Origin, TableId};
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent().await;
    let dir = root.join(format!("nfs-img-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&dir).unwrap();
    // On the agent only: it is the disk's worker from the start, and the
    // image is on the server only.
    let body = json!({ "name": "nfs-img", "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR",
                       "nodes": ["agent1"] });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break;
    }
    wait_for("the agent reaching it", || async {
        let (_, v) = call(&server, "GET", "/datastores/nfs-img", None, &[]).await;
        v["datastore"]["node_status"]
            .as_array()
            .is_some_and(|r| r.len() == 1 && r[0]["reachable"] == true)
    })
    .await;

    // A real qcow2, on the server only.
    let id = "img-c";
    let base = server.manager.images().image_path(id);
    std::fs::create_dir_all(base.parent().unwrap()).unwrap();
    glidex_control_plane::images::qemu_img::run_command(
        std::process::Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2"])
            .arg(&base)
            .arg("64M"),
    )
    .unwrap();
    let sha = glidex_control_plane::images::download::sha256_path(&base).unwrap();
    let size = std::fs::metadata(&base).unwrap().len();
    let img = json!({
        "id": id, "name": "base-c", "kind": "disk", "source": { "kind": "url", "url": "http://example.invalid/x", "expected_sha256": sha },
        "status": { "state": "ready" }, "format": "qcow2", "virtual_size_bytes": 64 << 20, "file_size_bytes": size, "sha256": sha,
        "arch": "x86_64", "created_at": 1,
    });
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Images.definition())?
                    .insert(id, img.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    wait_for("the image on both nodes' records", || async {
        server.manager.images().get_image(id).is_ok()
            && agent.manager.images().get_image(id).is_ok()
    })
    .await;

    // A VM on the agent with a linked disk on the shared datastore: the
    // agent is its worker.
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let mut vm = vm_body("linked-nfs", "agent1");
    vm["data_disks"] = json!([]);
    let (s, d) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "ld", "project": project, "image": id, "datastore": "nfs-img" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    assert_eq!(
        d["disk"]["worker"],
        agent.manager.local_node_id().as_str(),
        "{d}"
    );
    let disk_id = d["disk"]["id"].as_str().unwrap().to_string();
    disk_created(&server, &disk_id).await;
    vm["data_disks"] = json!(["ld"]);
    let (s, v) = call(&server, "POST", "/vms", Some(vm), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    let copy = dir.join("images").join(format!("{id}.qcow2"));
    let file = dir.join("disks").join(format!("{disk_id}.qcow2"));
    wait_for("the linked disk made on the datastore", || async {
        server
            .manager
            .images()
            .get_disk(&disk_id)
            .is_ok_and(|d| d.phase == glidex_control_plane::images::DiskPhase::Ready)
    })
    .await;
    assert!(copy.exists() && file.exists());
    let (_, i) = call(&server, "GET", &format!("/images/{id}"), None, &[]).await;
    assert!(
        image_copies(&i)
            .iter()
            .any(|c| c["datastore_name"] == "nfs-img" && c["state"] == "ready"),
        "{i}"
    );
    let info = glidex_control_plane::images::qemu_img::run_command(
        std::process::Command::new("qemu-img")
            .args(["info", "--output=json"])
            .arg(&file),
    )
    .unwrap();
    let info: Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(
        info["backing-filename"],
        format!("../images/{id}.qcow2"),
        "{info}"
    );
}

/// `POST /vms/{id}/migrate {check: true}` (spec/32-live-migration.md §5):
/// the VM's own reasons and each node's, moving nothing; without `check`,
/// live migration isn't built yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migration_check_says_why_not_and_moves_nothing() {
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent().await;
    let agent_id = agent.manager.local_node_id();
    let dir = root.join(format!("nfs-mig-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&dir).unwrap();
    let body = json!({ "name": "nfs-mig", "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break;
    }
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let (s, d) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "mig", "project": project, "size_gib": 1, "datastore": "nfs-mig" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    disk_created(&server, d["disk"]["id"].as_str().unwrap()).await;
    // The disk's create may still be waiting for the new datastore, taking
    // the disk at each attempt: a VM create that meets one is refused as
    // busy, and is asked again (#763).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let v = loop {
        let (s, v) = call(
            &server,
            "POST",
            "/vms",
            Some(json!({ "name": "migrant", "vcpu_count": 1, "mem_size_mib": 256,
                         "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
                         "kernel_image_path": "/path/to/vmlinux", "root_disk": "mig", "node": "agent1",
                         "cloud_init_path": "/path/to/seed.img" })),
            &[],
        )
        .await;
        if s == StatusCode::CONFLICT
            && v["message"].as_str().is_some_and(|m| m.contains("is busy"))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break v;
    };
    let id = vm_of(&v)["id"].as_str().unwrap().to_string();
    // Until agent1 reports the new datastore reachable, the pin is refused
    // and the VM is created unplaced, to be placed by the leader later; a
    // check before that has no node for the VM and judges agent1 as any
    // other target (#604).
    wait_for("the VM placed on agent1", || async {
        server.manager.get_vm(&id).await.is_ok_and(|vm| {
            vm.status.placement.as_ref().map(|p| p.node.as_str()) == Some(agent_id.as_str())
        })
    })
    .await;

    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/migrate"),
        Some(json!({ "check": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let reasons: Vec<String> = v["check"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap().to_string())
        .collect();
    let has = |want: &str| reasons.iter().any(|r| r.contains(want));
    assert!(has("not running"), "{reasons:?}");
    // Both nodes run here, on the host's architecture.
    if std::env::consts::ARCH == "aarch64" {
        assert!(has("recorded no ID registers"), "{reasons:?}");
    } else {
        assert!(has("recorded no CPUID"), "{reasons:?}");
    }
    assert!(
        has("disk mig is on datastore nfs-mig; only hyperstor disks migrate"),
        "{reasons:?}"
    );
    assert!(
        has("its cloud-init seed is a host path, /path/to/seed.img"),
        "{reasons:?}"
    );
    let targets = v["check"]["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 2, "{v}");
    let of = |node: &str| {
        targets
            .iter()
            .find(|t| t["node"] == node)
            .unwrap_or_else(|| panic!("{node} in {v}"))["reasons"]
            .as_array()
            .unwrap()
            .clone()
    };
    assert_eq!(of(&agent_id), vec![json!("the VM runs there")]);
    // The server: nothing records what the VM booted with.
    assert!(!of(&server.manager.local_node_id()).is_empty(), "{v}");

    // One node asked about, by name: only its answer.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/migrate"),
        Some(json!({ "check": true, "node": "agent1" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["check"]["targets"].as_array().unwrap().len(), 1, "{v}");

    // Without `check`: refused with the reasons, and nothing moved.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/migrate"),
        Some(json!({ "node": "agent1" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("not running"),
        "{v}"
    );
    assert!(v["vm"].is_null(), "{v}");
    let (_, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
    assert_eq!(vm_of(&v)["node"], agent_id.as_str(), "{v}");
    assert_eq!(vm_of(&v)["desired_state"], "POWER_STATE_STOPPED", "{v}");
}

/// A migration's record (spec/32-live-migration.md §4, decision 13): the
/// API shows it and refuses to stop, place or delete the VM meanwhile
/// (decision 16); the target, an agent, writes its own steps through the
/// leader, which refuses the rest; the leader commits once the target has
/// the guest and the source has let go. A cancel ends in `Failed`, after
/// which the VM can be stopped again. The target's controllers don't run:
/// the test writes its steps, which its own loop would race.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migrations_record_is_written_by_its_nodes_and_committed_by_the_leader() {
    use glidex_control_plane::models::{InstanceRef, Migration, MigrationPhase};
    let _one = serial().await;
    let (server, _other) = server_and_agent().await;
    let agent = idle_agent(&server, "agent2").await;
    let server_id = server.manager.local_node_id();
    let agent_id = agent.manager.local_node_id();
    let mut ids = Vec::new();
    for name in ["migrant", "cancelled"] {
        let (s, v) = call(
            &server,
            "POST",
            "/vms",
            Some(vm_body(name, &server_id)),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        ids.push(vm_of(&v)["id"].as_str().unwrap().to_string());
    }
    let (id, other) = (ids[0].clone(), ids[1].clone());
    wait_for("the VMs placed", || async {
        let mut placed = true;
        for id in [&id, &other] {
            let vm = server.manager.get_vm(id).await.unwrap();
            placed &= vm.status.placement.is_some();
        }
        placed
    })
    .await;

    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/migrate/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "not_migrating", "{v}");

    // The leader's start, as `migrate` writes it (task 6 serves it).
    let placement = server
        .manager
        .get_vm(&id)
        .await
        .unwrap()
        .status
        .placement
        .unwrap();
    let start = |id: &str| {
        let mut p = placement.clone();
        p.node = agent_id.clone();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let m = Migration {
            target: agent_id.clone(),
            phase: MigrationPhase::Preparing,
            started_at: now,
            updated_at: now,
            downtime_ms: 300,
            placement: Some(p),
            ..Default::default()
        };
        let mgr = server.manager.clone();
        let id = id.to_string();
        async move { mgr.__set_migration_for_tests(&id, Some(m)).await.unwrap() }
    };
    start(&id).await;
    start(&other).await;

    let (s, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let m = &vm_of(&v)["migration"];
    assert_eq!(m["phase"], "MIGRATION_PHASE_PREPARING", "{v}");
    assert_eq!(m["target"], agent_id.as_str(), "{v}");
    assert_eq!(m["downtime_ms"], 300, "{v}");
    assert!(
        m.get("delegates").is_none() && m.get("placement").is_none(),
        "{v}"
    );

    // Decision 16.
    for (method, path) in [
        ("POST", format!("/vms/{id}/stop")),
        ("POST", format!("/vms/{id}/place")),
        ("DELETE", format!("/vms/{id}")),
    ] {
        let body = (method == "POST").then(|| json!({}));
        let (s, v) = call(&server, method, &path, body, &[]).await;
        assert_eq!(s, StatusCode::CONFLICT, "{method} {path}: {v}");
        assert_eq!(v["error"], "migrating", "{method} {path}: {v}");
    }

    // The target sees the record, and writes that it is ready.
    wait_for("the target to see the record", || async {
        agent
            .manager
            .get_vm(&id)
            .await
            .ok()
            .and_then(|v| v.status.migration)
            .is_some()
    })
    .await;
    target_writes(&agent.manager, &id, "the target's ready", |m| {
        m.phase = MigrationPhase::Copying
    })
    .await;
    // Not the source's step, nor the leader's.
    let err = agent
        .manager
        .write_migration(&id, |m| m.sent = true)
        .await
        .expect_err("the target may not say the source sent");
    assert!(err.to_string().contains("only its own steps"), "{err}");
    let err = agent
        .manager
        .write_migration(&id, |m| m.phase = MigrationPhase::Failed)
        .await
        .expect_err("the target may not fail it");
    assert!(err.to_string().contains("may not move"), "{err}");
    let phase = |mgr: Arc<VmManager>, id: String| async move {
        mgr.get_vm(&id)
            .await
            .unwrap()
            .status
            .migration
            .map(|m| m.phase)
    };
    // The leader applied the write before answering it.
    assert_eq!(
        phase(server.manager.clone(), id.clone()).await,
        Some(MigrationPhase::Copying)
    );

    // The guest moved: the source sends, the target receives, the source
    // lets go, and the leader commits.
    server
        .manager
        .write_migration(&id, |m| {
            m.sent = true;
            m.phase = MigrationPhase::Switching;
        })
        .await
        .unwrap();
    let inst: InstanceRef = serde_json::from_value(json!({
        "instance_id": "received-1", "runner": { "kind": "detached" }, "boot_id": "b",
        "launched_generation": 1, "launched_at": 5,
    }))
    .unwrap();
    wait_for("the target to see Switching", || async {
        phase(agent.manager.clone(), id.clone()).await == Some(MigrationPhase::Switching)
    })
    .await;
    target_writes(&agent.manager, &id, "the target's received", |m| {
        m.received = Some(inst.clone())
    })
    .await;
    wait_for("the source to see received", || async {
        server
            .manager
            .get_vm(&id)
            .await
            .unwrap()
            .status
            .migration
            .is_some_and(|m| m.received.is_some())
    })
    .await;
    server
        .manager
        .write_migration(&id, |m| m.source_released = true)
        .await
        .unwrap();
    wait_for("the commit", || async {
        let vm = server.manager.get_vm(&id).await.unwrap();
        vm.status.migration.is_none()
            && vm.status.placement.as_ref().map(|p| p.node.as_str()) == Some(agent_id.as_str())
    })
    .await;
    // The target's controller now owns it (here it finds no shim for the
    // stand-in instance, and records that).
    let vm = server.manager.get_vm(&id).await.unwrap();
    assert_eq!(
        vm.spec.node.as_deref(),
        Some(agent_id.as_str()),
        "pinned where it runs"
    );
    let (_, ev) = call(&server, "GET", &format!("/vms/{id}/events"), None, &[]).await;
    assert!(ev.to_string().contains("Migrated"), "{ev}");

    // A cancel: Cancelling, the target lets go, the source fails it.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{other}/migrate/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        vm_of(&v)["migration"]["phase"],
        "MIGRATION_PHASE_CANCELLING",
        "{v}"
    );
    wait_for("the target to see Cancelling", || async {
        phase(agent.manager.clone(), other.clone()).await == Some(MigrationPhase::Cancelling)
    })
    .await;
    target_writes(&agent.manager, &other, "the target's release", |m| {
        m.target_released = true
    })
    .await;
    wait_for("the source to see the target's release", || async {
        server
            .manager
            .get_vm(&other)
            .await
            .unwrap()
            .status
            .migration
            .is_some_and(|m| m.target_released)
    })
    .await;
    server
        .manager
        .write_migration(&other, |m| m.phase = MigrationPhase::Failed)
        .await
        .unwrap();
    let (_, v) = call(&server, "GET", &format!("/vms/{other}"), None, &[]).await;
    assert_eq!(
        vm_of(&v)["migration"]["phase"],
        "MIGRATION_PHASE_FAILED",
        "{v}"
    );
    assert!(
        vm_of(&v)["migration"]["reason"]
            .as_str()
            .unwrap()
            .starts_with("cancelled by"),
        "{v}"
    );
    let (_, ev) = call(&server, "GET", &format!("/vms/{other}/events"), None, &[]).await;
    assert!(ev.to_string().contains("MigrationCancelled"), "{ev}");
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{other}/stop"),
        Some(json!({})),
        &[],
    )
    .await;
    assert!(
        s.is_success(),
        "a failed migration doesn't hold the VM: {s} {v}"
    );
}

/// A migration's operation (spec/34-operations.md D19–D21), beside the
/// record its nodes write as in the test above: the start writes both,
/// and the API shows it on the VM; a repeated start answers it (D6) and one
/// to another node is `409 migrating` with it (D20); it follows the record
/// to the commit (done); a cancel through `CancelOperation` before the
/// switch ends it cancelled, after the switch done (D21). Below the
/// feature level a start has none (D23).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migrations_operation_follows_its_record() {
    use glidex_control_plane::models::{InstanceRef, Migration, MigrationPhase};
    use glidex_control_plane::operations::State;
    let _one = serial().await;
    let (server, other) = server_and_agent().await;
    let agent = idle_agent(&server, "agent2").await;
    let server_id = server.manager.local_node_id();
    let agent_id = agent.manager.local_node_id();
    let other_id = other.manager.local_node_id();
    let mut ids = Vec::new();
    for name in ["moved", "cancelled", "late", "old", "lagging"] {
        let (s, v) = call(
            &server,
            "POST",
            "/vms",
            Some(vm_body(name, &server_id)),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        ids.push(vm_of(&v)["id"].as_str().unwrap().to_string());
    }
    for id in &ids {
        wait_for("the VMs placed", || async {
            server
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
    let (moved, cancelled, late, old, lagging) = (&ids[0], &ids[1], &ids[2], &ids[3], &ids[4]);
    let placement = server
        .manager
        .get_vm(moved)
        .await
        .unwrap()
        .status
        .placement
        .unwrap();
    let record = || {
        let mut p = placement.clone();
        p.node = agent_id.clone();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Migration {
            target: agent_id.clone(),
            phase: MigrationPhase::Preparing,
            started_at: now,
            updated_at: now,
            downtime_ms: 300,
            placement: Some(p),
            ..Default::default()
        }
    };
    let start = |id: &str| {
        let (mgr, id, m, node) = (
            server.manager.clone(),
            id.to_string(),
            record(),
            agent_id.clone(),
        );
        async move {
            mgr.__start_migration_for_tests(&id, Some(&node), m, "user:test")
                .await
                .unwrap()
        }
    };
    // An agent knows the VM only once the record names it.
    let phase = |mgr: Arc<VmManager>, id: String| async move {
        mgr.get_vm(&id)
            .await
            .ok()
            .and_then(|v| v.status.migration)
            .map(|m| m.phase)
    };
    let received: InstanceRef = serde_json::from_value(json!({
        "instance_id": "received-1", "runner": { "kind": "detached" }, "boot_id": "b",
        "launched_generation": 1, "launched_at": 5,
    }))
    .unwrap();
    // The source's and the target's steps up to the switch, and after it.
    let switch = |id: String| {
        let (server, agent) = (server.manager.clone(), agent.manager.clone());
        async move {
            wait_for("the target to see the record", || async {
                agent
                    .get_vm(&id)
                    .await
                    .ok()
                    .and_then(|v| v.status.migration)
                    .is_some()
            })
            .await;
            target_writes(&agent, &id, "the target's ready", |m| {
                m.phase = MigrationPhase::Copying
            })
            .await;
            server
                .write_migration(&id, |m| {
                    m.sent = true;
                    m.phase = MigrationPhase::Switching;
                })
                .await
                .unwrap();
        }
    };
    let commit = |id: String| {
        let (server, agent, inst) = (
            server.manager.clone(),
            agent.manager.clone(),
            received.clone(),
        );
        async move {
            wait_for("the target to see Switching", || async {
                agent
                    .get_vm(&id)
                    .await
                    .ok()
                    .and_then(|v| v.status.migration)
                    .is_some_and(|m| m.phase == MigrationPhase::Switching)
            })
            .await;
            target_writes(&agent, &id, "the target's received", |m| {
                m.received = Some(inst.clone())
            })
            .await;
            server
                .write_migration(&id, |m| m.source_released = true)
                .await
                .unwrap();
            wait_for("the commit", || async {
                server.get_vm(&id).await.unwrap().status.migration.is_none()
            })
            .await;
        }
    };
    let ended = |id: String| {
        let server = &server;
        async move {
            wait_for("the operation's end", || async {
                !operation(server, &id).running()
            })
            .await;
            operation(server, &id)
        }
    };

    // Below the feature level: the record alone, as before (D20, D23).
    set_feature_level(&server, 2).await;
    assert!(start(old).await.operation.is_none());
    let vm = server.manager.get_vm(old).await.unwrap();
    assert!(vm.status.operation.is_none() && vm.status.migration.unwrap().operation.is_none());
    set_feature_level(&server, glidex_control_plane::node::FEATURE_LEVEL).await;
    wait_for("the feature level to come back", || async {
        server.manager.operations_supported()
    })
    .await;

    // Operations on, but the target reports level 3: a release with the
    // operations table that doesn't keep the record's `operation` (its
    // steps would be refused). The record alone, as before.
    set_node_feature_level(&server, &agent_id, 3).await;
    assert!(server.manager.operations_supported());
    assert!(start(lagging).await.operation.is_none());
    let vm = server.manager.get_vm(lagging).await.unwrap();
    assert!(vm.status.operation.is_none() && vm.status.migration.unwrap().operation.is_none());
    set_node_feature_level(
        &server,
        &agent_id,
        glidex_control_plane::node::FEATURE_LEVEL,
    )
    .await;

    // The start: the record and its operation, named on the VM.
    let (op, new) = start(moved).await.operation.unwrap();
    assert!(new);
    let op = op.meta.id;
    let (s, v) = call(&server, "GET", &format!("/vms/{moved}"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(vm_of(&v)["operation"], op.as_str(), "{v}");
    assert_eq!(vm_of(&v)["migration"]["operation"], op.as_str(), "{v}");
    let (s, v) = call(&server, "GET", &format!("/operations/{op}"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let o = &v["operation"];
    assert_eq!(o["kind"], "migrate", "{v}");
    assert_eq!(o["target"], format!("vm:{moved}"), "{v}");
    assert_eq!(o["state"], "OPERATION_STATE_RUNNING", "{v}");
    assert_eq!(o["unit"], "bytes", "{v}");
    assert_eq!(o["created_by"], "user:test", "{v}");
    // Asked again, to its node or anywhere: the running one (D6).
    for body in [json!({ "node": agent_id }), json!({})] {
        let (s, v) = call(
            &server,
            "POST",
            &format!("/vms/{moved}/migrate"),
            Some(body.clone()),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}: {v}");
        assert_eq!(v["operation"]["id"], op.as_str(), "{body}: {v}");
        assert_eq!(vm_of(&v)["migration"]["phase"], "MIGRATION_PHASE_PREPARING");
    }
    // To another node: migrating, with the operation (D20, D7).
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{moved}/migrate"),
        Some(json!({ "node": other_id })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "migrating", "{v}");
    assert_eq!(v["details"]["operation"], op.as_str(), "{v}");

    // It follows the record: preparing, copying, and done at the commit.
    wait_for("the operation to say preparing", || async {
        operation(&server, &op).status.phase == "preparing"
    })
    .await;
    switch(moved.clone()).await;
    wait_for("the operation to say switching", || async {
        operation(&server, &op).status.phase == "switching"
    })
    .await;
    assert_eq!(operation(&server, &op).status.total, 256 * 1024 * 1024);
    commit(moved.clone()).await;
    let o = ended(op.clone()).await;
    assert_eq!(o.status.state, State::Done, "{o:?}");
    // The node by its name, and the phase it ended in (the host check of
    // 2026-12-01 found its id and `switching` here).
    assert_eq!(o.status.message, "migrated to node agent2");
    assert_eq!(o.status.phase, "committed", "{o:?}");
    assert!(
        server
            .manager
            .get_vm(moved)
            .await
            .unwrap()
            .status
            .operation
            .is_none()
    );

    // Cancelled through the operation before the switch: the runner asks
    // the migration to cancel, the nodes let go, and it ends cancelled.
    let op2 = start(cancelled).await.operation.unwrap().0.meta.id;
    wait_for("the target to see the record", || async {
        phase(agent.manager.clone(), cancelled.clone()).await == Some(MigrationPhase::Preparing)
    })
    .await;
    let (s, v) = call(
        &server,
        "POST",
        &format!("/operations/{op2}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    wait_for("the target to see Cancelling", || async {
        phase(agent.manager.clone(), cancelled.clone()).await == Some(MigrationPhase::Cancelling)
    })
    .await;
    let m = server
        .manager
        .get_vm(cancelled)
        .await
        .unwrap()
        .status
        .migration
        .unwrap();
    assert!(
        m.cancel_asked && m.reason.starts_with("cancelled by"),
        "{m:?}"
    );
    target_writes(&agent.manager, cancelled, "the target's release", |m| {
        m.target_released = true
    })
    .await;
    server
        .manager
        .write_migration(cancelled, |m| m.phase = MigrationPhase::Failed)
        .await
        .unwrap();
    let o = ended(op2.clone()).await;
    assert_eq!(o.status.state, State::Cancelled, "{o:?}");
    assert!(o.status.message.starts_with("cancelled by"), "{o:?}");
    assert_eq!(o.status.phase, "failed", "{o:?}");
    assert!(
        server
            .manager
            .get_vm(cancelled)
            .await
            .unwrap()
            .status
            .operation
            .is_none()
    );

    // Cancelled after the switch: ignored, and it ends done (decision 14).
    let op3 = start(late).await.operation.unwrap().0.meta.id;
    switch(late.clone()).await;
    let (s, v) = call(
        &server,
        "POST",
        &format!("/operations/{op3}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    wait_for("the runner to have asked", || async {
        operation(&server, &op3).status.cursor == b"stop-asked"
    })
    .await;
    assert_eq!(
        phase(server.manager.clone(), late.clone()).await,
        Some(MigrationPhase::Switching)
    );
    commit(late.clone()).await;
    let o = ended(op3.clone()).await;
    assert_eq!(o.status.state, State::Done, "{o:?}");

    // Each end audited once, as the migration's controller, and each cancel
    // the runner made. The end is audited just after the record ends.
    for id in [&op, &op2, &op3] {
        wait_for("the end's audit line", || async {
            !op_ends(&server, id).is_empty()
        })
        .await;
        let ends = op_ends(&server, id);
        assert_eq!(ends.len(), 1, "{id}: {ends:?}");
        assert_eq!(ends[0]["principal"], json!({ "system": "migration" }));
        assert_eq!(ends[0]["action"], "migrateVm", "{ends:?}");
    }
    let db = server.manager.database();
    let txn = db.begin_read().unwrap();
    let t = txn
        .open_table(glidex_control_plane::store::TableId::Audit.definition())
        .unwrap();
    let cancels: Vec<Value> = t
        .iter()
        .unwrap()
        .map(|r| serde_json::from_slice::<Value>(r.unwrap().1.value()).unwrap())
        .filter(|e| e["details"]["step"] == "cancel")
        .collect();
    let mut asked: Vec<&str> = cancels
        .iter()
        .map(|e| e["details"]["operation"].as_str().unwrap())
        .collect();
    asked.sort();
    let mut want = vec![op2.as_str(), op3.as_str()];
    want.sort();
    assert_eq!(asked, want, "{cancels:?}");
}

/// The `code` and `details` of a Connect error answer: `ErrorInfo.reason`
/// and the JSON of `glidex.api.v1.ErrorDetails` (spec/18-grpc.md §7).
fn connect_error(v: &Value) -> (Option<String>, Value) {
    use base64::Engine as _;
    use buffa::Message as _;
    let decode = |ty: &str| {
        let d = v["details"]
            .as_array()?
            .iter()
            .find(|d| d["type"] == ty)?
            .clone();
        base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(d["value"].as_str()?.trim_end_matches('='))
            .ok()
    };
    let reason = decode("google.rpc.ErrorInfo").map(|b| {
        glidex_api::proto::google::rpc::ErrorInfo::decode_from_slice(&b)
            .unwrap()
            .reason
    });
    let details = decode("glidex.api.v1.ErrorDetails")
        .map(|b| {
            let d =
                glidex_api::proto::glidex::api::v1::ErrorDetails::decode_from_slice(&b).unwrap();
            serde_json::from_str(&d.json).unwrap()
        })
        .unwrap_or(Value::Null);
    (reason, details)
}

/// The old cancel routes of a migration and the actions it refuses, with
/// its operation (spec/34-operations.md D21, D22, D9): while a migration
/// with an operation runs, stop, delete, place, `start --node` and a
/// migrate to another node answer `409 migrating` with `details.operation`,
/// over REST and RPC alike; one without an operation (below the feature
/// level, D23) answers `migrating` without it, and its cancel acts as
/// before. `POST /vms/{id}/migrate/cancel` and `CancelMigration` cancel
/// through the operation: answered as before plus the operation, asked
/// again (by either route) the same; before the switch it ends cancelled,
/// after it done. Each runner's cancel step and each end are audited once
/// as `system:migration`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migrations_old_cancel_routes_and_its_refusals_name_its_operation() {
    use glidex_control_plane::models::{InstanceRef, Migration, MigrationPhase};
    use glidex_control_plane::operations::State;
    let _one = serial().await;
    let (server, other) = server_and_agent().await;
    let agent = idle_agent(&server, "agent2").await;
    let server_id = server.manager.local_node_id();
    let agent_id = agent.manager.local_node_id();
    let other_id = other.manager.local_node_id();
    let mut ids = Vec::new();
    for name in ["via-rest", "via-rpc", "late", "old"] {
        let (s, v) = call(
            &server,
            "POST",
            "/vms",
            Some(vm_body(name, &server_id)),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        ids.push(vm_of(&v)["id"].as_str().unwrap().to_string());
    }
    for id in &ids {
        wait_for("the VMs placed", || async {
            server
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
    let (via_rest, via_rpc, late, old) = (&ids[0], &ids[1], &ids[2], &ids[3]);
    let placement = server
        .manager
        .get_vm(via_rest)
        .await
        .unwrap()
        .status
        .placement
        .unwrap();
    let start = |id: &str| {
        let mut p = placement.clone();
        p.node = agent_id.clone();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let m = Migration {
            target: agent_id.clone(),
            phase: MigrationPhase::Preparing,
            started_at: now,
            updated_at: now,
            downtime_ms: 300,
            placement: Some(p),
            ..Default::default()
        };
        let (mgr, id, node) = (server.manager.clone(), id.to_string(), agent_id.clone());
        async move {
            mgr.__start_migration_for_tests(&id, Some(&node), m, "user:test")
                .await
                .unwrap()
                .operation
                .map(|(o, _)| o.meta.id)
        }
    };
    let phase = |mgr: Arc<VmManager>, id: String| async move {
        mgr.get_vm(&id)
            .await
            .ok()
            .and_then(|v| v.status.migration)
            .map(|m| m.phase)
    };
    // The target lets go of a cancelled migration, and the source fails it.
    let let_go = |id: String| {
        let (server, agent) = (server.manager.clone(), agent.manager.clone());
        async move {
            wait_for("the target to see Cancelling", || async {
                phase(agent.clone(), id.clone()).await == Some(MigrationPhase::Cancelling)
            })
            .await;
            target_writes(&agent, &id, "the target's release", |m| {
                m.target_released = true
            })
            .await;
            wait_for("the source to see the release", || async {
                server
                    .get_vm(&id)
                    .await
                    .unwrap()
                    .status
                    .migration
                    .is_some_and(|m| m.target_released)
            })
            .await;
            server
                .write_migration(&id, |m| m.phase = MigrationPhase::Failed)
                .await
                .unwrap();
        }
    };
    let ended = |id: String| {
        let server = &server;
        async move {
            wait_for("the operation's end", || async {
                !operation(server, &id).running()
            })
            .await;
            operation(server, &id)
        }
    };
    // Each action refused while `vm` migrates, over REST then RPC:
    // `migrating`, with `operation` in its details when there is one.
    let refused = |vm: String, op: Option<String>| {
        let (server, other_id) = (&server, other_id.clone());
        async move {
            let want = op.map_or(Value::Null, |o| json!({ "operation": o }));
            let rest: [(&str, String, Option<Value>); 5] = [
                ("POST", format!("/vms/{vm}/stop"), Some(json!({}))),
                ("DELETE", format!("/vms/{vm}"), None),
                (
                    "POST",
                    format!("/vms/{vm}/place"),
                    Some(json!({ "node": other_id })),
                ),
                (
                    "POST",
                    format!("/vms/{vm}/start?node={other_id}"),
                    Some(json!({})),
                ),
                (
                    "POST",
                    format!("/vms/{vm}/migrate"),
                    Some(json!({ "node": other_id })),
                ),
            ];
            for (method, uri, body) in rest {
                let (s, v) = call(server, method, &uri, body, &[]).await;
                assert_eq!(s, StatusCode::CONFLICT, "{method} {uri}: {v}");
                assert_eq!(v["error"], "migrating", "{method} {uri}: {v}");
                assert_eq!(v["details"], want, "{method} {uri}: {v}");
            }
            for (rpc, body) in [
                ("StopVm", json!({ "id": vm })),
                ("DeleteVm", json!({ "id": vm })),
                ("PlaceVm", json!({ "id": vm, "node": other_id })),
                ("StartVm", json!({ "id": vm, "node": other_id })),
                ("MigrateVm", json!({ "id": vm, "node": other_id })),
            ] {
                let (_, v) = call(
                    server,
                    "POST",
                    &format!("/glidex.vm.v1.VmService/{rpc}"),
                    Some(body),
                    &[],
                )
                .await;
                assert_eq!(v["code"], "failed_precondition", "{rpc}: {v}");
                let (reason, details) = connect_error(&v);
                assert_eq!(reason.as_deref(), Some("migrating"), "{rpc}: {v}");
                assert_eq!(details, want, "{rpc}: {v}");
            }
        }
    };

    // Below the feature level: no operation, so `migrating` names none,
    // and the old route cancels as before, answering no operation (D23).
    set_feature_level(&server, 2).await;
    assert_eq!(start(old).await, None);
    refused(old.clone(), None).await;
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{old}/migrate/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        vm_of(&v)["migration"]["phase"],
        "MIGRATION_PHASE_CANCELLING"
    );
    assert!(v["operation"].is_null(), "{v}");
    let_go(old.clone()).await;
    set_feature_level(&server, glidex_control_plane::node::FEATURE_LEVEL).await;
    wait_for("the feature level to come back", || async {
        server.manager.operations_supported()
    })
    .await;

    // With an operation: every refusal names it.
    let op1 = start(via_rest).await.expect("an operation");
    refused(via_rest.clone(), Some(op1.clone())).await;

    // The REST alias before the switch: Cancelling, as before, and the
    // operation asked to stop.
    wait_for("the target to see the record", || async {
        phase(agent.manager.clone(), via_rest.clone()).await == Some(MigrationPhase::Preparing)
    })
    .await;
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{via_rest}/migrate/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        vm_of(&v)["migration"]["phase"],
        "MIGRATION_PHASE_CANCELLING",
        "{v}"
    );
    assert_eq!(v["operation"]["id"], op1.as_str(), "{v}");
    let by = v["operation"]["cancel_requested_by"].clone();
    assert!(by.is_string(), "{v}");
    // Asked again, through either route: the same.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{via_rest}/migrate/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["operation"]["id"], op1.as_str(), "{v}");
    assert_eq!(v["operation"]["cancel_requested_by"], by, "{v}");
    let (s, v) = call(
        &server,
        "POST",
        &format!("/operations/{op1}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    wait_for("the runner to have asked", || async {
        operation(&server, &op1).status.cursor == b"stop-asked"
    })
    .await;
    let_go(via_rest.clone()).await;
    let o = ended(op1.clone()).await;
    assert_eq!(o.status.state, State::Cancelled, "{o:?}");
    // Nothing migrates now: as before.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{via_rest}/migrate/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("not_migrating")),
        "{v}"
    );

    // The RPC alias before the switch: the same.
    let op2 = start(via_rpc).await.expect("an operation");
    let (s, v) = call(
        &server,
        "POST",
        "/glidex.vm.v1.VmService/CancelMigration",
        Some(json!({ "id": via_rpc })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        vm_of(&v)["migration"]["phase"],
        "MIGRATION_PHASE_CANCELLING",
        "{v}"
    );
    assert_eq!(v["operation"]["id"], op2.as_str(), "{v}");
    let_go(via_rpc.clone()).await;
    let o = ended(op2.clone()).await;
    assert_eq!(o.status.state, State::Cancelled, "{o:?}");
    let (_, v) = call(
        &server,
        "POST",
        "/glidex.vm.v1.VmService/CancelMigration",
        Some(json!({ "id": via_rpc })),
        &[],
    )
    .await;
    assert_eq!(connect_error(&v).0.as_deref(), Some("not_migrating"), "{v}");

    // After the switch: not cancelled, as before, and the operation ends
    // done with the commit.
    let op3 = start(late).await.expect("an operation");
    wait_for("the target to see the record", || async {
        phase(agent.manager.clone(), late.clone()).await == Some(MigrationPhase::Preparing)
    })
    .await;
    target_writes(&agent.manager, late, "the target's ready", |m| {
        m.phase = MigrationPhase::Copying
    })
    .await;
    server
        .manager
        .write_migration(late, |m| {
            m.sent = true;
            m.phase = MigrationPhase::Switching;
        })
        .await
        .unwrap();
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{late}/migrate/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        vm_of(&v)["migration"]["phase"],
        "MIGRATION_PHASE_SWITCHING",
        "{v}"
    );
    assert_eq!(v["operation"]["id"], op3.as_str(), "{v}");
    wait_for("the runner to have asked", || async {
        operation(&server, &op3).status.cursor == b"stop-asked"
    })
    .await;
    let received: InstanceRef = serde_json::from_value(json!({
        "instance_id": "received-1", "runner": { "kind": "detached" }, "boot_id": "b",
        "launched_generation": 1, "launched_at": 5,
    }))
    .unwrap();
    wait_for("the target to see Switching", || async {
        phase(agent.manager.clone(), late.clone()).await == Some(MigrationPhase::Switching)
    })
    .await;
    target_writes(&agent.manager, late, "the target's received", |m| {
        m.received = Some(received.clone())
    })
    .await;
    server
        .manager
        .write_migration(late, |m| m.source_released = true)
        .await
        .unwrap();
    let o = ended(op3.clone()).await;
    assert_eq!(o.status.state, State::Done, "{o:?}");

    // The audit: each runner's cancel and each end once, as the
    // migration's controller, with who started it and who cancelled.
    // (Requests aren't audited here, where authentication is off: their
    // lines are `operation_tests`'.)
    for op in [&op1, &op2, &op3] {
        wait_for("the end's audit line", || async {
            !op_ends(&server, op).is_empty()
        })
        .await;
    }
    let db = server.manager.database();
    let txn = db.begin_read().unwrap();
    let t = txn
        .open_table(glidex_control_plane::store::TableId::Audit.definition())
        .unwrap();
    let audit: Vec<Value> = t
        .iter()
        .unwrap()
        .map(|r| serde_json::from_slice::<Value>(r.unwrap().1.value()).unwrap())
        .collect();
    for (op, vm, end) in [
        (&op1, via_rest, "cancelled"),
        (&op2, via_rpc, "cancelled"),
        (&op3, late, "done"),
    ] {
        let of = |e: &&Value| e["details"]["operation"] == op.as_str();
        for (step, n) in [("cancel", 1), ("end", 1)] {
            let lines: Vec<&Value> = audit
                .iter()
                .filter(of)
                .filter(|e| e["details"]["step"] == step)
                .collect();
            assert_eq!(lines.len(), n, "{op} {step}: {lines:?}");
            let l = lines[0];
            assert_eq!(l["principal"], json!({ "system": "migration" }), "{l}");
            assert_eq!(l["action"], "migrateVm", "{l}");
            assert_eq!(l["target"], format!("vm:{vm}"), "{l}");
            assert_eq!(l["details"]["started_by"], "user:test", "{l}");
            assert_eq!(l["details"]["cancelled_by"], by, "{l}");
        }
        let e = audit
            .iter()
            .filter(of)
            .find(|e| e["details"]["step"] == "end")
            .unwrap();
        assert_eq!(e["details"]["state"], end, "{e}");
    }
}

/// Points `GLIDEX_VM_SHIM` at the workspace's built shim, for tests that
/// run real shims. Cargo may put a test binary deep under `target/`
/// (`target/debug/build/<crate>/<hash>/out/`), so the runner's own search
/// next to the executable doesn't find it there: this looks in each
/// directory above. Without a shim or `/usr/bin/python3` the test is
/// skipped, except on CI (`CI` set), where it fails.
fn shim_for_tests() -> bool {
    let found = std::env::var_os("GLIDEX_VM_SHIM")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let exe = std::env::current_exe().ok()?;
            exe.ancestors()
                .skip(1)
                .map(|d| d.join("glidex-vm-shim"))
                .find(|p| p.is_file())
        });
    let python = std::path::Path::new("/usr/bin/python3").exists();
    match (found, python) {
        (Some(shim), true) => {
            // SAFETY: the cluster tests run one at a time (`serial`).
            unsafe { std::env::set_var("GLIDEX_VM_SHIM", shim) };
            true
        }
        _ if std::env::var_os("CI").is_some() => {
            panic!("needs /usr/bin/python3 and a built glidex-vm-shim (cargo build first)")
        }
        _ => {
            eprintln!("skipped: needs /usr/bin/python3 and a built glidex-vm-shim");
            false
        }
    }
}

/// A stand-in Cloud Hypervisor for a migration's target: its API answers
/// `vmm.ping`, and `vm.receive-migration` listens on the receiver URL's
/// socket and answers when the "source" there says how it ended (`ok`, or
/// why not). Everything else has no VM.
const FAKE_RECEIVER: &str = r#"#!/usr/bin/python3
import json, os, socket, sys, threading
path = [a for a in sys.argv if a.startswith("path=")][0][len("path="):]
def answer(c, code, body=b""):
    reason = {200: "OK", 204: "No Content", 500: "Internal Server Error"}[code]
    c.sendall(b"HTTP/1.1 %d %s\r\nContent-Length: %d\r\n\r\n" % (code, reason.encode(), len(body)) + body)
def serve(c):
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = c.recv(4096)
        if not chunk:
            return
        data += chunk
    head, body = data.split(b"\r\n\r\n", 1)
    lines = head.decode().split("\r\n")
    n = 0
    for l in lines[1:]:
        if l.lower().startswith("content-length:"):
            n = int(l.split(":")[1])
    while len(body) < n:
        body += c.recv(4096)
    url = lines[0].split()[1]
    if url.endswith("/vmm.ping"):
        answer(c, 200, b"{}")
    elif url.endswith("/vmm.shutdown"):
        answer(c, 204)
        os._exit(0)
    elif url.endswith("/vm.receive-migration"):
        where = json.loads(body)["receiver_url"][len("unix:"):]
        m = socket.socket(socket.AF_UNIX)
        m.bind(where)
        m.listen(1)
        src, _ = m.accept()
        said = src.makefile().readline().strip()
        answer(c, 204) if said == "ok" else answer(c, 500, said.encode())
    else:
        answer(c, 500, b"no VM")
    c.close()
s = socket.socket(socket.AF_UNIX)
s.bind(path)
s.listen(8)
while True:
    c, _ = s.accept()
    threading.Thread(target=serve, args=(c,), daemon=True).start()
"#;

/// A migration's target (spec/32-live-migration.md §4, task 5): it starts
/// a shim receiving the guest and writes `Copying`; when the guest runs
/// there it writes `received`, and the leader commits, after which the
/// target's own controller has the instance. After a cancel it stops the
/// receiving shim, removes what it prepared and writes `target_released`.
/// The source here is an agent whose controllers don't run, and the test
/// plays its part. A receiving shim whose migration record went without
/// the target's release is let go of too (decision 22).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_migrations_target_receives_the_guest_or_lets_go() {
    use glidex_control_plane::models::{Migration, MigrationPhase};
    use std::os::unix::fs::PermissionsExt;
    let _one = serial().await;
    if !shim_for_tests() {
        return;
    }
    // The server is the target: the nodes here share one runtime
    // directory, so another node running its controllers would take the
    // target's receiving shims for leftovers and let go of them
    // mid-migration (#820).
    let server = lone_server().await;
    let target = &server;
    let source = idle_agent(&server, "agent2").await;
    let source_id = source.manager.local_node_id();
    let target_id = target.manager.local_node_id();

    // The stand-in, first on PATH, and allowed to the shim.
    let bin = tempfile::tempdir().unwrap();
    let ch = bin.path().join("cloud-hypervisor");
    std::fs::write(&ch, FAKE_RECEIVER).unwrap();
    std::fs::set_permissions(&ch, std::fs::Permissions::from_mode(0o755)).unwrap();
    let pylon = bin.path().join("pylon");
    std::fs::copy(&ch, &pylon).unwrap();
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let joined = std::env::join_paths(
        std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&old_path)),
    )
    .unwrap();
    // SAFETY: the cluster tests run one at a time (`serial`).
    unsafe {
        std::env::set_var("PATH", &joined);
        std::env::set_var(
            "GLIDEX_VM_SHIM_ALLOW",
            std::env::join_paths([&ch, &pylon]).unwrap(),
        );
        std::env::remove_var("INVOCATION_ID");
    }

    // The source runs Pylon VMs, whatever this host has.
    let nodes = glidex_control_plane::node::NodeStore::new(server.manager.database());
    let mut n = nodes.get(&source_id).unwrap().unwrap();
    n.status.features.pylond = true;
    n.status.features.hypervisors = vec!["cloudhypervisor".into(), "pylon".into()];
    nodes.put(&n).unwrap();

    let mut ids = Vec::new();
    for name in ["received", "abandoned", "left", "pylon"] {
        let mut body = vm_body(name, &source_id);
        if name == "pylon" {
            body["hypervisor"] = json!("HYPERVISOR_PYLON");
        }
        let (s, v) = call(&server, "POST", "/vms", Some(body), &[]).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        ids.push(vm_of(&v)["id"].as_str().unwrap().to_string());
    }
    let (id, other, left) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
    let pylon_vm = ids[3].clone();
    for id in [&id, &other, &left, &pylon_vm] {
        wait_for("the VM placed", || async {
            server
                .manager
                .get_vm(id)
                .await
                .unwrap()
                .status
                .placement
                .is_some()
        })
        .await;
        let mut p = server
            .manager
            .get_vm(id)
            .await
            .unwrap()
            .status
            .placement
            .unwrap();
        p.node = target_id.clone();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        server
            .manager
            .__set_migration_for_tests(
                id,
                Some(Migration {
                    target: target_id.clone(),
                    phase: MigrationPhase::Preparing,
                    started_at: now,
                    updated_at: now,
                    downtime_ms: 300,
                    placement: Some(p),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
    }
    let record = |id: String| {
        let m = server.manager.clone();
        async move { m.get_vm(&id).await.unwrap().status.migration }
    };
    for id in [&id, &other, &left, &pylon_vm] {
        wait_for("the target ready", || async {
            record(id.clone())
                .await
                .is_some_and(|m| m.phase == MigrationPhase::Copying)
        })
        .await;
    }
    let paths = glidex_control_plane::paths::vm_paths(&id);
    let launch = glidex_vm_shim::launch::LaunchFile::read(&paths.launch).unwrap();
    assert!(launch.receive.is_some(), "a receiving launch file");
    assert!(launch.argv[0].ends_with("/cloud-hypervisor"), "{launch:?}");
    // A Pylon VM's target receives with Pylon's own VMM (decision 29).
    let pylon_paths = glidex_control_plane::paths::vm_paths(&pylon_vm);
    let l = glidex_vm_shim::launch::LaunchFile::read(&pylon_paths.launch).unwrap();
    assert!(
        l.receive.is_some() && l.argv[0].ends_with("/pylon"),
        "{l:?}"
    );

    // The source's guest arrives.
    {
        use std::io::Write;
        let mut c = std::os::unix::net::UnixStream::connect(&paths.migration_socket).unwrap();
        writeln!(c, "ok").unwrap();
    }
    wait_for("the target's received", || async {
        record(id.clone())
            .await
            .is_some_and(|m| m.received.is_some())
    })
    .await;
    let got = record(id.clone()).await.unwrap().received.unwrap();
    assert_eq!(got.instance_id, launch.instance_id);
    server
        .manager
        .write_migration(&id, |m| {
            m.sent = true;
            m.phase = MigrationPhase::Switching;
            m.source_released = true;
        })
        .await
        .unwrap();
    wait_for(
        "the commit, and the target's controller keeping the guest",
        || async {
            let vm = target.manager.get_vm(&id).await.unwrap();
            vm.status.migration.is_none()
                && vm.status.placement.as_ref().map(|p| p.node.as_str()) == Some(target_id.as_str())
                && vm.status.instance.as_ref().map(|i| i.instance_id.as_str())
                    == Some(launch.instance_id.as_str())
        },
    )
    .await;

    // The other, and the Pylon VM: cancelled while the target receives.
    for other in [&other, &pylon_vm] {
        let (s, v) = call(
            &server,
            "POST",
            &format!("/vms/{other}/migrate/cancel"),
            None,
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        wait_for("the target's release", || async {
            record(other.clone())
                .await
                .is_some_and(|m| m.target_released)
        })
        .await;
        let other_paths = glidex_control_plane::paths::vm_paths(other);
        assert!(!other_paths.launch.exists(), "its launch file removed");
    }

    // The last: its record goes with the target still receiving, as when
    // the target's control plane was down at the end (M6). The target
    // lets go of its shim anyway, within its sweep's period.
    let left_paths = glidex_control_plane::paths::vm_paths(&left);
    let left_shim = glidex_vm_shim::state::InstanceFile::read(&left_paths.instance)
        .unwrap()
        .unwrap();
    server
        .manager
        .__set_migration_for_tests(&left, None)
        .await
        .unwrap();
    wait_for("the leftover receiver let go of", || async {
        !left_paths.launch.exists()
            && !glidex_vm_shim::util::same_process(left_shim.shim_pid, left_shim.shim_starttime)
                .unwrap_or(false)
    })
    .await;

    // Stop what still runs: the received guest's shim and stand-in.
    if let Ok(Some(f)) = glidex_vm_shim::state::InstanceFile::read(&paths.instance) {
        for pid in [Some(f.shim_pid), f.hypervisor_pid].into_iter().flatten() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
    // SAFETY: as above.
    unsafe {
        std::env::set_var("PATH", &old_path);
        std::env::remove_var("GLIDEX_VM_SHIM_ALLOW");
    }
}

/// A stand-in Cloud Hypervisor running a guest, for a migration's source:
/// it answers the shim and the controller, and `vm.send-migration` answers
/// at once, then connects to the destination, sends a line of "guest" and
/// exits when the other end answers `ok` (the guest has left), as v55's
/// does. `vm.cancel-migration` drops the connection, keeping the guest.
const FAKE_SENDER: &str = r#"#!/usr/bin/python3
import json, os, socket, sys, threading
path = [a for a in sys.argv if a.startswith("path=")][0][len("path="):]
conns = []
def answer(c, code, body=b""):
    reason = {200: "OK", 204: "No Content", 500: "Internal Server Error"}[code]
    c.sendall(b"HTTP/1.1 %d %s\r\nContent-Length: %d\r\n\r\n" % (code, reason.encode(), len(body)) + body)
def send(where):
    d = socket.socket(socket.AF_UNIX)
    d.connect(where)
    conns.append(d)
    d.sendall(b"guest\n")
    said = d.makefile().readline().strip()
    if said == "ok":
        os._exit(0)
def serve(c):
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = c.recv(4096)
        if not chunk:
            return
        data += chunk
    head, body = data.split(b"\r\n\r\n", 1)
    lines = head.decode().split("\r\n")
    n = 0
    for l in lines[1:]:
        if l.lower().startswith("content-length:"):
            n = int(l.split(":")[1])
    while len(body) < n:
        body += c.recv(4096)
    url = lines[0].split()[1]
    if url.endswith("/vmm.ping"):
        answer(c, 200, b"{}")
    elif url.endswith("/vm.info"):
        answer(c, 200, b'{"state": "Running", "config": {}}')
    elif url.endswith("/vm.send-migration"):
        where = json.loads(body)["destination_url"][len("unix:"):]
        answer(c, 204)
        threading.Thread(target=send, args=(where,), daemon=True).start()
    elif url.endswith("/vm.cancel-migration"):
        answer(c, 204)
        for d in conns:
            d.shutdown(socket.SHUT_RDWR)
            d.close()
        conns.clear()
    elif url.endswith("/vmm.shutdown") or url.endswith("/vm.shutdown") or url.endswith("/vm.power-button"):
        answer(c, 204)
        os._exit(0)
    else:
        answer(c, 500, b"not in the stand-in")
    c.close()
s = socket.socket(socket.AF_UNIX)
s.bind(path)
s.listen(8)
while True:
    c, _ = s.accept()
    threading.Thread(target=serve, args=(c,), daemon=True).start()
"#;

/// A migration's source (spec/32-live-migration.md §4, task 6): with a
/// running guest (the real shim, a stand-in Cloud Hypervisor), it sends
/// over the relay once the target is ready; when its hypervisor exits it
/// writes `sent`, and once the target has the guest it lets go, and the
/// leader commits. A cancel mid-copy asks Cloud Hypervisor to cancel, the
/// guest stays, and after the target's release the source fails the
/// migration. The target here is an agent whose controllers don't run,
/// and the test plays its part.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_migrations_source_sends_the_guest_or_keeps_it() {
    use glidex_control_plane::models::{InstanceRef, Migration, MigrationPhase};
    use std::io::{BufRead, Write};
    use std::os::unix::fs::PermissionsExt;
    let _one = serial().await;
    if !shim_for_tests() {
        return;
    }
    let bin = tempfile::tempdir().unwrap();
    let ch = bin.path().join("cloud-hypervisor");
    std::fs::write(&ch, FAKE_SENDER).unwrap();
    std::fs::set_permissions(&ch, std::fs::Permissions::from_mode(0o755)).unwrap();
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let joined = std::env::join_paths(
        std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&old_path)),
    )
    .unwrap();
    // SAFETY: the cluster tests run one at a time (`serial`).
    unsafe {
        std::env::set_var("PATH", &joined);
        std::env::set_var("GLIDEX_VM_SHIM_ALLOW", &ch);
        std::env::remove_var("INVOCATION_ID");
        // No LVM here: a host's own glidex-stord isn't this test's.
        std::env::set_var("GLIDEX_STORD_SOCKET", bin.path().join("no-stord.sock"));
    }
    let (server, source) = server_and_agent().await;
    let target = idle_agent(&server, "agent2").await;
    let source_id = source.manager.local_node_id();
    let target_id = target.manager.local_node_id();

    let mut ids = Vec::new();
    for name in ["sent", "kept"] {
        let (s, v) = call(
            &server,
            "POST",
            "/vms",
            Some(vm_body(name, &source_id)),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        ids.push(vm_of(&v)["id"].as_str().unwrap().to_string());
    }
    let (id, other) = (ids[0].clone(), ids[1].clone());
    let record = |id: String| {
        let m = server.manager.clone();
        async move { m.get_vm(&id).await.unwrap().status.migration }
    };
    let running = |id: String| {
        let m = server.manager.clone();
        async move {
            m.get_vm(&id).await.unwrap().status.phase
                == glidex_control_plane::models::VmPhase::Running
        }
    };
    for id in [&id, &other] {
        let (s, v) = call(
            &server,
            "POST",
            &format!("/vms/{id}/start"),
            Some(json!({})),
            &[],
        )
        .await;
        assert!(s.is_success(), "{s} {v}");
    }
    for id in [&id, &other] {
        wait_for("the guest running on the source", || running(id.clone())).await;
        let mut p = server
            .manager
            .get_vm(id)
            .await
            .unwrap()
            .status
            .placement
            .unwrap();
        p.node = target_id.clone();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        server
            .manager
            .__set_migration_for_tests(
                id,
                Some(Migration {
                    target: target_id.clone(),
                    phase: MigrationPhase::Preparing,
                    started_at: now,
                    updated_at: now,
                    downtime_ms: 300,
                    placement: Some(p),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
    }
    // The target's receiving end, and its ready.
    let receive = |id: &str| {
        let sock = glidex_control_plane::paths::vm_paths(id).migration_socket;
        glidex_control_plane::paths::ensure_vm_dir(id).unwrap();
        let _ = std::fs::remove_file(&sock);
        std::os::unix::net::UnixListener::bind(&sock).unwrap()
    };
    let (here, kept_here) = (receive(&id), receive(&other));
    for id in [&id, &other] {
        wait_for("the target to see the record", || async {
            target
                .manager
                .get_vm(id)
                .await
                .ok()
                .and_then(|v| v.status.migration)
                .is_some()
        })
        .await;
        target_writes(&target.manager, id, "the target's ready", |m| {
            m.phase = MigrationPhase::Copying
        })
        .await;
    }

    // The guest arrives, and the target says so.
    let (mut c, _) = tokio::task::spawn_blocking(move || here.accept().unwrap())
        .await
        .unwrap();
    let mut got = String::new();
    std::io::BufReader::new(c.try_clone().unwrap())
        .read_line(&mut got)
        .unwrap();
    assert_eq!(got, "guest\n");
    writeln!(c, "ok").unwrap();
    wait_for("the source's sent", || async {
        record(id.clone())
            .await
            .is_some_and(|m| m.sent && m.phase == MigrationPhase::Switching)
    })
    .await;
    let inst: InstanceRef = serde_json::from_value(json!({
        "instance_id": "received-1", "runner": { "kind": "detached" }, "boot_id": "b",
        "launched_generation": 1, "launched_at": 5,
    }))
    .unwrap();
    wait_for("the target to see Switching", || async {
        target
            .manager
            .get_vm(&id)
            .await
            .unwrap()
            .status
            .migration
            .is_some_and(|m| m.sent)
    })
    .await;
    target_writes(&target.manager, &id, "the target's received", |m| {
        m.received = Some(inst.clone())
    })
    .await;
    wait_for("the source's release and the commit", || async {
        let vm = server.manager.get_vm(&id).await.unwrap();
        vm.status.migration.is_none()
            && vm.status.placement.as_ref().map(|p| p.node.as_str()) == Some(target_id.as_str())
    })
    .await;
    let (_, ev) = call(&server, "GET", &format!("/vms/{id}/events"), None, &[]).await;
    assert!(ev.to_string().contains("Migrated"), "{ev}");

    // The other: cancelled while copying; the guest stays.
    let (c, _) = tokio::task::spawn_blocking(move || kept_here.accept().unwrap())
        .await
        .unwrap();
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{other}/migrate/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    drop(c);
    wait_for("the target to see Cancelling", || async {
        target
            .manager
            .get_vm(&other)
            .await
            .unwrap()
            .status
            .migration
            .is_some_and(|m| m.phase == MigrationPhase::Cancelling)
    })
    .await;
    target_writes(&target.manager, &other, "the target's release", |m| {
        m.target_released = true
    })
    .await;
    wait_for("the source to fail it", || async {
        record(other.clone())
            .await
            .is_some_and(|m| m.phase == MigrationPhase::Failed)
    })
    .await;
    let m = record(other.clone()).await.unwrap();
    assert!(!m.sent, "{m:?}");
    assert!(m.reason.starts_with("cancelled by"), "{m:?}");
    wait_for("the guest still running on the source", || {
        running(other.clone())
    })
    .await;
    let vm = server.manager.get_vm(&other).await.unwrap();
    assert_eq!(vm.status.placement.unwrap().node, source_id);

    // Stop it.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{other}/stop"),
        Some(json!({})),
        &[],
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("the kept guest stopped", || async {
        server.manager.get_vm(&other).await.unwrap().status.phase
            == glidex_control_plane::models::VmPhase::Stopped
    })
    .await;
    // SAFETY: as above.
    unsafe {
        std::env::set_var("PATH", &old_path);
        std::env::remove_var("GLIDEX_VM_SHIM_ALLOW");
        std::env::remove_var("GLIDEX_STORD_SOCKET");
    }
}

/// A migration's relay (spec/32-live-migration.md §6): the source's
/// control plane takes the sending hypervisor's connection and streams it
/// over the peer connection to the target, which joins it to its
/// receiving hypervisor's `migration.sock`; both ways, bytes unread. The
/// target refuses a stream for a VM not migrating to it, or not copying,
/// and says so when nothing receives there. The target's controllers
/// don't run: the test sets each phase, which its own loop would move on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_migrations_stream_is_relayed_to_its_target_while_copying() {
    use glidex_control_plane::controller::migration::stream_path;
    use glidex_control_plane::models::{Migration, MigrationPhase};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _one = serial().await;
    let (server, _other) = server_and_agent().await;
    let agent = idle_agent(&server, "agent2").await;
    let server_id = server.manager.local_node_id();
    let agent_id = agent.manager.local_node_id();
    let (s, v) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_body("migrant", &server_id)),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = vm_of(&v)["id"].as_str().unwrap().to_string();
    // Stamped now: the server's leader loop runs, and would cancel a
    // `Preparing` record older than `PREPARE_SECS` before the agent's copy
    // shows it (glidex#660).
    let record = |phase| {
        let now = glidex_control_plane::tenancy::now();
        Migration {
            target: agent_id.clone(),
            phase,
            started_at: now,
            updated_at: now,
            ..Default::default()
        }
    };
    let tmp = tempfile::tempdir().unwrap();
    let source_sock = tmp.path().join("source-migration.sock");
    let listen = || {
        let _ = std::fs::remove_file(&source_sock);
        tokio::net::UnixListener::bind(&source_sock).unwrap()
    };
    let to_agent = glidex_control_plane::cluster::net::Target::node(agent_id.clone(), agent.addr);
    let open = || {
        let (c, to, path) = (cluster(&server), to_agent.clone(), stream_path(&id));
        async move { c.client.upgrade(to, &path).await.map(|_| ()) }
    };
    let agent_sees = |phase: Option<MigrationPhase>| {
        let (agent, id) = (&agent, id.clone());
        async move {
            agent
                .manager
                .get_vm(&id)
                .await
                .is_ok_and(|v| v.status.migration.map(|m| m.phase) == phase)
        }
    };

    // Not migrating: neither end relays.
    let err = server
        .manager
        .relay_migration(&id, listen(), Default::default())
        .await
        .unwrap_err();
    assert!(err.contains("isn't migrating"), "{err}");
    let err = open().await.expect_err("refused").to_string();
    assert!(err.contains("409"), "{err}");

    // Preparing: not yet.
    server
        .manager
        .__set_migration_for_tests(&id, Some(record(MigrationPhase::Preparing)))
        .await
        .unwrap();
    wait_for("the agent's copy", || {
        agent_sees(Some(MigrationPhase::Preparing))
    })
    .await;
    let err = server
        .manager
        .relay_migration(&id, listen(), Default::default())
        .await
        .unwrap_err();
    assert!(err.contains("isn't copying"), "{err}");
    let err = open().await.expect_err("refused").to_string();
    assert!(err.contains("409"), "{err}");

    // Copying, but no hypervisor receives on the target.
    server
        .manager
        .__set_migration_for_tests(&id, Some(record(MigrationPhase::Copying)))
        .await
        .unwrap();
    wait_for("the agent's copy", || {
        agent_sees(Some(MigrationPhase::Copying))
    })
    .await;
    let target_sock = glidex_control_plane::paths::vm_paths(&id).migration_socket;
    glidex_control_plane::paths::ensure_vm_dir(&id).unwrap();
    let _ = std::fs::remove_file(&target_sock);
    let err = open().await.expect_err("refused").to_string();
    assert!(err.contains("503"), "{err}");

    // Copying, received: the bytes go through both ways.
    let receiver = tokio::net::UnixListener::bind(&target_sock).unwrap();
    let received = tokio::spawn(async move {
        let (mut c, _) = receiver.accept().await.unwrap();
        let mut got = Vec::new();
        c.read_to_end(&mut got).await.unwrap();
        c.write_all(b"ok").await.unwrap();
        c.shutdown().await.unwrap();
        got
    });
    let carried = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let relay = {
        let (m, id, l, c) = (
            server.manager.clone(),
            id.clone(),
            listen(),
            carried.clone(),
        );
        tokio::spawn(async move { m.relay_migration(&id, l, c).await })
    };
    let mut sender = tokio::net::UnixStream::connect(&source_sock).await.unwrap();
    sender.write_all(b"memory pages").await.unwrap();
    sender.shutdown().await.unwrap();
    let mut answer = Vec::new();
    sender.read_to_end(&mut answer).await.unwrap();
    assert_eq!(answer, b"ok");
    assert_eq!(received.await.unwrap(), b"memory pages");
    let relayed = relay.await.unwrap().unwrap();
    assert_eq!((relayed.to_target, relayed.from_target), (12, 2));
    // The send's progress (spec/32-live-migration.md §14): what it carried
    // to the target, counted as it went.
    assert_eq!(carried.load(std::sync::atomic::Ordering::Relaxed), 12);
    let _ = std::fs::remove_file(&target_sock);
}

/// A VM whose disks are on a shared datastore is placed again: when
/// stopped, on another node; when its node is forgotten (Lost), on one that
/// is left. One with a node-local disk can't go (spec/24-storage.md S10).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_vm_on_shared_disks_is_placed_again_when_stopped_or_lost() {
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent().await;
    let server_id = server.manager.local_node_id();
    let dir = root.join(format!("nfs-move-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&dir).unwrap();
    let body = json!({ "name": "nfs-move", "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
        if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        break;
    }
    // The home of VM folders is a shared directory here, not each node's own
    // (spec/39-vm-folders.md D17).
    let own = root.join(format!("own-{}", uuid::Uuid::new_v4().simple()));
    let own = json!({ "name": "own", "path": own, "driver": "DATASTORE_DRIVER_DIR", "default_for_vms": true });
    let (s, v) = call(&server, "POST", "/datastores", Some(own), &[]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["message"].as_str().unwrap().contains("shared-dir"), "{v}");
    let (s, v) = call(
        &server,
        "PATCH",
        "/datastores/nfs-move",
        Some(json!({ "default_for_vms": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["datastore"]["default_for_vms"], true, "{v}");
    // Unset again: the VMs here have files that don't exist, which a folder
    // couldn't copy.
    let (s, v) = call(
        &server,
        "PATCH",
        "/datastores/nfs-move",
        Some(json!({ "default_for_vms": false })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    wait_for("both nodes reaching it", || async {
        let (_, v) = call(&server, "GET", "/datastores/nfs-move", None, &[]).await;
        v["datastore"]["node_status"]
            .as_array()
            .is_some_and(|r| r.len() == 2 && r.iter().all(|r| r["reachable"] == true))
    })
    .await;
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let disk = |name: &str, store: &str| json!({ "name": name, "project": project, "size_gib": 1, "datastore": store });
    let (s, d) = call(&server, "POST", "/disks", Some(disk("mv", "nfs-move")), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    let disk_id = d["disk"]["id"].as_str().unwrap().to_string();
    disk_created(&server, &disk_id).await;
    // A VM on the agent, never started, with the shared disk and no
    // host-path root.
    let vm_req = |name: &str, disks: Value| {
        json!({ "name": name, "vcpu_count": 1, "mem_size_mib": 256, "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
                "kernel_image_path": "/path/to/vmlinux", "root_disk": disks[0], "node": "agent1" })
    };
    let (s, v) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_req("mover", json!(["mv"]))),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = vm_of(&v)["id"].as_str().unwrap().to_string();
    assert_eq!(vm_of(&v)["node"], agent.manager.local_node_id().as_str());

    // Stopped: to the server (by name), its disk's worker with it.
    let server_name = server
        .manager
        .nodes()
        .get(&server_id)
        .unwrap()
        .unwrap()
        .spec
        .name;
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/place"),
        Some(json!({ "node": server_name })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(vm_of(&v)["node"], server_id.as_str(), "{v}");
    let d = server.manager.images().get_disk(&disk_id).unwrap();
    assert_eq!(d.worker.as_deref(), Some(server_id.as_str()), "{d:?}");

    // With no node to go to it waits, and an event says why.
    for n in [server_name.as_str(), "agent1"] {
        let (s, v) = call(&server, "POST", &format!("/nodes/{n}/drain"), None, &[]).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/place"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(vm_of(&v)["node"].is_null(), "{v}");
    let (_, ev) = call(&server, "GET", &format!("/vms/{id}/events"), None, &[]).await;
    let waits: Vec<&Value> = ev["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["reason"] == "Unschedulable")
        .collect();
    assert_eq!(waits.len(), 1, "{ev}");
    assert!(
        waits[0]["message"].as_str().unwrap().contains("draining"),
        "{ev}"
    );
    // The server first, so that it goes back there.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/nodes/{server_name}/undrain"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    wait_for("the VM back on the server", || async {
        let (_, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
        vm_of(&v)["node"] == server_id.as_str()
    })
    .await;
    let (s, v) = call(&server, "POST", "/nodes/agent1/undrain", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // A node-local disk can't go with its VM.
    let (s, d) = call(&server, "POST", "/disks", Some(disk("stuck", "local")), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    disk_created(&server, d["disk"]["id"].as_str().unwrap()).await;
    let (s, v) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_req("stuck-vm", json!(["stuck"]))),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let stuck = vm_of(&v)["id"].as_str().unwrap().to_string();
    let (s, e) = call(
        &server,
        "POST",
        &format!("/vms/{stuck}/place"),
        Some(json!({ "node": server_name })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
    assert!(e["message"].as_str().unwrap().contains("stuck"), "{e}");
    // Starting it on the server is refused the same way, and it stays
    // stopped on the agent (spec/32-live-migration.md LM0).
    let (s, e) = call(
        &server,
        "POST",
        &format!("/vms/{stuck}/start?node={server_name}&wait=0"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
    assert!(e["message"].as_str().unwrap().contains("stuck"), "{e}");
    let vm = server.manager.get_vm(&stuck).await.unwrap();
    assert_eq!(
        vm.spec.power,
        glidex_control_plane::models::PowerState::Stopped
    );
    assert_eq!(
        vm.status.placement.map(|p| p.node),
        Some(agent.manager.local_node_id())
    );

    // Started back on the agent in one step: placed there, then started
    // (spec/32-live-migration.md LM0). The test's hypervisor isn't real,
    // so only the placement and the desired power are checked.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/start?node=agent1&wait=0"),
        None,
        &[],
    )
    .await;
    assert!(s.is_success(), "{s}: {v}");
    let vm = server.manager.get_vm(&id).await.unwrap();
    assert_eq!(
        vm.spec.power,
        glidex_control_plane::models::PowerState::Running
    );
    assert_eq!(
        vm.status.placement.as_ref().map(|p| p.node.clone()),
        Some(agent.manager.local_node_id())
    );
    let d = server.manager.images().get_disk(&disk_id).unwrap();
    assert_eq!(
        d.worker.as_deref(),
        Some(agent.manager.local_node_id().as_str()),
        "{d:?}"
    );
    // Stopped again for what follows.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/stop?wait=0"),
        None,
        &[],
    )
    .await;
    assert!(s.is_success(), "{s}: {v}");
    wait_for("the VM to stop", || async {
        let vm = server.manager.get_vm(&id).await.unwrap();
        vm.status.instance.is_none()
            && matches!(
                vm.status.phase,
                glidex_control_plane::models::VmPhase::Stopped
                    | glidex_control_plane::models::VmPhase::Failed
            )
    })
    .await;

    // The agent is lost: forgotten, its VM Lost, and placed again on the
    // server.
    let (s, e) = call(&server, "DELETE", &format!("/vms/{stuck}"), None, &[]).await;
    assert!(s.is_success(), "{e}");
    cluster(&agent).stop().await;
    wait_for("the agent to be reported unreachable", || async {
        let (_, v) = call(&server, "GET", "/nodes", None, &[]).await;
        nodes_of(&v)
            .iter()
            .any(|n| n["spec"]["name"] == "agent1" && n["status"]["ready"] != READY)
    })
    .await;
    let (s, r) = call(
        &server,
        "POST",
        "/nodes/agent1/forget",
        Some(json!({ "fenced": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/place"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(vm_of(&v)["node"], server_id.as_str(), "{v}");
    let ready = vm_of(&v)["conditions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !ready.iter().any(|c| c["reason"] == "Lost"),
        "no longer Lost: {v}"
    );
}

/// A VM's folder (spec/39-vm-folders.md, VF1 task 2): made at create with
/// copies of the files given, used by whichever node runs the VM by that
/// node's own path, and removed with the VM.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_vms_files_follow_it_in_its_folder() {
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent().await;
    let server_id = server.manager.local_node_id();
    let agent_id = agent.manager.local_node_id();
    // One directory, which the agent has at a path of its own.
    let name = format!("nfs-vms-{}", uuid::Uuid::new_v4().simple());
    let dir = root.join(&name);
    let alias = root.join(format!("{name}-alias"));
    std::fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(&dir, &alias).unwrap();
    let body = json!({ "name": "nfs-vms", "path": dir, "driver": "DATASTORE_DRIVER_SHARED_DIR",
                       "node_paths": { "agent1": alias }, "default_for_vms": true });
    // Its disk elsewhere, to take only the folder away below.
    let disks = root.join(format!("{name}-disks"));
    std::fs::create_dir(&disks).unwrap();
    let disks =
        json!({ "name": "nfs-disks", "path": disks, "driver": "DATASTORE_DRIVER_SHARED_DIR" });
    for body in [body, disks] {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
            if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            assert_eq!(s, StatusCode::CREATED, "{v}");
            break;
        }
        let path = format!("/datastores/{}", body["name"].as_str().unwrap());
        wait_for("both nodes reaching it", || async {
            let (_, v) = call(&server, "GET", &path, None, &[]).await;
            v["datastore"]["node_status"]
                .as_array()
                .is_some_and(|r| r.len() == 2 && r.iter().all(|r| r["reachable"] == true))
        })
        .await;
    }
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let (s, d) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "fd", "project": project, "size_gib": 1, "datastore": "nfs-disks" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    disk_created(&server, d["disk"]["id"].as_str().unwrap()).await;

    let src = tempfile::TempDir::new().unwrap();
    for f in ["seed", "kernel", "initrd"] {
        std::fs::write(src.path().join(f), f).unwrap();
    }
    let req = json!({ "name": "filed", "vcpu_count": 1, "mem_size_mib": 256,
                      "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR", "root_disk": "fd", "node": "agent1",
                      "kernel_image_path": src.path().join("kernel"),
                      "initrd_path": src.path().join("initrd"),
                      "cloud_init_path": src.path().join("seed") });
    let vms = dir.join("vms");
    let folders = || std::fs::read_dir(&vms).map_or(0, |d| d.count());

    // A file that can't be read, or one too large: refused, leaving nothing.
    let big = src.path().join("big");
    std::fs::File::create(&big)
        .unwrap()
        .set_len((16 << 20) + 1)
        .unwrap();
    for (bad, why) in [
        (src.path().join("none"), "No such file"),
        (big, "over the limit of 16 MiB"),
    ] {
        let mut b = req.clone();
        b["cloud_init_path"] = json!(bad);
        let (s, e) = call(&server, "POST", "/vms", Some(b), &[]).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
        assert!(e["message"].as_str().unwrap().contains(why), "{e}");
        assert_eq!(folders(), 0);
    }
    // So does a create refused after the copies.
    let mut b = req.clone();
    b["root_disk"] = json!("no-such-disk");
    let (s, e) = call(&server, "POST", "/vms", Some(b), &[]).await;
    assert!(s.is_client_error(), "{s} {e}");
    assert_eq!(folders(), 0);

    // An uploaded seed needs the home (D17): refused without, saying how to
    // set one, and kept in the folder with.
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode("uploaded");
    let kernel = src.path().join("kernel");
    let upload = json!({ "name": "uploads", "vcpu_count": 1, "mem_size_mib": 64,
                         "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR", "kernel_image_path": kernel,
                         "rootfs_path": "/path/to/disk.raw", "cloud_init_seed": b64 });
    for home in [false, true] {
        let (s, v) = call(
            &server,
            "PATCH",
            "/datastores/nfs-vms",
            Some(json!({ "default_for_vms": home })),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let (s, v) = call(&server, "POST", "/vms", Some(upload.clone()), &[]).await;
        if !home {
            assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
            assert!(
                v["message"].as_str().unwrap().contains("--vm-folders"),
                "{v}"
            );
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{v}");
        let id = vm_of(&v)["id"].as_str().unwrap().to_string();
        let seed = vms.join(&id).join("seed.img");
        assert_eq!(std::fs::read_to_string(&seed).unwrap(), "uploaded");
        let (s, e) = call(&server, "DELETE", &format!("/vms/{id}"), None, &[]).await;
        assert!(s.is_success(), "{e}");
        wait_for("its folder to go", || async { folders() == 0 }).await;
    }

    let (s, v) = call(&server, "POST", "/vms", Some(req), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = vm_of(&v)["id"].as_str().unwrap().to_string();
    let folder = vms.join(&id);
    for (f, want) in [
        ("seed.img", "seed"),
        ("boot/kernel", "kernel"),
        ("boot/initrd", "initrd"),
    ] {
        assert_eq!(std::fs::read_to_string(folder.join(f)).unwrap(), want);
    }
    wait_for("the VM placed on the agent", || async {
        server.manager.get_vm(&id).await.is_ok_and(|vm| {
            vm.status.placement.as_ref().map(|p| p.node.as_str()) == Some(agent_id.as_str())
        })
    })
    .await;
    // What was given may go: the VM has its own.
    drop(src);

    // Started on the agent: the boot files by the agent's path, the seed a
    // copy of its own.
    let (s, v) = call(&server, "POST", &format!("/vms/{id}/start"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");
    let launch = wait_for_launch_file(&agent, &id).await;
    let argv: Vec<String> = serde_json::from_value(launch["argv"].clone()).unwrap();
    let argv = argv.join(" ");
    let theirs = alias.join("vms").join(&id);
    for f in ["boot/kernel", "boot/initrd"] {
        assert!(argv.contains(theirs.join(f).to_str().unwrap()), "{argv}");
    }
    let seed = agent.manager.get_vm(&id).await.unwrap().paths().cloud_init;
    assert!(argv.contains(&seed) && !argv.contains("seed.img"), "{argv}");
    assert_eq!(std::fs::read_to_string(&seed).unwrap(), "seed");

    // vm.json follows the settings.
    let record = || -> Value {
        std::fs::read(folder.join("vm.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    };
    wait_for("vm.json", || async { record()["name"] == "filed" }).await;
    let (s, v) = call(
        &server,
        "PATCH",
        &format!("/vms/{id}"),
        Some(json!({ "change": { "stop_grace_secs": 7 }, "update_mask": "stop_grace_secs" })),
        &[],
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("vm.json with the change", || async {
        record()["spec"]["stop_grace_secs"] == 7
    })
    .await;

    // Stopped, it goes to the server with its files.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/stop"),
        Some(json!({})),
        &[],
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("the VM placed on the server", || async {
        let (s, v) = call(
            &server,
            "POST",
            &format!("/vms/{id}/place"),
            Some(json!({ "node": server_id })),
            &[],
        )
        .await;
        s == StatusCode::OK && vm_of(&v)["node"] == server_id.as_str()
    })
    .await;

    // With the filesystem away it doesn't start, and says so.
    let away = root.join(format!("{name}-away"));
    std::fs::rename(&dir, &away).unwrap();
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{id}/start?wait=0"),
        None,
        &[],
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("its folder to be missed", || async {
        let (_, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
        vm_of(&v)["conditions"].as_array().is_some_and(|c| {
            c.iter().any(|c| {
                c["reason"] == "FolderUnreachable"
                    && c["message"].as_str().unwrap().contains("nfs-vms")
            })
        })
    })
    .await;
    std::fs::rename(&away, &dir).unwrap();

    // The datastore stays while the folder is on it; the folder goes with
    // the VM.
    let (s, e) = call(&server, "DELETE", "/datastores/nfs-vms", None, &[]).await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(e["message"].as_str().unwrap().contains("filed"), "{e}");
    let (s, e) = call(&server, "DELETE", &format!("/vms/{id}"), None, &[]).await;
    assert!(s.is_success(), "{e}");
    wait_for("the folder to go", || async { !folder.exists() }).await;
    wait_for("the VM to go", || async {
        server.manager.get_vm(&id).await.is_err()
    })
    .await;
}

/// The datastore root of this test process (spec/24-storage.md S11), set once.
fn datastore_root() -> &'static std::path::Path {
    static ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let d = tempfile::TempDir::new().unwrap();
        // SAFETY: test-only; every test sets it the same way before reading it.
        unsafe { std::env::set_var("GLIDEX_DATASTORE_ROOT", d.path()) };
        d
    })
    .path()
}

/// The `launch.json` a node wrote for `id`, once it has.
async fn wait_for_launch_file(cp: &Cp, id: &str) -> Value {
    let vm = cp
        .manager
        .list_vms()
        .await
        .into_iter()
        .find(|v| v.id == id)
        .expect("the VM is in the node's cache");
    let path = vm.paths().launch;
    wait_for("the launch file", || async {
        std::path::Path::new(&path).exists()
    })
    .await;
    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
}

fn vm_unpinned(name: &str) -> Value {
    json!({ "name": name, "vcpu_count": 1, "mem_size_mib": 64, "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
            "firmware_path": "/path/to/CLOUDHV.fd", "rootfs_path": "/path/to/disk.raw" })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn the_scheduler_spreads_vms_honours_pins_and_disks_and_explains_itself() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    server.manager.start_controllers();
    let mut agents = Vec::new();
    for i in 1..=2 {
        let a = new_cp();
        let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
            .await
            .unwrap();
        manage::join(
            &a.manager,
            &cfg,
            JoinOptions {
                server: server.addr,
                token,
                role: NodeRole::Agent,
                advertise: Some(a.addr),
                tunnel_ip: None,
                name: Some(format!("agent{i}")),
                listen: Some(a.addr),
            },
        )
        .await
        .unwrap();
        assert!(
            a.manager
                .node_link()
                .unwrap()
                .wait_ready(Duration::from_secs(20))
                .await
        );
        a.manager.initialize().await.unwrap();
        agents.push(a);
    }
    let ids: Vec<String> = {
        let (_, n) = call(&server, "GET", "/nodes", None, &[]).await;
        nodes_of(&n)
            .iter()
            .map(|n| n["meta"]["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(ids.len(), 3);

    // Six VMs spread two to a node (same capacity: fewest VMs, then name).
    let mut placed = std::collections::HashMap::<String, u32>::new();
    for i in 0..6 {
        let (s, vm) = call(
            &server,
            "POST",
            "/vms",
            Some(vm_unpinned(&format!("vm{i}"))),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{vm}");
        *placed
            .entry(vm_of(&vm)["node"].as_str().expect("placed").to_string())
            .or_default() += 1;
    }
    assert_eq!(placed.len(), 3, "{placed:?}");
    assert!(placed.values().all(|n| *n == 2), "{placed:?}");

    // The preview (spec/16-clustering-ui.md §5.1) answers for every node, the
    // scheduler's choice first, and agrees with where a VM then goes.
    let (s, pv) = call(
        &server,
        "POST",
        "/scheduler/preview",
        Some(json!({ "vcpu_count": 1, "mem_size_mib": 64, "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{pv}");
    let nodes = pv["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 3, "{pv}");
    assert!(
        nodes.iter().all(|n| n["refused"].is_null()
            && num(&n["vms"]) == 2
            && num(&n["vcpus_capacity"]) > 0),
        "{pv}"
    );
    assert_eq!(pv["pick"], nodes[0]["id"]);
    let (s, pinned) = call(
        &server,
        "POST",
        "/scheduler/preview",
        Some(json!({ "vcpu_count": 1, "mem_size_mib": 64, "node": "agent2" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(pinned["nodes"][0]["name"], "agent2", "{pinned}");
    assert!(
        pinned["nodes"].as_array().unwrap()[1..]
            .iter()
            .all(|n| n["refused"].as_str().unwrap().contains("pinned")),
        "{pinned}"
    );
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_unpinned("as-previewed")),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let vm = vm_of(&vm).clone();
    assert_eq!(
        vm["node"], pv["pick"],
        "the preview's pick is where it goes"
    );
    let (s, _) = call(
        &server,
        "DELETE",
        &format!("/vms/{}", vm["id"].as_str().unwrap()),
        None,
        &[],
    )
    .await;
    assert!(s.is_success());

    // A disk bound to agent2 pulls its VM there.
    let a2 = agents[1].manager.local_node_id();
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"].as_array().unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let disk = json!({ "id": "dd", "name": "dd", "project": project, "format": "qcow2", "size_bytes": 1048576, "origin": { "kind": "blank" }, "created_at": 1, "phase": "ready", "node": a2 });
    server
        .manager
        .database()
        .write(
            glidex_control_plane::store::Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(glidex_control_plane::store::TableId::Disks.definition())?
                    .insert("dd", disk.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    let mut body = vm_unpinned("with-disk");
    body["data_disks"] = json!(["dd"]);
    let (s, vm) = call(&server, "POST", "/vms", Some(body), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    assert_eq!(vm_of(&vm)["node"], a2.as_str());

    // A disk is bound to a node by name as by id, and stored as its id.
    let (s, d) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "by-name", "size_gib": 1, "node": "agent2" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    let stored = server
        .manager
        .images()
        .list_disks()
        .into_iter()
        .find(|d| d.name == "by-name")
        .unwrap();
    assert_eq!(stored.node.as_deref(), Some(a2.as_str()), "{d}");
    let (s, e) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "nowhere", "size_gib": 1, "node": "no-such-node" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");

    // Pin to a node and it goes there; a pin on a drained node waits;
    // with every node drained a VM waits and says why, then is placed.
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_body("pinned", "agent1")),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    assert_eq!(
        vm_of(&vm)["node"],
        agents[0].manager.local_node_id().as_str()
    );
    for id in &ids {
        let (s, v) = call(&server, "POST", &format!("/nodes/{id}/drain"), None, &[]).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["phase"], "NODE_PHASE_DRAINING", "{v}");
        assert!(v["remaining"]["vms"].is_array(), "{v}");
    }
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_body("refused", "agent1")),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let vm = vm_of(&vm).clone();
    assert!(vm["node"].is_null(), "a pin on a drained node waits: {vm}");
    let (s, _) = call(
        &server,
        "DELETE",
        &format!("/vms/{}", vm["id"].as_str().unwrap()),
        None,
        &[],
    )
    .await;
    assert!(s.is_success());
    let (s, vm) = call(&server, "POST", "/vms", Some(vm_unpinned("waits")), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let vm = vm_of(&vm).clone();
    assert!(vm["node"].is_null(), "{vm}");
    let waiting = vm["conditions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "Scheduled")
        .cloned()
        .unwrap();
    assert_eq!(waiting["reason"], "Unschedulable");
    assert!(
        waiting["message"].as_str().unwrap().contains("draining"),
        "{waiting}"
    );
    let id = vm["id"].as_str().unwrap().to_string();
    let waits = async |id: &str| -> Vec<String> {
        let (s, ev) = call(&server, "GET", &format!("/vms/{id}/events"), None, &[]).await;
        assert_eq!(s, StatusCode::OK, "{ev}");
        ev["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["reason"] == "Unschedulable")
            .map(|e| e["message"].as_str().unwrap().to_string())
            .collect()
    };
    let ev = waits(&id).await;
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert!(ev[0].contains("draining"), "{ev:?}");
    // One no node has the memory for, whatever is drained.
    let mut big = vm_unpinned("too-big");
    big["mem_size_mib"] = json!(64 * 1024 * 1024);
    let (s, big) = call(&server, "POST", "/vms", Some(big), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{big}");
    let big = vm_of(&big)["id"].as_str().unwrap().to_string();
    // A node is named by its id or its name, here and in a get.
    let agent1 = agents[0].manager.local_node_id();
    let (s, one) = call(&server, "GET", "/nodes/agent1", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{one}");
    assert_eq!(one["node"]["meta"]["id"], agent1.as_str(), "{one}");
    let (s, v) = call(&server, "POST", "/nodes/agent1/undrain", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["phase"], "NODE_PHASE_ACTIVE", "{v}");
    wait_for("the waiting VM to be placed", || async {
        let (_, v) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
        vm_of(&v)["node"].as_str() == Some(agent1.as_str())
    })
    .await;

    // The reason follows the nodes; the event is written once per wait.
    wait_for("the big VM's reason to change", || async {
        let (_, v) = call(&server, "GET", &format!("/vms/{big}"), None, &[]).await;
        vm_of(&v)["conditions"].as_array().unwrap().iter().any(|c| {
            c["kind"] == "Scheduled" && c["message"].as_str().unwrap().contains("not enough memory")
        })
    })
    .await;
    let ev = waits(&big).await;
    assert_eq!(ev.len(), 1, "{ev:?}");
}

/// Three identical hosts with a GPU at the same address, a second function
/// in its IOMMU group (spec/22-host-topology.md §8.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn vfio_devices_are_claimed_per_node_and_by_iommu_group() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    server.manager.start_controllers();
    let mut agents = Vec::new();
    for i in 1..=2 {
        let a = new_cp();
        let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
            .await
            .unwrap();
        manage::join(
            &a.manager,
            &cfg,
            JoinOptions {
                server: server.addr,
                token,
                role: NodeRole::Agent,
                advertise: Some(a.addr),
                tunnel_ip: None,
                name: Some(format!("agent{i}")),
                listen: Some(a.addr),
            },
        )
        .await
        .unwrap();
        assert!(
            a.manager
                .node_link()
                .unwrap()
                .wait_ready(Duration::from_secs(20))
                .await
        );
        a.manager.initialize().await.unwrap();
        agents.push(a);
    }
    let store = glidex_control_plane::node::NodeStore::new(server.manager.database());
    let nodes = store.list().unwrap();
    assert_eq!(nodes.len(), 3);
    for mut n in nodes {
        n.status.pci_devices = vec!["0000:41:00.0".into(), "0000:41:00.1".into()];
        n.status.pci_groups = [("0000:41:00.0", "31"), ("0000:41:00.1", "31")]
            .into_iter()
            .map(|(a, g)| (a.to_string(), g.to_string()))
            .collect();
        store.put(&n).unwrap();
    }
    let gpu = "/sys/bus/pci/devices/0000:41:00.0";
    let with = |name: &str, dev: &str| {
        let mut b = vm_unpinned(name);
        b["vfio_devices"] = json!([dev]);
        b["power"] = json!("POWER_STATE_STOPPED");
        b
    };

    // One VM with the GPU on each node.
    let mut placed = std::collections::BTreeSet::new();
    let mut by_node = std::collections::HashMap::new();
    for i in 0..3 {
        let (s, vm) = call(
            &server,
            "POST",
            "/vms",
            Some(with(&format!("gpu{i}"), gpu)),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{vm}");
        let vm = vm_of(&vm);
        let node = vm["node"].as_str().expect("placed").to_string();
        by_node.insert(node.clone(), vm["id"].as_str().unwrap().to_string());
        placed.insert(node);
    }
    assert_eq!(placed.len(), 3, "{placed:?}");

    // A fourth waits, and says why.
    let (s, vm) = call(&server, "POST", "/vms", Some(with("gpu3", gpu)), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let vm = vm_of(&vm).clone();
    assert!(vm["node"].is_null(), "{vm}");
    let waiting = vm["conditions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "Scheduled")
        .cloned()
        .unwrap();
    assert_eq!(waiting["reason"], "Unschedulable");
    assert!(
        waiting["message"]
            .as_str()
            .unwrap()
            .contains("PCI device 0000:41:00.0 is used by VM gpu"),
        "{waiting}"
    );

    // Pinned to a node: the group's other function is refused there.
    let agent1 = agents[0].manager.local_node_id();
    // What the node's topology marks taken: the same claims.
    let groups = [("0000:41:00.0", "31"), ("0000:41:00.1", "31")]
        .into_iter()
        .map(|(a, g)| (a.to_string(), g.to_string()))
        .collect();
    let taken = server
        .manager
        .devices_taken(
            &agent1,
            &groups,
            ["0000:41:00.0", "0000:41:00.1", "0000:42:00.0"],
        )
        .await;
    assert!(
        taken["0000:41:00.0"].starts_with("PCI device 0000:41:00.0 is used by VM gpu"),
        "{taken:?}"
    );
    assert!(
        taken["0000:41:00.1"].contains("shares IOMMU group 31 with 0000:41:00.0"),
        "{taken:?}"
    );
    assert!(!taken.contains_key("0000:42:00.0"), "{taken:?}");
    let mut b = with("audio", "/sys/bus/pci/devices/0000:41:00.1");
    b["node"] = json!("agent1");
    let (s, e) = call(&server, "POST", "/vms", Some(b), &[]).await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(
        e.to_string()
            .contains("shares IOMMU group 31 with 0000:41:00.0"),
        "{e}"
    );

    // The VM holding the group may take the rest of it, and so may a VM on
    // another node.
    let holder = by_node[&agent1].clone();
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{holder}/devices"),
        Some(json!({ "device_path": "/sys/bus/pci/devices/0000:41:00.1" })),
        &[],
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    let other = by_node
        .iter()
        .find(|(n, _)| **n != agent1)
        .map(|(_, id)| id.clone())
        .unwrap();
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{other}/devices"),
        Some(json!({ "device_path": "/sys/bus/pci/devices/0000:41:00.1" })),
        &[],
    )
    .await;
    assert!(
        s.is_success(),
        "a device at that address on another node: {s} {v}"
    );
}

/// Three nodes with 2 GiB of 2M hugepages each (spec/22-host-topology.md §8a).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn hugepages_are_counted_per_node_and_fill_up() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    server.manager.start_controllers();
    let mut agents = Vec::new();
    for i in 1..=2 {
        let a = new_cp();
        let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
            .await
            .unwrap();
        manage::join(
            &a.manager,
            &cfg,
            JoinOptions {
                server: server.addr,
                token,
                role: NodeRole::Agent,
                advertise: Some(a.addr),
                tunnel_ip: None,
                name: Some(format!("agent{i}")),
                listen: Some(a.addr),
            },
        )
        .await
        .unwrap();
        assert!(
            a.manager
                .node_link()
                .unwrap()
                .wait_ready(Duration::from_secs(20))
                .await
        );
        a.manager.initialize().await.unwrap();
        agents.push(a);
    }
    let store = glidex_control_plane::node::NodeStore::new(server.manager.database());
    let nodes = store.list().unwrap();
    assert_eq!(nodes.len(), 3);
    for mut n in nodes {
        n.status.allocatable.hugepages = [("2048".to_string(), 1024)].into();
        n.status.features.hugepage_kib = 2048;
        store.put(&n).unwrap();
    }
    let huge = |name: &str, mem: u64| {
        let mut b = vm_unpinned(name);
        b["mem_size_mib"] = json!(mem);
        b["hugepages"] = json!(true);
        b["power"] = json!("POWER_STATE_STOPPED");
        b
    };

    // Two 1 GiB guests fill each node's pool.
    let mut per_node = std::collections::HashMap::<String, Vec<String>>::new();
    for i in 0..6 {
        let (s, vm) = call(
            &server,
            "POST",
            "/vms",
            Some(huge(&format!("h{i}"), 1024)),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{vm}");
        let vm = vm_of(&vm);
        assert_eq!(vm["page_kib"], "2048", "{vm}");
        per_node
            .entry(vm["node"].as_str().expect("placed").to_string())
            .or_default()
            .push(vm["id"].as_str().unwrap().to_string());
    }
    assert_eq!(per_node.len(), 3, "{per_node:?}");
    assert!(per_node.values().all(|v| v.len() == 2), "{per_node:?}");

    // The next waits, and says why.
    let (s, vm) = call(&server, "POST", "/vms", Some(huge("h6", 1024)), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let vm = vm_of(&vm).clone();
    assert!(vm["node"].is_null(), "{vm}");
    let waiting = vm["conditions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "Scheduled")
        .cloned()
        .unwrap();
    assert!(
        waiting["message"]
            .as_str()
            .unwrap()
            .contains("not enough 2M hugepages (2048 of 2048 MiB taken)"),
        "{waiting}"
    );

    // Ordinary memory is not the pool's.
    let mut plain = vm_unpinned("plain");
    plain["power"] = json!("POWER_STATE_STOPPED");
    let (s, vm) = call(&server, "POST", "/vms", Some(plain), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    assert!(vm_of(&vm)["node"].is_string(), "{vm}");
    assert_eq!(vm_of(&vm)["page_kib"], "4", "{vm}");

    // Growing a placed guest past its node's pool is refused.
    let id = per_node.values().next().unwrap()[0].clone();
    let (s, e) = call(
        &server,
        "PATCH",
        &format!("/vms/{id}"),
        Some(json!({"change": {"mem_size_mib": 2048}, "update_mask": "mem_size_mib"})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(
        e.to_string()
            .contains("not enough 2M hugepages (1024 of 2048 MiB taken)"),
        "{e}"
    );
}

/// spec/22-host-topology.md §3.2: a server reads an agent's topology on the
/// agent, over the cluster's node API.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_server_reads_a_nodes_topology_on_that_node() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    server.manager.start_controllers();
    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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
    let me = server.manager.local_node_id();
    for who in ["agent1", me.as_str()] {
        let (s, v) = call(&server, "GET", &format!("/nodes/{who}/topology"), None, &[]).await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        assert!(
            !v["topology"]["summary"]["numa_nodes"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{who}: {v}"
        );
    }
    let (s, v) = call(&server, "GET", "/nodes/nope/topology", None, &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn cluster_networks_get_a_subnet_and_vms_get_addresses_that_go_when_they_do() {
    use glidex_control_plane::cluster::config::EdgeConfig;
    let _one = serial().await;
    let mut cfg = test_config();
    cfg.cluster.ovn.enabled = true;
    cfg.cluster.ovn.edge = Some(EdgeConfig {
        physnet: "uplink".into(),
        external_cidr: "192.0.2.0/24".into(),
        gateway: "192.0.2.1".parse().unwrap(),
        external_ip: "192.0.2.50".parse().unwrap(),
        external_pool: None,
        gateway_nodes: vec!["cp1".into()],
    });
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();

    // A cluster network: br-int, the underlay MTU minus Geneve, a /24 from the supernet.
    let (s, n) = call(
        &server,
        "POST",
        "/networks",
        Some(json!({ "name": "web", "mode": "NETWORK_MODE_NAT", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{n}");
    let n = &n["network"];
    assert_eq!(
        (n["scope"].as_str(), n["bridge"].as_str(), n["mtu"].as_u64()),
        (Some("NETWORK_SCOPE_CLUSTER"), Some("br-int"), Some(1442))
    );
    let (s, n2) = call(&server, "POST", "/networks", Some(json!({ "name": "lab", "mode": "NETWORK_MODE_ISOLATED", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER", "subnet": "10.89.200.0/24" })), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{n2}");
    // Overlap and the node NAT range are refused.
    let (s, _) = call(&server, "POST", "/networks", Some(json!({ "name": "bad", "mode": "NETWORK_MODE_ISOLATED", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER", "subnet": "10.89.200.128/25" })), &[]).await;
    assert_ne!(s, StatusCode::CREATED);
    let (s, _) = call(&server, "POST", "/networks", Some(json!({ "name": "bad2", "mode": "NETWORK_MODE_ISOLATED", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER", "subnet": "10.88.9.0/24" })), &[]).await;
    assert_ne!(s, StatusCode::CREATED);

    // VMs on it get stable addresses at placement.
    let mut body = vm_unpinned("a");
    body["networks"] = json!([{ "network": "web" }]);
    let (s, a) = call(&server, "POST", "/vms", Some(body.clone()), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{a}");
    body["name"] = json!("b");
    let (s, b) = call(&server, "POST", "/vms", Some(body), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    let res = glidex_control_plane::ipam::list_reservations(&server.manager.database()).unwrap();
    assert_eq!(res.len(), 2);
    let ips: std::collections::BTreeSet<_> = res.iter().map(|r| r.ip.to_string()).collect();
    assert_eq!(ips.len(), 2);
    assert!(ips.iter().all(|ip| ip.starts_with("10.89.0.")), "{ips:?}");

    // The plan for OVN has the switch, its subnet, both ports bound to the VM's node, and the edge.
    let d = server.manager.__desired_ovn_for_tests().await.unwrap();
    assert_eq!(d.networks.len(), 2);
    assert_eq!(d.ports.len(), 2);
    assert!(d.ports.iter().all(|p| p.chassis.as_deref()
        == Some(glidex_ovs::ovn::chassis_name(&server.manager.local_node_id()).as_str())
        && p.ip.is_some()));
    assert!(d.edge.is_some() && !d.node_addresses.is_empty());

    // A NIC added to a placed VM gets its address, and so its port, at once.
    let b_id = vm_of(&b)["id"].as_str().unwrap().to_string();
    server
        .manager
        .attach_network(
            &b_id,
            glidex_control_plane::models::NetworkAttachment {
                network: "lab".into(),
                mac: None,
                queue_pairs: None,
                port_security: true,
                allowed_addresses: vec![],
                down: false,
            },
        )
        .await
        .unwrap();
    let lab = glidex_control_plane::ipam::list_reservations(&server.manager.database())
        .unwrap()
        .into_iter()
        .find(|r| r.vm_id == b_id && r.nic == 1)
        .expect("the added NIC's address");
    assert!(lab.ip.to_string().starts_with("10.89.200."), "{}", lab.ip);
    let ports = || async {
        server
            .manager
            .__desired_ovn_for_tests()
            .await
            .unwrap()
            .ports
            .len()
    };
    assert_eq!(ports().await, 3);

    // One missing (a NIC added before changes reserved addresses) is made
    // by the leader's next pass.
    server
        .manager
        .database()
        .write(glidex_control_plane::store::Origin::Network, |tx| {
            glidex_control_plane::ipam::release(tx, &lab.network, &lab.mac)
        })
        .unwrap();
    assert_eq!(ports().await, 2);
    server.manager.clone().reconcile_ovn().await;
    let res = glidex_control_plane::ipam::list_reservations(&server.manager.database()).unwrap();
    assert!(
        res.iter()
            .any(|r| r.vm_id == b_id && r.nic == 1 && r.ip == lab.ip),
        "{res:?}"
    );
    assert_eq!(ports().await, 3);

    // A NIC given another MAC while its VM runs: the port and the address
    // stay the guest's until the next start, which takes the new ones.
    let set_nics = |nics: Vec<glidex_control_plane::models::NicStatus>| {
        let (server, b_id) = (&server, &b_id);
        async move {
            let mut rec = server.manager.get_vm(b_id).await.unwrap();
            rec.resource_version += 1;
            rec.status.nics = nics;
            let ws = glidex_control_plane::store::WriteSet {
                format: 1,
                origin: glidex_control_plane::store::Origin::Controller,
                ops: vec![glidex_control_plane::store::Op::Put {
                    table: glidex_control_plane::store::TableId::Vms,
                    key: b_id.as_bytes().to_vec(),
                    value: serde_json::to_vec(&rec).unwrap(),
                }],
            };
            let r = cluster(server)
                .client
                .request(
                    &server.addr.to_string(),
                    hyper::Method::POST,
                    "/cluster/v1/status-write",
                    &[("content-type", "application/json".into())],
                    serde_json::to_vec(&ws).unwrap().into(),
                )
                .await
                .unwrap();
            assert_eq!(
                r.status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&r.body)
            );
            wait_for("the NICs written", || async {
                server.manager.get_vm(b_id).await.unwrap().status.nics.len()
                    == rec.status.nics.len()
            })
            .await;
        }
    };
    let running: Vec<_> = server
        .manager
        .get_vm(&b_id)
        .await
        .unwrap()
        .spec_nics()
        .into_iter()
        .map(
            |(i, network, mac)| glidex_control_plane::models::NicStatus {
                network,
                nic_index: i,
                mac,
                port: None,
                ipv4: None,
                port_ok: true,
                metadata_index: None,
                backend: None,
                vfio: None,
                down: false,
            },
        )
        .collect();
    set_nics(running).await;
    server
        .manager
        .detach_network(&b_id, "lab", None)
        .await
        .unwrap();
    let new_mac = "02:00:00:00:aa:01";
    server
        .manager
        .attach_network(
            &b_id,
            glidex_control_plane::models::NetworkAttachment {
                network: "lab".into(),
                mac: Some(new_mac.into()),
                queue_pairs: None,
                port_security: true,
                allowed_addresses: vec![],
                down: false,
            },
        )
        .await
        .unwrap();
    server.manager.clone().reconcile_ovn().await;
    let lab_port = || async {
        let d = server.manager.__desired_ovn_for_tests().await.unwrap();
        d.ports
            .into_iter()
            .find(|p| p.vm_id == b_id && p.nic == 1)
            .map(|p| (p.mac, p.ip))
    };
    assert_eq!(lab_port().await, Some((lab.mac.clone(), Some(lab.ip))));
    let lab_macs = || async {
        let mut m: Vec<String> =
            glidex_control_plane::ipam::list_reservations(&server.manager.database())
                .unwrap()
                .into_iter()
                .filter(|r| r.vm_id == b_id && r.nic == 1)
                .map(|r| r.mac)
                .collect();
        m.sort();
        m
    };
    let mut both = vec![lab.mac.clone(), new_mac.to_string()];
    both.sort();
    assert_eq!(lab_macs().await, both);
    // Stopped, its ports go; at the next start the new MAC is the port's.
    set_nics(Vec::new()).await;
    server.manager.clone().reconcile_ovn().await;
    assert_eq!(lab_macs().await, vec![new_mac.to_string()]);
    let (mac, ip) = lab_port().await.expect("the new port");
    assert_eq!(mac, new_mac);
    assert!(ip.is_some_and(|ip| ip != lab.ip), "{ip:?}");

    // A network in use can't go; a VM that goes frees its address.
    let (s, _) = call(&server, "DELETE", "/networks/web", None, &[]).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = call(
        &server,
        "DELETE",
        &format!("/vms/{}", vm_of(&a)["id"].as_str().unwrap()),
        None,
        &[],
    )
    .await;
    assert!(s.is_success());
    server.manager.clone().reconcile_ovn().await;
    assert_eq!(
        glidex_control_plane::ipam::list_reservations(&server.manager.database())
            .unwrap()
            .len(),
        2
    );
}

/// spec/31-dpu.md D6: a cluster network's `backend`, refused where no DPU
/// can serve it; a VM on a `dpu` network waits for a node whose DPU is
/// ready, and its placement names the NICs that go there.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn dpu_backed_networks_place_their_nics_on_a_ready_dpu() {
    use glidex_control_plane::cluster::config::EdgeConfig;
    use glidex_control_plane::node::{DpuState, DpuStatus};
    let _one = serial().await;
    let mut cfg = test_config();
    cfg.cluster.ovn.enabled = true;
    cfg.cluster.ovn.edge = Some(EdgeConfig {
        physnet: "uplink".into(),
        external_cidr: "192.0.2.0/24".into(),
        gateway: "192.0.2.1".parse().unwrap(),
        external_ip: "192.0.2.50".parse().unwrap(),
        external_pool: None,
        gateway_nodes: vec!["cp1".into()],
    });
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let net = |name: &str, extra: Value| {
        let mut b =
            json!({ "name": name, "mode": "NETWORK_MODE_ISOLATED", "port_type": "PORT_TYPE_TAP" });
        b.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        b
    };

    // Refused: a node network, and a provider network (O18).
    let (s, e) = call(
        &server,
        "POST",
        "/networks",
        Some(net(
            "n1",
            json!({ "scope": "NETWORK_SCOPE_NODE", "backend": "NETWORK_BACKEND_DPU" }),
        )),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
    assert_eq!(e["error"], "invalid_network");
    assert!(
        e["message"].as_str().unwrap().contains("missing: cluster"),
        "{e}"
    );
    let (s, e) = call(&server, "POST", "/networks", Some(json!({ "name": "lan", "mode": "NETWORK_MODE_BRIDGED", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER", "physnet": "uplink", "backend": "NETWORK_BACKEND_AUTO" })), &[]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");

    // A cluster network on the DPU; its backend shows and can change.
    let (s, n) = call(
        &server,
        "POST",
        "/networks",
        Some(net(
            "fast",
            json!({ "scope": "NETWORK_SCOPE_CLUSTER", "backend": "NETWORK_BACKEND_DPU" }),
        )),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{n}");
    assert_eq!(n["network"]["backend"], "NETWORK_BACKEND_DPU");
    let (s, n) = call(
        &server,
        "PUT",
        "/networks/fast/backend",
        Some(json!({ "backend": "NETWORK_BACKEND_AUTO" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{n}");
    assert_eq!(n["network"]["backend"], "NETWORK_BACKEND_AUTO");
    let (s, n) = call(&server, "GET", "/networks/fast", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{n}");
    assert_eq!(n["network"]["backend"], "NETWORK_BACKEND_AUTO");
    assert!(n["network"]["host_backend_nics"].is_null(), "{n}");
    let (s, _) = call(
        &server,
        "PUT",
        "/networks/fast/backend",
        Some(json!({ "backend": "NETWORK_BACKEND_DPU" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    // A cluster network on the host's chassis, and a provider network,
    // which can't move to the DPU.
    let (s, _) = call(
        &server,
        "POST",
        "/networks",
        Some(net("plain", json!({ "scope": "NETWORK_SCOPE_CLUSTER" }))),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, lan) = call(&server, "POST", "/networks", Some(json!({ "name": "lan", "mode": "NETWORK_MODE_BRIDGED", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER", "physnet": "uplink" })), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{lan}");
    let (s, e) = call(
        &server,
        "PUT",
        "/networks/lan/backend",
        Some(json!({ "backend": "NETWORK_BACKEND_AUTO" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");

    // No DPU: a VM on the `dpu` network waits, and says why.
    let mut body = vm_unpinned("v1");
    body["networks"] = json!([{ "network": "plain" }, { "network": "fast" }]);
    let (s, vm) = call(&server, "POST", "/vms", Some(body.clone()), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let vm = vm_of(&vm).clone();
    assert!(vm["node"].is_null(), "{vm}");
    let waiting = vm["conditions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "Scheduled")
        .cloned()
        .unwrap();
    assert_eq!(waiting["reason"], "Unschedulable");
    assert!(
        waiting["message"].as_str().unwrap().contains("no DPU"),
        "{waiting}"
    );

    // The node reports a ready DPU: the next VM goes there, NIC 1 on it.
    let id = server.manager.local_node_id();
    let mut node = server.manager.nodes().get(&id).unwrap().unwrap();
    node.status.dpus = vec![DpuStatus {
        id: "dpu0".into(),
        state: DpuState::Prepared,
        vfs_total: 1,
        vfs_free: 1,
        chassis: Some(format!("node:{id}-dpu")),
        sb_connected: true,
        ovn_version: None,
    }];
    node.meta.resource_version += 1;
    server.manager.nodes().put(&node).unwrap();
    body["name"] = json!("v2");
    body["networks"] = json!([{ "network": "fast" }]);
    let (s, v2) = call(&server, "POST", "/vms", Some(body.clone()), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{v2}");
    let v2_id = vm_of(&v2)["id"].as_str().unwrap().to_string();
    let placed = server.manager.get_vm(&v2_id).await.unwrap();
    let p = placed.status.placement.expect("placed");
    assert_eq!(p.node, id);
    assert_eq!(p.dpu_nics, [0]);
    // Its logical port is bound to the DPU's chassis.
    let d = server.manager.__desired_ovn_for_tests().await.unwrap();
    let port = d
        .ports
        .iter()
        .find(|p| p.vm_id == v2_id)
        .expect("v2's port");
    assert_eq!(
        port.chassis.as_deref(),
        Some(format!("node:{id}-dpu").as_str())
    );

    // Its VF is claimed: the only one, so a third VM waits.
    body["name"] = json!("v3");
    let (s, v3) = call(&server, "POST", "/vms", Some(body), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{v3}");
    assert!(vm_of(&v3)["node"].is_null(), "{v3}");
    let msg = vm_of(&v3)["conditions"].to_string();
    assert!(msg.contains("0 VFs free (1 of 1 claimed)"), "{msg}");

    // The node's DPU over the API: what it reported, and netd's probe
    // (none here: no netd).
    let (s, d) = call(&server, "GET", &format!("/nodes/{id}/dpus"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{d}");
    let dpu = &d["dpus"][0];
    assert_eq!(dpu["status"]["id"], "dpu0");
    assert_eq!(dpu["healthy"], true);
    assert!(dpu["probe_error"].is_string(), "{d}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn provider_networks_and_vpc_routers() {
    use glidex_control_plane::cluster::config::EdgeConfig;
    let _one = serial().await;
    let mut cfg = test_config();
    cfg.cluster.ovn.enabled = true;
    cfg.cluster.ovn.edge = Some(EdgeConfig {
        physnet: "uplink".into(),
        external_cidr: "192.0.2.0/29".into(),
        gateway: "192.0.2.1".parse().unwrap(),
        external_ip: "192.0.2.2".parse().unwrap(),
        external_pool: Some("192.0.2.0/29".into()),
        gateway_nodes: vec!["cp1".into()],
    });
    cfg.cluster
        .ovn
        .bridge_mappings
        .insert("lan".into(), "br-lan".into());
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();

    // Provider networks: a physnet is required, a subnet isn't allowed, vlan is checked.
    let mk = |name: &str, extra: serde_json::Value| {
        let mut b = json!({ "name": name, "mode": "NETWORK_MODE_BRIDGED", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER" });
        b.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        b
    };
    let (s, _) = call(&server, "POST", "/networks", Some(mk("p0", json!({}))), &[]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(
        &server,
        "POST",
        "/networks",
        Some(mk(
            "p0",
            json!({ "physnet": "lan", "subnet": "10.1.0.0/24" }),
        )),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(
        &server,
        "POST",
        "/networks",
        Some(mk("p0", json!({ "physnet": "lan", "vlan": 5000 }))),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, n) = call(
        &server,
        "POST",
        "/networks",
        Some(mk("p1", json!({ "physnet": "lan", "vlan": 30 }))),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{n}");
    // OVN knows a network by its id (spec/19-tenancy.md D24).
    let id_of = |n: &serde_json::Value| n["network"]["id"].as_str().unwrap().to_string();
    let p1 = id_of(&n);
    let d = server.manager.__desired_ovn_for_tests().await.unwrap();
    assert!(d.networks.iter().any(|n| n.name == p1 && matches!(&n.kind, glidex_ovn::NetKind::Provider { physnet, vlan: Some(30) } if physnet == "lan")));
    assert!(
        glidex_control_plane::ipam::list_subnets(&server.manager.database())
            .unwrap()
            .is_empty(),
        "a provider network takes no subnet"
    );

    // A gateway node is a node in the cluster: one that left keeps its
    // record and name, and is refused by either.
    let store = glidex_control_plane::node::NodeStore::new(server.manager.database());
    let mut ghost = store.get(&server.manager.local_node_id()).unwrap().unwrap();
    ghost.meta.id = "0000dead-0000-4000-8000-000000000000".into();
    ghost.spec.name = "gone-host".into();
    ghost.status.phase = glidex_control_plane::node::NodePhase::Removed;
    store.put(&ghost).unwrap();
    for key in ["gone-host", "0000dead-0000-4000-8000-000000000000"] {
        let (s, e) = call(
            &server,
            "POST",
            "/projects/default/routers",
            Some(json!({ "name": "rg", "external": false, "gateway_nodes": [key] })),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
        assert!(
            e["message"]
                .as_str()
                .unwrap()
                .contains("gone-host (0000dead) is Removed"),
            "{e}"
        );
    }

    // VPC routers: one per project by default, an external address each.
    let (s, r) = call(
        &server,
        "POST",
        "/projects/default/routers",
        Some(json!({ "name": "r1" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{r}");
    assert_eq!(r["router"]["status"]["external_ip"], "192.0.2.3");
    assert_eq!(r["router"]["status"]["snat_ct_zone"], 60001);
    // The site's pool (.3-.6 here, the gateway and edge take .1 and .2) runs out; the admin is
    // allowed past quota, so the pool is what stops it.
    for n in ["r2", "r3", "r4"] {
        let (s, r) = call(
            &server,
            "POST",
            "/projects/default/routers",
            Some(json!({ "name": n })),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{r}");
    }
    let (s, e) = call(
        &server,
        "POST",
        "/projects/default/routers",
        Some(json!({ "name": "r5" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert_eq!(e["error"], "external_pool_exhausted", "{e}");
    let (s, _) = call(
        &server,
        "POST",
        "/projects/default/routers",
        Some(json!({ "name": "r1", "external": false })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // A NAT network on the router: by name, and the plan shows the router and its zone.
    let (s, n) = call(&server, "POST", "/projects/default/networks", Some(json!({ "name": "app", "mode": "NETWORK_MODE_NAT", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER", "router": "r1" })), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{n}");
    let app = id_of(&n);
    let (s, n) = call(&server, "POST", "/projects/default/networks", Some(json!({ "name": "bad", "mode": "NETWORK_MODE_NAT", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER", "router": "nope" })), &[]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{n}");
    let d = server.manager.__desired_ovn_for_tests().await.unwrap();
    assert_eq!(d.routers.len(), 4);
    let r1 = d
        .routers
        .iter()
        .find(|r| {
            r.external
                .as_ref()
                .is_some_and(|e| e.external_ip.to_string() == "192.0.2.3")
        })
        .unwrap();
    let ext = r1.external.as_ref().unwrap();
    assert_eq!(ext.snat_ct_zone, Some(60001));
    assert_eq!(d.edge.as_ref().unwrap().snat_ct_zone, Some(60000));
    assert!(
        d.networks
            .iter()
            .any(|n| n.name == app && n.router.as_deref() == Some(r1.name.as_str()))
    );

    // An existing network moves onto a router and back to the edge.
    let (s, n) = call(
        &server,
        "POST",
        "/projects/default/networks",
        Some(json!({ "name": "web", "mode": "NETWORK_MODE_NAT", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{n}");
    let web = id_of(&n);
    let (s, n) = call(
        &server,
        "PUT",
        "/projects/default/networks/web/router",
        Some(json!({ "router": "r1" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{n}");
    let d = server.manager.__desired_ovn_for_tests().await.unwrap();
    assert!(
        d.networks
            .iter()
            .any(|n| n.name == web && n.router.as_deref() == Some(r1.name.as_str())),
        "on r1"
    );
    let (s, e) = call(
        &server,
        "PUT",
        "/projects/default/networks/web/router",
        Some(json!({ "router": "nope" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
    // An isolated network goes on a router too, routed there like a NAT
    // one, and is isolated again once it leaves.
    let (s, n) = call(
        &server,
        "POST",
        "/projects/default/networks",
        Some(json!({ "name": "iso", "mode": "NETWORK_MODE_ISOLATED", "port_type": "PORT_TYPE_TAP", "scope": "NETWORK_SCOPE_CLUSTER" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{n}");
    let iso = id_of(&n);
    let kind = |d: &glidex_ovn::Desired| {
        d.networks
            .iter()
            .find(|n| n.name == iso)
            .map(|n| (n.kind.clone(), n.router.clone()))
            .unwrap()
    };
    assert_eq!(
        kind(&server.manager.__desired_ovn_for_tests().await.unwrap()),
        (glidex_ovn::NetKind::Isolated, None)
    );
    let (s, n) = call(
        &server,
        "PUT",
        "/projects/default/networks/iso/router",
        Some(json!({ "router": "r1" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{n}");
    assert_eq!(
        n["network"]["mode"], "NETWORK_MODE_ISOLATED",
        "its mode stays: {n}"
    );
    assert_eq!(
        kind(&server.manager.__desired_ovn_for_tests().await.unwrap()),
        (glidex_ovn::NetKind::Nat, Some(r1.name.clone()))
    );
    let (s, n) = call(
        &server,
        "PUT",
        "/projects/default/networks/iso/router",
        Some(json!({ "router": null })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{n}");
    assert_eq!(
        kind(&server.manager.__desired_ovn_for_tests().await.unwrap()),
        (glidex_ovn::NetKind::Isolated, None)
    );
    // Only the project's own networks that span the nodes.
    let (s, e) = call(
        &server,
        "PUT",
        "/projects/default/networks/p1/router",
        Some(json!({ "router": "r1" })),
        &[],
    )
    .await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "a host network isn't the project's: {e}"
    );
    let (s, n) = call(
        &server,
        "PUT",
        "/projects/default/networks/web/router",
        Some(json!({ "router": null })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{n}");
    assert!(n["network"]["router"].is_null(), "back on the edge: {n}");
    for name in ["web", "iso"] {
        let (s, _) = call(&server, "DELETE", &format!("/networks/{name}"), None, &[]).await;
        assert!(s.is_success(), "{s}");
    }

    // A router with a network on it can't go, not even while that network is only on its way out.
    let (s, _) = call(&server, "DELETE", "/projects/default/routers/r1", None, &[]).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = call(&server, "DELETE", "/networks/app", None, &[]).await;
    assert!(s.is_success(), "{s}");
    let (s, e) = call(&server, "DELETE", "/projects/default/routers/r1", None, &[]).await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    // One with nothing on it goes, and its address is free again.
    let (s, _) = call(&server, "DELETE", "/projects/default/routers/r2", None, &[]).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, r) = call(
        &server,
        "POST",
        "/projects/default/routers",
        Some(json!({ "name": "r6" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{r}");
    assert_eq!(
        r["router"]["status"]["external_ip"], "192.0.2.4",
        "the address came back"
    );
    assert_eq!(
        r["router"]["status"]["snat_ct_zone"], 60002,
        "and so did the zone"
    );
}

async fn node_json(cp: &Cp, key: &str) -> Value {
    // While members come and go a read through `cp` can find no quorum for
    // a moment (503 `cluster_unavailable`): asked again, as `project_names`
    // does (#766).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (s, v) = loop {
        let (s, v) = call(cp, "GET", "/nodes", None, &[]).await;
        if s == StatusCode::SERVICE_UNAVAILABLE && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        break (s, v);
    };
    assert_eq!(s, StatusCode::OK, "{v}");
    let all = nodes_of(&v);
    // The live node a name means, before a tombstone of the same name.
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

fn denylist_len(cp: &Cp) -> usize {
    use redb::ReadableTableMetadata;
    let txn = cp.manager.database().begin_read().unwrap();
    txn.open_table(glidex_control_plane::store::TableId::NodeDenylist.definition())
        .map(|t| t.len().unwrap_or(0) as usize)
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn nodes_are_removed_forgotten_and_rejoin_as_themselves() {
    let _one = serial().await;
    let cps = form(4).await;
    let lead = leader_index(&cps, &[0, 1, 2, 3]).await;
    let status = manage::status_of(&cluster(&cps[lead]));
    assert_eq!(
        (
            status["raft"]["voters"].as_array().unwrap().len(),
            status["raft"]["learners"].as_array().unwrap().len()
        ),
        (3, 1),
        "{status}"
    );
    let lc = cluster(&cps[lead]);
    let learner = (0..4)
        .find(|i| {
            !lc.node
                .as_ref()
                .unwrap()
                .voters()
                .contains(&cluster(&cps[*i]).identity.raft_id)
        })
        .unwrap();
    let lname = cluster(&cps[learner]).identity.name.clone();
    let voter = (0..4).find(|i| *i != lead && *i != learner).unwrap();
    let vname = cluster(&cps[voter]).identity.name.clone();

    // A voter can't go if that leaves an even group; nothing changes.
    let (s, e) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{vname}/remove"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(e["message"].as_str().unwrap().contains("1, 3 or 5"), "{e}");
    assert_eq!(
        node_json(&cps[lead], &vname).await["status"]["phase"],
        "NODE_PHASE_ACTIVE"
    );
    // The server issuing the request can't remove itself, and an active node can't be purged.
    let (s, _) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{}/remove", cluster(&cps[lead]).identity.name),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{vname}/purge"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "an Active node can't be purged");

    // A lost learner: forgetting needs --fenced, and only for a node that has gone silent.
    let (s, _) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{lname}/forget"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "forget without --fenced");
    cluster(&cps[learner]).stop().await;
    wait_until("the node to be reported unreachable", || async {
        node_json(&cps[lead], &lname).await["status"]["ready"] != READY
    })
    .await;
    let before = denylist_len(&cps[lead]);
    let (s, r) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{lname}/forget"),
        Some(json!({ "fenced": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["phase"], "NODE_PHASE_FORGOTTEN", "{r}");
    assert_eq!(
        denylist_len(&cps[lead]),
        before + 1,
        "its certificate is revoked"
    );
    wait_until("the forgotten learner to leave the group", || async {
        !cluster(&cps[lead])
            .node
            .as_ref()
            .unwrap()
            .learners()
            .contains(&cluster(&cps[learner]).identity.raft_id)
    })
    .await;

    // It comes back as itself, with a new certificate, starting its Raft state afresh (D18).
    // A server left, so the CA rotates (D20): before the token is issued, so
    // the token pins the CA that signs, not the one about to be replaced.
    let ca_before = cluster(&cps[lead]).signing_fp();
    let (s, t) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{lname}/rejoin-token"),
        Some(json!({ "raft_intact": false })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{t}");
    {
        use glidex_control_plane::cluster::{net, pki, tokens};
        let pinned = tokens::parse(t["token"].as_str().unwrap())
            .unwrap()
            .2
            .to_string();
        assert_ne!(
            pinned, ca_before,
            "the rotation the forgotten server called for ran before the token"
        );
        let served = pki::public_key_fingerprint(
            &net::fetch_ca_untrusted(&cps[lead].addr.to_string())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            served, pinned,
            "the server already serves the CA the token names"
        );
    }
    let cfg = test_config();
    let out = manage::rejoin(
        &cps[learner].manager,
        &cfg,
        manage::RejoinOptions {
            server: cps[lead].addr,
            token: t["token"].as_str().unwrap().to_string(),
            node_id: None,
            advertise: Some(cps[learner].addr),
            tunnel_ip: None,
            listen: Some(cps[learner].addr),
        },
    )
    .await
    .unwrap();
    assert_eq!(out["raft_fresh"], true, "the rejoin starts Raft afresh");
    let n = node_json(&cps[lead], &lname).await;
    assert_eq!(n["status"]["phase"], "NODE_PHASE_ACTIVE", "{n}");
    assert_eq!(
        n["meta"]["id"],
        cluster(&cps[learner]).identity.node_id,
        "the same node id"
    );
    wait_until("the rejoined server to be a member again", || async {
        let c = cluster(&cps[lead]);
        let rid = cluster(&cps[learner]).identity.raft_id;
        let l = c.node.as_ref().unwrap();
        l.voters().contains(&rid) || l.learners().contains(&rid)
    })
    .await;

    // An empty node is removed: tombstone, certificate denied, out of the group; twice is fine.
    let before = denylist_len(&cps[lead]);
    let (s, r) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{lname}/remove"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["phase"], "NODE_PHASE_REMOVED", "{r}");
    assert!(denylist_len(&cps[lead]) > before);
    wait_until("the removed node to leave the group", || async {
        let c = cluster(&cps[lead]);
        let rid = cluster(&cps[learner]).identity.raft_id;
        let l = c.node.as_ref().unwrap();
        !l.voters().contains(&rid) && !l.learners().contains(&rid)
    })
    .await;
    let (s, r) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{lname}/remove"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(
        (s, r["already"].as_bool()),
        (StatusCode::OK, Some(true)),
        "removing twice is fine"
    );
    // Its id is retired: no rejoin token.
    let (s, _) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{lname}/rejoin-token"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
}

async fn wait_until<F, Fut>(what: &str, f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    wait_within(Duration::from_secs(60), what, f).await
}

/// `wait_until`, for at most `limit`.
async fn wait_within<F, Fut>(limit: Duration, what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + limit;
    while !f().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn the_ca_rotates_and_every_node_renews_before_the_old_one_is_retired() {
    let _one = serial().await;
    let cps = form(3).await;
    // Long operations follow the rotation (no controllers run here), once
    // the cluster is at OP4's level: below it a rotation has none (D32).
    let _runners = run_operations(&cps);
    wait_for_op4_level(&cps).await;
    let lead = leader_index(&cps, &[0, 1, 2]).await;
    let old_fp = cluster(&cps[lead]).signing_fp();
    // Status shows the feature level and whether the ports answer.
    let (s, st) = call(&cps[lead], "GET", "/cluster/status?ports=true", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{st}");
    assert_eq!(st["ports"].as_array().unwrap().len(), 2, "{st}");
    assert!(
        st["ports"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["reachable"] == true),
        "{st}"
    );
    assert!(st["feature_level"].as_u64().unwrap() >= 1);
    assert_eq!(st["clustered"], true, "{st}");
    assert_eq!(st["raft"]["state"], "RAFT_STATE_LEADER", "{st}");
    assert!(num(&st["raft"]["term"]) >= 1, "{st}");
    assert!(st["raft"]["id"].is_string(), "a uint64 is a string: {st}");
    // The CA's expiry and each node's certificate (spec/16-clustering-ui.md §7.6).
    assert!(is_time(&st["ca"]["not_after"]), "{st}");
    // Every node reports ready once it has sent its first report.
    wait_for("every node to report ready", || async {
        let (_, st) = call(&cps[lead], "GET", "/cluster/status", None, &[]).await;
        st["nodes"]
            .as_array()
            .is_some_and(|ns| ns.iter().all(|n| n["ready"] == READY))
    })
    .await;
    let (_, st) = call(&cps[lead], "GET", "/cluster/status", None, &[]).await;
    assert!(
        st["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n["cert"]["current_ca"] == true
                && is_time(&n["cert"]["not_after"])
                && n["ready"] == READY
                && n["phase"] == "NODE_PHASE_ACTIVE"
                && n["role"] == "NODE_ROLE_SERVER"),
        "{st}"
    );
    let (s, r) = call(
        &cps[lead],
        "POST",
        "/cluster/rotate-ca",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let first_fp = r["signing_ca"].as_str().unwrap().to_string();
    assert_ne!(first_fp, old_fp);
    // Tokens pin the new CA from now on.
    assert_eq!(cluster(&cps[lead]).signing_fp(), first_fp);
    // A `rotate-ca` operation follows it (spec/34-operations.md D37), the
    // cluster's, and it can't be cancelled (D38).
    let op = r["operation"]["id"]
        .as_str()
        .expect("an operation")
        .to_string();
    assert_eq!(r["operation"]["kind"], "rotate-ca", "{r}");
    assert_eq!(r["operation"]["target"], "cluster", "{r}");
    let (s, v) = call(
        &cps[lead],
        "POST",
        &format!("/operations/{op}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "conflict", "{v}");
    assert_eq!(v["message"], "a CA rotation can't be cancelled", "{v}");
    assert_eq!(v["details"]["operation"], op.as_str(), "{v}");
    assert!(operation(&cps[lead], &op).spec.cancel.is_none());
    // The leader starts one again meanwhile (as after a server left): the
    // running operation follows the newer CA (O19).
    let again = cluster(&cps[lead])
        .rotate_ca(None, glidex_control_plane::cluster::rotation::SYSTEM_CA)
        .await
        .unwrap();
    let (o, new) = again.operation.expect("the operation");
    assert!(!new, "the running one follows it");
    assert_eq!(o.meta.id, op);
    let new_fp = again.answer["signing_ca"].as_str().unwrap().to_string();
    assert_ne!(new_fp, first_fp);
    assert_eq!(cluster(&cps[lead]).signing_fp(), new_fp);
    // Every node ends up trusting only the new CA, with a certificate it signed.
    wait_until("the old CA to be retired everywhere", || async {
        cps.iter().all(|cp| {
            let c = cluster(cp);
            let trust = c.files.read(c.files.trust()).unwrap_or_default();
            let fps: Vec<String> = glidex_control_plane::cluster::pki::pem_bundle_ders(&trust)
                .unwrap()
                .iter()
                .map(|d| {
                    glidex_control_plane::cluster::pki::issuer_of(d, &trust).unwrap_or_default()
                })
                .collect();
            fps == vec![new_fp.clone()] && c.ca_state().is_some_and(|s| s.retiring.is_empty())
        })
    })
    .await;
    // Every node is now on the new CA as status sees it.
    wait_until("status to show every node renewed", || async {
        let (_, st) = call(&cps[lead], "GET", "/cluster/status", None, &[]).await;
        st["nodes"]
            .as_array()
            .is_some_and(|ns| ns.iter().all(|n| n["cert"]["current_ca"] == true))
    })
    .await;
    // The operation ended done once the old CAs retired, with every node
    // renewed from the newer CA, saying it started again.
    wait_for("the rotation's operation to end", || async {
        !operation(&cps[lead], &op).running()
    })
    .await;
    let o = operation(&cps[lead], &op);
    assert_eq!(
        o.status.state,
        glidex_control_plane::operations::State::Done,
        "{o:?}"
    );
    assert_eq!(o.status.phase, "retired");
    assert_eq!(
        o.status.message,
        format!(
            "every node renewed from CA {}; the old CA is retired (started again with a newer CA)",
            &new_fp[..12]
        )
    );
    assert_eq!(o.meta.created_by, "api:system", "{o:?}");
    // Nothing broke: a write still goes through, from any node, and the CA's old key is gone.
    let (s, _) = create_project(&cps[(lead + 1) % 3], "after-rotation").await;
    assert_eq!(s, StatusCode::CREATED);
    for cp in &cps {
        let c = cluster(cp);
        assert!(!c.files.ca_key().with_extension("key.old").exists());
        let cert = c.files.read(c.files.cert()).unwrap();
        let der = glidex_control_plane::cluster::pki::pem_bundle_ders(&cert)
            .unwrap()
            .remove(0);
        assert_eq!(
            glidex_control_plane::cluster::pki::issuer_of(
                &der,
                &c.files.read(c.files.trust()).unwrap()
            )
            .as_deref(),
            Some(new_fp.as_str())
        );
    }
    // A node can still join, pinned to the new CA.
    let cfg = test_config();
    let extra = new_cp();
    let token = manage::join_token(&cluster(&cps[lead]), NodeRole::Server, 600, false, "test")
        .await
        .unwrap();
    assert!(token.ends_with(&new_fp));
    manage::join(
        &extra.manager,
        &cfg,
        JoinOptions {
            server: cps[lead].addr,
            token,
            role: NodeRole::Server,
            advertise: Some(extra.addr),
            tunnel_ip: None,
            name: Some("cp4".into()),
            listen: Some(extra.addr),
        },
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_node_detaches_with_its_vms_and_the_cluster_lets_go() {
    use glidex_control_plane::cluster::departure::{
        finish_pending, pending_db, pending_sha_file, receipt_file,
    };
    let _one = serial().await;
    let mut cfg = test_config();
    // For a cluster network the detach maps onto one of the node's.
    cfg.cluster.ovn.enabled = true;
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    // The leader's runner follows each detach's operation
    // (spec/34-operations.md D36).
    server.manager.start_controllers();
    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
            listen: Some(agent.addr),
        },
    )
    .await
    .unwrap();
    let link = agent
        .manager
        .node_link()
        .expect("an agent has a link")
        .clone();
    assert!(link.wait_ready(Duration::from_secs(20)).await);
    agent.manager.initialize().await.unwrap();
    agent.manager.start_controllers();
    let (s, cn) = call(
        &server,
        "POST",
        "/networks",
        Some(json!({ "name": "c-web", "mode": "NETWORK_MODE_ISOLATED", "scope": "NETWORK_SCOPE_CLUSTER", "subnet": "10.89.70.0/24" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{cn}");
    let cid = cn["network"]["id"].as_str().unwrap().to_string();
    let mut body = vm_body("travels", "agent1");
    body["networks"] = json!([{ "network": "c-web" }]);
    let (s, vm) = call(&server, "POST", "/vms", Some(body), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    wait_for("the agent to be ready", || async {
        node_json(&server, "agent1").await["status"]["ready"] == READY
    })
    .await;

    // Mapping to a network that isn't a node network of it is refused; nothing freezes.
    let (s, e) = call(
        &server,
        "POST",
        "/nodes/agent1/detach",
        Some(json!({ "map_networks": { "nope": "nada" } })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
    assert_eq!(
        node_json(&server, "agent1").await["status"]["phase"],
        "NODE_PHASE_ACTIVE"
    );

    // Below feature level 6 (a server of the release before), a detach
    // runs as before, without an operation (spec/34-operations.md D32).
    set_feature_level(&server, 5).await;
    let (s, p) = call(
        &server,
        "POST",
        "/nodes/agent1/detach",
        Some(json!({ "timeout_secs": 600 })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    assert!(p["operation"].is_null(), "{p}");
    let (s, a) = call(
        &server,
        "POST",
        "/nodes/agent1/detach",
        Some(json!({ "abort": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{a}");
    assert!(a["operation"].is_null(), "{a}");
    assert!(
        server.manager.operations().list().unwrap().is_empty(),
        "no operation below level 6"
    );
    set_feature_level(&server, glidex_control_plane::node::FEATURE_LEVEL).await;
    wait_for("OP4's operations on", || async {
        server.manager.op4_operations_supported()
    })
    .await;

    // An abort returns the node to Active. The VM's NIC on a cluster network
    // goes with no network mapped for it, and the plan names the network
    // (NICs name networks by id since D24). The detach is an operation
    // (D36), which a repeat answers (D6), and the old abort route cancels
    // (D21's alias rule).
    let (s, p) = call(
        &server,
        "POST",
        "/nodes/agent1/detach",
        Some(json!({ "timeout_secs": 600 })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    assert_eq!(p["vms"], 1, "{p}");
    assert!(is_time(&p["deadline"]), "{p}");
    assert_eq!(p["dropped_networks"], json!([cid]), "{p}");
    assert_eq!(p["network_names"], json!({ cid.as_str(): "c-web" }), "{p}");
    let plan = p["plan"].as_str().unwrap().to_string();
    let op = p["operation"]["id"]
        .as_str()
        .expect("an operation")
        .to_string();
    assert_eq!(p["operation"]["kind"], "detach", "{p}");
    assert_eq!(p["operation"]["state"], "OPERATION_STATE_RUNNING", "{p}");
    assert!(
        p["operation"]["target"]
            .as_str()
            .is_some_and(|t| t.starts_with("node:")),
        "{p}"
    );
    wait_for("the operation to see the plan frozen", || async {
        operation(&server, &op).status.phase == "frozen"
    })
    .await;
    assert_eq!(
        operation(&server, &op).status.message,
        "waiting for agent1 to take its bundle"
    );
    let (s, again) = call(
        &server,
        "POST",
        "/nodes/agent1/detach",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{again}");
    assert_eq!(again["plan"], plan.as_str(), "{again}");
    assert_eq!(again["operation"]["id"], op.as_str(), "{again}");
    let (s, a) = call(
        &server,
        "POST",
        "/nodes/agent1/detach",
        Some(json!({ "abort": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{a}");
    assert_eq!(a["aborted"], plan.as_str(), "{a}");
    assert_eq!(a["operation"]["id"], op.as_str(), "{a}");
    assert!(a["operation"]["cancel_requested_by"].is_string(), "{a}");
    assert_eq!(
        node_json(&server, "agent1").await["status"]["phase"],
        "NODE_PHASE_ACTIVE"
    );
    wait_for("the detach's operation to end", || async {
        !operation(&server, &op).running()
    })
    .await;
    let o = operation(&server, &op);
    assert_eq!(
        (o.status.state, o.status.message.as_str()),
        (
            glidex_control_plane::operations::State::Cancelled,
            "aborted; agent1 stays in the cluster"
        )
    );
    wait_for("the end's audit", || async {
        op_ends(&server, &op).len() == 1
    })
    .await;

    // A cancel through the operation aborts the plan (D36).
    let (s, p) = call(
        &server,
        "POST",
        "/nodes/agent1/detach",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let op = p["operation"]["id"]
        .as_str()
        .expect("an operation")
        .to_string();
    let second = p["plan"].as_str().unwrap().to_string();
    let (s, v) = call(
        &server,
        "POST",
        &format!("/operations/{op}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    wait_for("the cancelled detach to end", || async {
        !operation(&server, &op).running()
    })
    .await;
    assert_eq!(
        operation(&server, &op).status.state,
        glidex_control_plane::operations::State::Cancelled
    );
    assert_eq!(
        node_json(&server, "agent1").await["status"]["phase"],
        "NODE_PHASE_ACTIVE"
    );
    let (_, deps) = call(&server, "GET", "/departures", None, &[]).await;
    assert!(
        deps["departures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["plan"] == second.as_str() && d["state"] == "DEPARTURE_STATE_ABORTED"),
        "{deps}"
    );
    assert!(
        !pending_db(&agent_state_dir(&agent)).exists() || {
            wait_until("the pending database to go", || async {
                !pending_db(&agent_state_dir(&agent)).exists()
            })
            .await;
            true
        }
    );

    // The real thing: the node writes its bundle, the cluster commits and signs a receipt.
    let (s, p) = call(
        &server,
        "POST",
        "/nodes/agent1/detach",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let op = p["operation"]["id"]
        .as_str()
        .expect("an operation")
        .to_string();
    let dir = agent_state_dir(&agent);
    // On a timeout, say where the departure got to: it has failed in CI
    // without saying why.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !receipt_file(&dir).exists() {
        if tokio::time::Instant::now() >= deadline {
            let (_, deps) = call(&server, "GET", "/departures", None, &[]).await;
            let n = node_json(&server, "agent1").await;
            panic!(
                "timed out waiting for the receipt: pending {} (sha {:?}), node phase {}, departures {}",
                pending_db(&dir).exists(),
                std::fs::read_to_string(pending_sha_file(&dir)).ok(),
                n["status"]["phase"],
                deps["departures"]
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let n = node_json(&server, "agent1").await;
    assert_eq!(n["status"]["phase"], "NODE_PHASE_DEPARTED", "{n}");
    // Its operation ends done at the commit, saying what left.
    wait_for("the detach's operation to end", || async {
        !operation(&server, &op).running()
    })
    .await;
    let o = operation(&server, &op);
    assert_eq!(
        (
            o.status.state,
            o.status.phase.as_str(),
            o.status.message.as_str()
        ),
        (
            glidex_control_plane::operations::State::Done,
            "committed",
            "agent1 left the cluster with 1 VM, 0 disks and 0 images; it becomes a standalone host on its own"
        ),
        "{o:?}"
    );
    wait_for("the end's audit", || async {
        op_ends(&server, &op).len() == 1
    })
    .await;
    // The detaches are listed with their state (spec/16-clustering-ui.md §6).
    let (s, deps) = call(&server, "GET", "/departures", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{deps}");
    let deps = deps["departures"].as_array().cloned().unwrap_or_default();
    assert!(
        deps.iter().any(|d| d["node_name"] == "agent1"
            && d["state"] == "DEPARTURE_STATE_COMMITTED"
            && d["acknowledged"] == true
            && is_time(&d["started_at"])),
        "{deps:?}"
    );
    assert!(
        deps.iter().any(|d| d["state"] == "DEPARTURE_STATE_ABORTED"
            && d["plan"] == plan.as_str()
            && d["network_names"][cid.as_str()] == "c-web"),
        "{deps:?}"
    );
    assert!(
        n["status"]["departed_ids"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| *x == id.as_str()),
        "{n}"
    );
    let (s, _) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "the cluster forgot the VM");
    // The departed node's id is retired: no rejoin token.
    let (s, _) = call(
        &server,
        "POST",
        "/nodes/agent1/rejoin-token",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Restart standalone (on a copy of what the node left on disk): the host owns the VM, as `local`.
    let fresh = tempfile::tempdir().unwrap();
    std::fs::copy(pending_db(&dir), pending_db(fresh.path())).unwrap();
    std::fs::copy(receipt_file(&dir), receipt_file(fresh.path())).unwrap();
    std::fs::copy(pending_sha_file(&dir), pending_sha_file(fresh.path())).unwrap();
    std::fs::create_dir_all(fresh.path().join("cluster")).unwrap();
    std::fs::copy(
        dir.join("cluster/ca.crt"),
        fresh.path().join("cluster/ca.crt"),
    )
    .unwrap();
    std::fs::write(fresh.path().join("glidex.db"), b"the old cluster cache").unwrap();
    assert!(finish_pending(&fresh.path().join("glidex.db")).unwrap());
    assert!(
        !fresh.path().join("cluster").exists(),
        "identity, certificates and the CA key are gone"
    );
    let standalone = common::with_db_path(fresh.path().join("glidex.db")).unwrap();
    standalone.initialize().await.unwrap();
    let vms = standalone.list_vms().await;
    assert_eq!(vms.len(), 1, "{vms:?}");
    assert_eq!(
        (
            vms[0].id.as_str(),
            vms[0].status.placement.as_ref().map(|p| p.node.as_str())
        ),
        (id.as_str(), Some("local"))
    );
    // A receipt that isn't the cluster's is not honoured.
    let other = tempfile::tempdir().unwrap();
    std::fs::copy(pending_db(&dir), pending_db(other.path())).unwrap();
    let mut r: Value = serde_json::from_slice(&std::fs::read(receipt_file(&dir)).unwrap()).unwrap();
    r["revision"] = json!(1);
    std::fs::write(receipt_file(other.path()), r.to_string()).unwrap();
    std::fs::create_dir_all(other.path().join("cluster")).unwrap();
    std::fs::copy(
        dir.join("cluster/ca.crt"),
        other.path().join("cluster/ca.crt"),
    )
    .unwrap();
    assert!(finish_pending(&other.path().join("glidex.db")).is_err());
    // Nor is a pending database other than the bundle the receipt names.
    let third = tempfile::tempdir().unwrap();
    std::fs::copy(pending_db(&dir), pending_db(third.path())).unwrap();
    std::fs::copy(receipt_file(&dir), receipt_file(third.path())).unwrap();
    std::fs::write(pending_sha_file(third.path()), "0".repeat(64)).unwrap();
    std::fs::create_dir_all(third.path().join("cluster")).unwrap();
    std::fs::copy(
        dir.join("cluster/ca.crt"),
        third.path().join("cluster/ca.crt"),
    )
    .unwrap();
    assert!(finish_pending(&third.path().join("glidex.db")).is_err());
}

fn agent_state_dir(cp: &Cp) -> std::path::PathBuf {
    cp.manager.db_path().parent().unwrap().to_path_buf()
}

/// A copy of a node's files, as the host has them: identity, certificates
/// and its cache. The live manager keeps the database open.
fn copy_node_files(cp: &Cp) -> tempfile::TempDir {
    let state = agent_state_dir(cp);
    let copy = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(copy.path().join("cluster")).unwrap();
    for f in ["identity.json", "ca.crt", "node.key", "node.crt"] {
        std::fs::copy(
            state.join("cluster").join(f),
            copy.path().join("cluster").join(f),
        )
        .unwrap();
    }
    let snap = copy.path().join("snap");
    manage::export_snapshot(&cp.manager.database(), &snap).unwrap();
    let db = glidex_control_plane::store::Db::create(copy.path().join("glidex.db")).unwrap();
    db.install_dump(
        &mut std::io::BufReader::new(std::fs::File::open(&snap).unwrap()),
        0,
        |_| Ok(()),
    )
    .unwrap();
    copy
}

/// A removed agent has no API of its own (the servers refuse it), so it
/// leaves offline: only once the cluster confirms the removal (§5.5 step 3).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_removed_agent_leaves_offline_once_a_server_confirms_it() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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
    // Its cache says Active, as a host's does when the removal's write
    // (which also revoked its certificate) never reached it.
    let before = copy_node_files(&agent);

    // Still a member: local root can't make it leave (D14).
    let e = manage::leave_removed_offline(&before.path().join("glidex.db"))
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("still has this node as a member"),
        "{e}"
    );
    assert!(
        before.path().join("cluster/identity.json").exists(),
        "nothing changed"
    );

    let (s, r) = call(
        &server,
        "POST",
        "/nodes/agent1/remove",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    // The servers now refuse the node, and say why.
    let r = cluster(&agent)
        .client
        .request_timeout(
            &server.addr.to_string(),
            hyper::Method::GET,
            "/cluster/v1/list",
            &[],
            bytes::Bytes::new(),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(
        (r.status, body["error"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("node_removed")),
        "{body}"
    );
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("glidex-install --leave"),
        "{body}"
    );

    // Offline, from the stale cache: a server confirms it, and the host is standalone and empty.
    let (name, confirmed) = manage::leave_removed_offline(&before.path().join("glidex.db"))
        .await
        .unwrap();
    assert_eq!(name, "agent1");
    assert!(
        confirmed.contains("refuses its certificate as revoked"),
        "{confirmed}"
    );
    assert!(
        !before.path().join("cluster").exists(),
        "identity, certificates and key are gone"
    );
    let standalone = common::with_db_path(before.path().join("glidex.db")).unwrap();
    standalone.initialize().await.unwrap();
    assert!(standalone.cluster().is_none());
    assert!(standalone.list_vms().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_node_that_left_on_its_own_is_forgotten_as_departed_and_its_bundle_can_be_built_offline()
{
    use glidex_control_plane::cluster::departure::{offline_detach, pending_db};
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
            listen: Some(agent.addr),
        },
    )
    .await
    .unwrap();
    let link = agent
        .manager
        .node_link()
        .expect("an agent has a link")
        .clone();
    assert!(link.wait_ready(Duration::from_secs(20)).await);
    agent.manager.initialize().await.unwrap();
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_body("left-behind", "agent1")),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    wait_for("the VM in the agent's cache", || async {
        agent.manager.list_vms().await.iter().any(|v| v.id == id)
    })
    .await;

    // The cluster can't tell a departed node from a partitioned one while it is still reporting.
    let (s, _) = call(
        &server,
        "POST",
        "/nodes/agent1/detach",
        Some(json!({ "departed": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // The host builds its bundle from its cache (what the installer's offline path does).
    // Run on a copy of its files: the live manager still has the database open.
    let copy = copy_node_files(&agent);
    let bundle = offline_detach(&copy.path().join("glidex.db")).unwrap();
    assert_eq!(bundle.vm_ids, vec![id.clone()]);
    assert!(
        !copy.path().join("cluster").exists() && !pending_db(copy.path()).exists(),
        "switched and cleaned up"
    );
    let standalone = common::with_db_path(copy.path().join("glidex.db")).unwrap();
    standalone.initialize().await.unwrap();
    assert_eq!(standalone.list_vms().await.len(), 1);

    // Now the agent really is gone: the cluster records that it left, not that it was lost.
    cluster(&agent).stop().await;
    wait_until("the node to be silent", || async {
        node_json(&server, "agent1").await["status"]["ready"] != READY
    })
    .await;
    let (s, r) = call(
        &server,
        "POST",
        "/nodes/agent1/detach",
        Some(json!({ "departed": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(
        (r["phase"].as_str(), r["vms"].as_u64()),
        (Some("NODE_PHASE_DEPARTED"), Some(1)),
        "{r}"
    );
    let (s, _) = call(&server, "GET", &format!("/vms/{id}"), None, &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_detached_host_imports_into_another_cluster_with_its_vm_after_approval() {
    use glidex_control_plane::cluster::departure::{
        finish_pending, pending_db, pending_sha_file, receipt_file,
    };
    let _one = serial().await;
    let cfg = test_config();

    // Cluster A, an agent with a VM on it, and the agent detaching with it.
    let a = new_cp();
    manage::init(
        &a.manager,
        &cfg,
        InitOptions {
            advertise: Some(a.addr),
            tunnel_ip: None,
            listen: Some(a.addr),
        },
    )
    .await
    .unwrap();
    a.manager.initialize().await.unwrap();
    let agent = new_cp();
    let token = manage::join_token(&cluster(&a), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: a.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("mover".into()),
            listen: Some(agent.addr),
        },
    )
    .await
    .unwrap();
    let link = agent
        .manager
        .node_link()
        .expect("an agent has a link")
        .clone();
    assert!(link.wait_ready(Duration::from_secs(20)).await);
    agent.manager.initialize().await.unwrap();
    let (s, vm) = call(&a, "POST", "/vms", Some(vm_body("traveller", "mover")), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    let src_project = vm_of(&vm)["project"].as_str().unwrap().to_string();
    wait_for("the agent to be ready", || async {
        node_json(&a, "mover").await["status"]["ready"] == READY
    })
    .await;
    let (s, p) = call(&a, "POST", "/nodes/mover/detach", Some(json!({})), &[]).await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let dir = agent_state_dir(&agent);
    wait_until("the receipt", || async { receipt_file(&dir).exists() }).await;
    let fresh = tempfile::tempdir().unwrap();
    std::fs::copy(pending_db(&dir), pending_db(fresh.path())).unwrap();
    std::fs::copy(receipt_file(&dir), receipt_file(fresh.path())).unwrap();
    std::fs::copy(pending_sha_file(&dir), pending_sha_file(fresh.path())).unwrap();
    std::fs::create_dir_all(fresh.path().join("cluster")).unwrap();
    std::fs::copy(
        dir.join("cluster/ca.crt"),
        fresh.path().join("cluster/ca.crt"),
    )
    .unwrap();
    std::fs::write(fresh.path().join("glidex.db"), b"old").unwrap();
    assert!(finish_pending(&fresh.path().join("glidex.db")).unwrap());
    let host = common::with_db_path(fresh.path().join("glidex.db")).unwrap();
    host.initialize().await.unwrap();
    assert_eq!(host.list_vms().await.len(), 1);

    // Cluster B takes it in, if an administrator approves.
    let b = new_cp();
    manage::init(
        &b.manager,
        &cfg,
        InitOptions {
            advertise: Some(b.addr),
            tunnel_ip: None,
            listen: Some(b.addr),
        },
    )
    .await
    .unwrap();
    b.manager.initialize().await.unwrap();
    let plain = manage::join_token(&cluster(&b), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    let host_addr: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let refused = manage::join_import(
        &host,
        &cfg,
        manage::ImportOptions {
            server: b.addr,
            token: plain,
            advertise: Some(host_addr),
            tunnel_ip: None,
            name: Some("imported".into()),
            listen: Some(host_addr),
            wait: Duration::from_secs(5),
        },
    )
    .await;
    assert!(
        refused.is_err(),
        "a token without --allow-import can't import"
    );
    assert!(host.cluster().is_none(), "the host is untouched");
    let token = manage::join_token(&cluster(&b), NodeRole::Agent, 600, true, "test")
        .await
        .unwrap();
    let (h2, cfg2, b_addr) = (host.clone(), cfg.clone(), b.addr);
    let join = tokio::spawn(async move {
        manage::join_import(
            &h2,
            &cfg2,
            manage::ImportOptions {
                server: b_addr,
                token,
                advertise: Some(host_addr),
                tunnel_ip: None,
                name: Some("imported".into()),
                listen: Some(host_addr),
                wait: Duration::from_secs(90),
            },
        )
        .await
    });
    // The plan appears, with the checks it failed: B has its own project called "default".
    wait_until("the import plan", || async {
        let (_, v) = call(&b, "GET", "/imports", None, &[]).await;
        v["plans"].as_array().is_some_and(|a| !a.is_empty())
    })
    .await;
    let (_, listed) = call(&b, "GET", "/imports", None, &[]).await;
    let plan = listed["plans"][0].clone();
    let pid = plan["plan"].as_str().unwrap().to_string();
    assert_eq!(plan["state"], "IMPORT_STATE_PENDING", "{plan}");
    assert!(
        is_time(&plan["created_at"]) && is_time(&plan["expires_at"]),
        "{plan}"
    );
    assert_eq!(plan["summary"]["vms"], 1, "{plan}");
    assert!(
        plan["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().unwrap().contains("exists with another id")),
        "{plan}"
    );
    // One plan's view says what it brings, for the mapping editor (spec/16-clustering-ui.md §7.4).
    let (s, one) = call(&b, "GET", &format!("/imports/{pid}"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{one}");
    assert_eq!(one["plan"]["plan"], pid.as_str(), "{one}");
    let one = &one["plan"];
    assert!(
        one["sources"]["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == src_project.as_str()),
        "{one}"
    );
    assert_eq!(one["sources"]["vms"].as_array().unwrap().len(), 1, "{one}");
    let (s, e) = call(
        &b,
        "POST",
        &format!("/imports/{pid}/approve"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    let (s, _) = call(&b, "GET", &format!("/vms/{id}"), None, &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "nothing is live before approval");
    // Merge into B's default project; a dry run says it would work.
    let mapping = json!({ "projects": { src_project.clone(): "default" } });
    let (s, d) = call(
        &b,
        "POST",
        &format!("/imports/{pid}/approve"),
        Some(json!({ "projects": { src_project.clone(): "default" }, "dry_run": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{d}");
    assert!(d["plan"].is_object(), "{d}");
    assert!(d["plan"].get("problems").is_none(), "no problems: {d}");
    assert_eq!(d["plan"]["state"], "IMPORT_STATE_PENDING", "a dry run: {d}");
    let (s, done) = call(
        &b,
        "POST",
        &format!("/imports/{pid}/approve"),
        Some(mapping),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{done}");
    assert_eq!(done["plan"]["state"], "IMPORT_STATE_COMMITTED", "{done}");
    let out = join.await.unwrap().unwrap();
    // The VM is the cluster's now, with its id, placed on the new node, in B's default project.
    let (s, v) = call(&b, "GET", &format!("/vms/{id}"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let v = vm_of(&v).clone();
    assert_eq!(v["node"], out["node_id"], "{v}");
    let (_, projects) = call(&b, "GET", "/projects", None, &[]).await;
    let default_id = projects["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "default")
        .unwrap()["id"]
        .clone();
    assert_eq!(
        v["project"], default_id,
        "merged into the existing project: {v}"
    );
    let n = node_json(&b, "imported").await;
    assert_eq!(n["spec"]["role"], "NODE_ROLE_AGENT", "{n}");
    assert!(host.cluster().is_some(), "the host is a node of B now");
    // §5.9 step 6: the node's first report confirms the import, which makes
    // it Active and schedulable without an undrain (#795).
    let nid = out["node_id"].as_str().unwrap().to_string();
    let rec = || b.manager.nodes().get(&nid).unwrap().unwrap();
    wait_for("the imported node to confirm and become Active", || async {
        let n = rec();
        n.status.phase == NodePhase::Active && !n.spec.unschedulable
    })
    .await;
    let n = rec();
    assert!(!n.status.awaiting_confirmation, "{n:?}");
    assert_eq!(
        n.status.features.feature_level,
        glidex_control_plane::node::FEATURE_LEVEL,
        "it reported itself"
    );
    // A person's drain after the import stands at the node's next report.
    let (s, v) = call(&b, "POST", &format!("/nodes/{nid}/drain"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["phase"], "NODE_PHASE_DRAINING", "{v}");
    let mut report = rec();
    report.status.capacity.cpus += 1;
    report.meta.resource_version += 1;
    let ws = glidex_control_plane::store::WriteSet {
        format: 1,
        origin: glidex_control_plane::store::Origin::Controller,
        ops: vec![glidex_control_plane::store::Op::Put {
            table: glidex_control_plane::store::TableId::Nodes,
            key: nid.as_bytes().to_vec(),
            value: serde_json::to_vec(&report).unwrap(),
        }],
    };
    let r = host
        .cluster()
        .unwrap()
        .client
        .request(
            &b.addr.to_string(),
            hyper::Method::POST,
            "/cluster/v1/status-write",
            &[("content-type", "application/json".into())],
            serde_json::to_vec(&ws).unwrap().into(),
        )
        .await
        .unwrap();
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let n = rec();
    assert_eq!(
        n.status.capacity.cpus, report.status.capacity.cpus,
        "reported"
    );
    assert_eq!(n.status.phase, NodePhase::Draining, "the drain stands");
    assert!(n.spec.unschedulable);
    assert!(
        std::path::Path::new(out["backup"].as_str().unwrap()).exists(),
        "its standalone records were kept"
    );
    // The plan can't be approved twice.
    let (s, _) = call(
        &b,
        "POST",
        &format!("/imports/{pid}/approve"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn the_last_node_dissolves_the_cluster_and_keeps_everything() {
    use glidex_control_plane::cluster::departure::{
        finish_pending, pending_db, pending_sha_file, receipt_file,
    };
    let _one = serial().await;
    let cfg = test_config();
    let a = new_cp();
    manage::init(
        &a.manager,
        &cfg,
        InitOptions {
            advertise: Some(a.addr),
            tunnel_ip: None,
            listen: Some(a.addr),
        },
    )
    .await
    .unwrap();
    a.manager.initialize().await.unwrap();
    let (s, vm) = call(&a, "POST", "/vms", Some(vm_unpinned("keeper")), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    wait_for("the VM to be placed", || async {
        call(&a, "GET", &format!("/vms/{id}"), None, &[]).await.1["vm"]["node"].is_string()
    })
    .await;
    // It needs confirmation, and refuses while another node is a member.
    let (s, _) = call(&a, "POST", "/cluster/dissolve", Some(json!({})), &[]).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let agent = new_cp();
    let token = manage::join_token(&cluster(&a), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: a.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("other".into()),
            listen: Some(agent.addr),
        },
    )
    .await
    .unwrap();
    let (s, e) = call(
        &a,
        "POST",
        "/cluster/dissolve",
        Some(json!({ "force": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(e["message"].as_str().unwrap().contains("other"), "{e}");
    let (s, _) = call(&a, "POST", "/nodes/other/remove", Some(json!({})), &[]).await;
    assert_eq!(s, StatusCode::OK);
    // Now it ends: a final snapshot, and a standalone database with the VM.
    let (s, d) = call(
        &a,
        "POST",
        "/cluster/dissolve",
        Some(json!({ "force": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{d}");
    assert_eq!(d["vms"], 1, "{d}");
    let dir = agent_state_dir(&a);
    assert!(std::path::Path::new(d["snapshot"].as_str().unwrap()).exists());
    let fresh = tempfile::tempdir().unwrap();
    std::fs::copy(pending_db(&dir), pending_db(fresh.path())).unwrap();
    std::fs::copy(receipt_file(&dir), receipt_file(fresh.path())).unwrap();
    std::fs::copy(pending_sha_file(&dir), pending_sha_file(fresh.path())).unwrap();
    std::fs::create_dir_all(fresh.path().join("cluster")).unwrap();
    std::fs::copy(
        dir.join("cluster/ca.crt"),
        fresh.path().join("cluster/ca.crt"),
    )
    .unwrap();
    std::fs::write(fresh.path().join("glidex.db"), b"old").unwrap();
    assert!(finish_pending(&fresh.path().join("glidex.db")).unwrap());
    let host = common::with_db_path(fresh.path().join("glidex.db")).unwrap();
    host.initialize().await.unwrap();
    assert_eq!(
        host.list_vms()
            .await
            .iter()
            .map(|v| v.id.as_str())
            .collect::<Vec<_>>(),
        vec![id.as_str()]
    );
}

/// A host's UI socket, with `ui_user` set to whoever runs the test so the
/// peer check passes.
fn ui_router(cp: &Cp, cluster_ui_url: Option<&str>) -> axum::Router {
    let mut cfg = Config {
        ui_user: nix::unistd::User::from_uid(nix::unistd::getuid())
            .unwrap()
            .unwrap()
            .name,
        ..Default::default()
    };
    cfg.cluster.ui_url = cluster_ui_url.map(String::from);
    let auth =
        glidex_control_plane::auth::AuthService::disabled_with(cp.manager.database(), cfg).unwrap();
    glidex_control_plane::api::router(Arc::new(glidex_control_plane::api::App {
        manager: cp.manager.clone(),
        auth,
    }))
}

async fn via_ui(
    router: &axum::Router,
    method: &str,
    uri: &str,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    via_ui_with(router, method, uri, &[], None).await
}

async fn via_ui_with(
    router: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let mut req = b
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    req.extensions_mut()
        .insert(glidex_control_plane::api::Listener::Ui);
    req.extensions_mut()
        .insert(glidex_control_plane::api::PeerUid(
            nix::unistd::getuid().as_raw(),
        ));
    let resp = router.clone().oneshot(req).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// spec/28-host-page.md: a server publishes its UI's address, which reaches
/// the agent; the agent's UI points browsers there and serves no API; a
/// server's UI runs host-only requests on the node they name (W2), and
/// still takes what older agents relay (W6), never a principal they claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn an_agents_ui_points_at_a_server_whose_ui_acts_on_the_agent() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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
    let server_id = cluster(&server).identity.node_id.clone();
    let agent_id = cluster(&agent).identity.node_id.clone();
    let ui = ui_router(&agent, None);
    let server_ui = ui_router(&server, None);

    // W3: the server publishes what its glidex-ui reports, and the agent
    // learns it from the replicated node record.
    let (s, _, v) = via_ui_with(
        &server_ui,
        "PUT",
        "/ui/self",
        &[("content-type", "application/json")],
        Some(json!({"url": "https://Server1.example.ts.net:5173"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v.get("redirect").is_none(),
        "a server redirects nowhere: {v}"
    );
    wait_for("the agent to see the server's UI address", || async {
        let (_, _, v) = via_ui_with(&ui, "PUT", "/ui/self", &[], Some(json!({}))).await;
        v["redirect"] == "https://server1.example.ts.net:5173"
    })
    .await;
    let (_, _, v) = via_ui_with(&ui, "PUT", "/ui/self", &[], Some(json!({}))).await;
    assert_eq!(v["home"], format!("/hosts/{agent_id}"), "{v}");
    assert_eq!(v["servers"][0], server.addr.to_string(), "{v}");
    let agent_rec = node_json(&server, &agent_id).await;
    assert!(
        agent_rec["status"].get("ui_url").is_none(),
        "agents publish none: {agent_rec}"
    );

    // W5: the agent's UI socket serves no API, and says where to go.
    let (s, _, v) = via_ui(&ui, "GET", "/vms").await;
    assert_eq!(s, StatusCode::MISDIRECTED_REQUEST, "{v}");
    assert_eq!(v["error"], "use_a_server", "{v}");
    assert_eq!(
        v["details"]["location"], "https://server1.example.ts.net:5173",
        "{v}"
    );
    // The agent's own API socket (a host that joined without restarting):
    // the cluster won't record a Unix user of another host, so a local login
    // says where to log in instead of failing with a 500.
    let mut cfg = Config::default();
    let group = nix::unistd::Group::from_gid(nix::unistd::getgid())
        .unwrap()
        .unwrap()
        .name;
    (cfg.users_group, cfg.admin_group) = (group.clone(), group);
    let no_site_policies = tempfile::tempdir().unwrap();
    cfg.authz.policy_files_dir = no_site_policies.path().to_path_buf();
    let auth = glidex_control_plane::auth::AuthService::new(agent.manager.database(), cfg).unwrap();
    let api = glidex_control_plane::api::router(Arc::new(glidex_control_plane::api::App {
        manager: agent.manager.clone(),
        auth,
    }));
    let mut req = Request::builder()
        .uri("/cluster/status")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(glidex_control_plane::api::Listener::Api);
    req.extensions_mut()
        .insert(glidex_control_plane::api::PeerUid(
            nix::unistd::getuid().as_raw(),
        ));
    let resp = api.oneshot(req).await.unwrap();
    let status = resp.status();
    let body: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes())
        .unwrap_or(Value::Null);
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("agent_no_local_api")),
        "{body}"
    );
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("gxctl auth login --url https://127.0.0.1:8841"),
        "{body}"
    );

    // W2: host-only paths on the server's UI run on the node they name.
    let target = [("x-glidex-target-node", agent_id.as_str())];
    let (s, h, v) = via_ui_with(&server_ui, "GET", "/system/reconcile", &target, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        h["x-glidex-served-by"],
        agent_id.as_str(),
        "ran on the agent"
    );
    // So do the host family's RPCs (gRPC-Web, the UI socket's protocol).
    let mut frame = vec![0u8];
    frame.extend_from_slice(&2u32.to_be_bytes());
    frame.extend_from_slice(b"{}");
    let mut req = Request::builder()
        .method("POST")
        .uri("/glidex.host.v1.PciService/ListPciDevices")
        .header("content-type", "application/grpc-web+json")
        .header("x-grpc-web", "1")
        .header("x-glidex-target-node", agent_id.as_str())
        .body(Body::from(frame))
        .unwrap();
    req.extensions_mut()
        .insert(glidex_control_plane::api::Listener::Ui);
    req.extensions_mut()
        .insert(glidex_control_plane::api::PeerUid(
            nix::unistd::getuid().as_raw(),
        ));
    let resp = server_ui.clone().oneshot(req).await.unwrap();
    let (s, h) = (resp.status(), resp.headers().clone());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    let tail = &text[text.len().saturating_sub(200)..];
    assert_eq!(s, StatusCode::OK, "{tail}");
    assert!(text.contains("\"devices\""), "{tail}");
    assert!(text.contains("grpc-status: 0"), "{tail}");
    assert_eq!(
        h["x-glidex-served-by"],
        agent_id.as_str(),
        "the RPC ran on the agent"
    );
    // Naming the server itself, or nothing, runs here.
    let me = [("x-glidex-target-node", server_id.as_str())];
    let (s, h, _) = via_ui_with(&server_ui, "GET", "/system/reconcile", &me, None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.get("x-glidex-served-by").is_none());
    let (s, h, _) = via_ui(&server_ui, "GET", "/cluster/status").await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.get("x-glidex-served-by").is_none());
    // A path that isn't about one host, or a node that doesn't exist.
    for (uri, node) in [("/vms", agent_id.as_str()), ("/system/reconcile", "nope")] {
        let (s, _, v) = via_ui_with(
            &server_ui,
            "GET",
            uri,
            &[("x-glidex-target-node", node)],
            None,
        )
        .await;
        assert_eq!(
            (s, v["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("bad_target_node")),
            "{uri} {node}: {v}"
        );
    }

    // W8: servers no longer serve UI requests an agent relays. The path
    // falls to the server-to-server forwarding route, which agents may not use.
    for path in [
        format!("/cluster/v1/ui/nodes/{agent_id}"),
        "/cluster/v1/ui".into(),
    ] {
        let r = cluster(&agent)
            .client
            .request(
                &server.addr.to_string(),
                axum::http::Method::GET,
                &path,
                &[],
                bytes::Bytes::new(),
            )
            .await
            .unwrap();
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
    }
    // Nor may a node send another node's host what it authorized (servers only).
    let r = cluster(&agent)
        .client
        .request(
            &server.addr.to_string(),
            axum::http::Method::GET,
            "/cluster/v1/host/system/reconcile",
            &[("x-glidex-authorized", "readSystemStatus".to_string())],
            bytes::Bytes::new(),
        )
        .await
        .unwrap();
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

/// W2 and W4 on a standalone host: it acts only on itself; a custom
/// address is published and handed to glidex-ui as a Host to accept.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_standalone_ui_targets_only_itself_and_publishes_a_custom_address() {
    let _one = serial().await;
    let host = new_cp();
    host.manager.initialize().await.unwrap();
    let ui = ui_router(&host, Some("https://glidex.example.com/"));
    let me = host.manager.local_node_id();
    let (s, _, v) = via_ui_with(
        &ui,
        "GET",
        "/system/reconcile",
        &[("x-glidex-target-node", me.as_str())],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, _, v) = via_ui_with(
        &ui,
        "GET",
        "/system/reconcile",
        &[("x-glidex-target-node", "other")],
        None,
    )
    .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("bad_target_node")),
        "{v}"
    );
    // The custom address wins over what glidex-ui reports.
    let (s, _, v) = via_ui_with(
        &ui,
        "PUT",
        "/ui/self",
        &[],
        Some(json!({"url": "https://host1.example.ts.net:5173"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["extra_hosts"], json!(["glidex.example.com"]), "{v}");
    // What the next self-report writes (the cluster test sees it replicate).
    assert_eq!(
        host.manager.ui_url().as_deref(),
        Some("https://glidex.example.com")
    );
    // Only glidex-ui's own requests: any other peer is refused.
    let mut req = Request::builder()
        .method("PUT")
        .uri("/ui/self")
        .body(Body::from("{}"))
        .unwrap();
    req.extensions_mut()
        .insert(glidex_control_plane::api::Listener::Ui);
    req.extensions_mut()
        .insert(glidex_control_plane::api::PeerUid(u32::MAX - 1));
    assert_eq!(
        ui.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

/// W3 across a restart (a one-server cluster): a server keeps the address it last published
/// until glidex-ui reports one, so glidex-ui reporting the same address
/// again writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_restart_keeps_the_published_ui_address() {
    let _one = serial().await;
    let cfg = test_config();
    let host = new_cp();
    manage::init(
        &host.manager,
        &cfg,
        InitOptions {
            advertise: Some(host.addr),
            tunnel_ip: None,
            listen: Some(host.addr),
        },
    )
    .await
    .unwrap();
    host.manager.initialize().await.unwrap();
    let ui_with_fallback = |cp: &Cp| {
        let mut cfg = Config {
            ui_user: nix::unistd::User::from_uid(nix::unistd::getuid())
                .unwrap()
                .unwrap()
                .name,
            ..Default::default()
        };
        cfg.auth.allowed_origins = vec!["https://fallback.example".into()];
        let auth =
            glidex_control_plane::auth::AuthService::disabled_with(cp.manager.database(), cfg)
                .unwrap();
        glidex_control_plane::api::router(Arc::new(glidex_control_plane::api::App {
            manager: cp.manager.clone(),
            auth,
        }))
    };
    let reported = json!({"url": "https://host1.example.ts.net:5173"});
    let ui = ui_with_fallback(&host);
    assert_eq!(
        host.manager.ui_url().as_deref(),
        Some("https://fallback.example"),
        "nothing published yet: the first allowed origin"
    );
    let (s, _, v) = via_ui_with(&ui, "PUT", "/ui/self", &[], Some(reported.clone())).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // The changed address is written by a self-report of its own.
    let me = host.manager.local_node_id();
    let published = || {
        host.manager
            .nodes()
            .get(&me)
            .unwrap()
            .filter(|n| n.status.ui_url.as_deref() == Some("https://host1.example.ts.net:5173"))
    };
    wait_for("the reported address to be published", || async {
        published().is_some()
    })
    .await;
    let before = published().unwrap();

    // A restarted process holds no address yet, and reports itself while it
    // loads, before the router sets one: that keeps the published address.
    host.manager.set_ui_url(None);
    host.manager.report_self().unwrap();
    assert_eq!(
        host.manager
            .nodes()
            .get(&me)
            .unwrap()
            .unwrap()
            .meta
            .resource_version,
        before.meta.resource_version,
        "the startup report kept the published address"
    );
    // Then it builds the router again over the same store.
    let ui = ui_with_fallback(&host);
    assert_eq!(
        host.manager.ui_url().as_deref(),
        Some("https://host1.example.ts.net:5173"),
        "the published address stands, not the fallback"
    );
    host.manager.report_self().unwrap();
    let (s, _, v) = via_ui_with(&ui, "PUT", "/ui/self", &[], Some(reported)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    host.manager.report_self().unwrap();
    let after = host.manager.nodes().get(&me).unwrap().unwrap();
    assert_eq!(
        after.meta.resource_version, before.meta.resource_version,
        "the node record is not written again"
    );
}

/// spec/16-clustering-ui.md §8a: OVN as a cluster setting. Enabling is refused
/// while a node lacks OVN, reaches an agent without a restart, and can't be
/// undone while a cluster network exists; a cluster enabled by its file is
/// moved to the setting by the leader.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn ovn_is_a_cluster_setting_every_node_follows() {
    use glidex_control_plane::store::{Origin, TableId};
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let agent = new_cp();
    agent.manager.configure(&cfg);
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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

    let (s, v) = call(&server, "GET", "/cluster/settings/ovn", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (
            v["enabled"].as_bool().unwrap_or(false),
            v["source"].as_str()
        ),
        (false, Some("OVN_SETTINGS_SOURCE_NONE")),
        "{v}"
    );

    // The nodes report whether OVN is installed; one that says it isn't blocks enabling.
    let set_ovn = |cp: &Cp, id: &str, version: Option<&str>, central: bool| {
        let db = cp.manager.database();
        let raw = {
            let txn = db.begin_read().unwrap();
            let t = txn.open_table(TableId::Nodes.definition()).unwrap();
            let v = t.get(id).unwrap().unwrap();
            v.value().to_vec()
        };
        let mut n: Value = serde_json::from_slice(&raw).unwrap();
        n["status"]["versions"]["ovn"] = json!(version);
        n["status"]["features"]["ovn_central"] = json!(central);
        db.write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Nodes.definition())?
                    .insert(id, n.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    };
    let (sid, aid) = (
        server.manager.local_node_id(),
        agent.manager.local_node_id(),
    );
    set_ovn(&server, &sid, Some("24.03.2"), true);
    set_ovn(&server, &aid, None, false);
    let (s, v) = call(
        &server,
        "PUT",
        "/cluster/settings/ovn",
        Some(json!({ "enabled": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["message"].as_str().unwrap().contains("agent1"), "{v}");
    set_ovn(&server, &aid, Some("24.03.2"), false);

    // A bad edge is refused before anything is written.
    let edge = json!({ "physnet": "uplink", "external_cidr": "192.0.2.0/24", "gateway": "198.51.100.1", "external_ip": "192.0.2.50", "gateway_nodes": ["agent1"] });
    let (s, v) = call(
        &server,
        "PUT",
        "/cluster/settings/ovn",
        Some(json!({ "enabled": true, "edge": edge })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");

    // On: written once, followed by the agent without a restart.
    let (s, v) = call(
        &server,
        "PUT",
        "/cluster/settings/ovn",
        Some(json!({ "enabled": true, "dns_servers": ["192.0.2.53"] })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["enabled"].as_bool(), v["source"].as_str()),
        (Some(true), Some("OVN_SETTINGS_SOURCE_CLUSTER")),
        "{v}"
    );
    assert_eq!(v["settings"]["dns_servers"], json!(["192.0.2.53"]), "{v}");
    assert!(is_time(&v["settings"]["updated_at"]), "{v}");
    assert!(server.manager.ovn_enabled());
    wait_for("the agent to follow the setting", || async {
        agent.manager.ovn_enabled()
    })
    .await;

    // The settings a GET returns go back as they are: the PUT ignores
    // updated_by and updated_at rather than refusing them.
    let (_, v) = call(&server, "GET", "/cluster/settings/ovn", None, &[]).await;
    assert!(v["settings"]["updated_by"].is_string(), "{v}");
    let (s, w) = call(
        &server,
        "PUT",
        "/cluster/settings/ovn",
        Some(v["settings"].clone()),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{w}");
    assert_eq!(w["enabled"], true, "{w}");

    // Off is refused while a cluster network exists.
    let (s, n) = call(&server, "POST", "/networks", Some(json!({ "name": "c-net", "mode": "NETWORK_MODE_ISOLATED", "scope": "NETWORK_SCOPE_CLUSTER", "subnet": "10.89.40.0/24" })), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{n}");
    let (s, v) = call(
        &server,
        "PUT",
        "/cluster/settings/ovn",
        Some(json!({ "enabled": false })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["message"].as_str().unwrap().contains("c-net"), "{v}");

    // Anyone signed in may ask whether OVN is on (the network form does).
    let (s, v) = call(&agent, "GET", "/cluster/settings/ovn", None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["enabled"], true, "{v}");
    assert!(
        !v["edge"].as_bool().unwrap_or(false),
        "no shared edge yet: NAT networks can't span the nodes: {v}"
    );
    let (s, v) = call(
        &server,
        "POST",
        "/networks",
        Some(json!({ "name": "c-nat", "mode": "NETWORK_MODE_NAT", "scope": "NETWORK_SCOPE_CLUSTER" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("OVN settings"),
        "says where to set it: {v}"
    );
}

/// A cluster that enabled OVN in its servers' files keeps it: the leader
/// writes the setting from its file.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_file_enabled_cluster_moves_to_the_setting() {
    let _one = serial().await;
    let mut cfg = test_config();
    cfg.cluster.ovn.enabled = true;
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let (_, v) = call(&server, "GET", "/cluster/settings/ovn", None, &[]).await;
    assert_eq!(v["source"], "OVN_SETTINGS_SOURCE_FILE", "{v}");
    server.manager.migrate_ovn_settings();
    let (_, v) = call(&server, "GET", "/cluster/settings/ovn", None, &[]).await;
    assert_eq!(
        (v["source"].as_str(), v["enabled"].as_bool()),
        (Some("OVN_SETTINGS_SOURCE_CLUSTER"), Some(true)),
        "{v}"
    );
    assert_eq!(v["settings"]["updated_by"], "file", "{v}");
}

/// spec/22-host-topology.md H20: a cluster whose pools and grants are in
/// the leader's file moves them to the replicated setting once; after that a
/// server's file no longer decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn file_pools_move_to_the_setting_once() {
    use glidex_control_plane::config::{PciGrant, PciPool, PoolMatch};
    let _one = serial().await;
    let pool = |name: &str, device: &str| PciPool {
        name: name.into(),
        class: Some("gpu".into()),
        matches: PoolMatch {
            vendor_id: Some("0x1002".into()),
            device_id: Some(device.into()),
            ..Default::default()
        },
        nodes: vec![],
        prepare: false,
        per_device: None,
        bar_mib: Some(16384),
        power_save: true,
        switch_p2p: false,
    };
    let mut cfg = test_config();
    cfg.pci.pools = vec![pool("r9700", "0x7551")];
    cfg.pci.allow = vec![PciGrant {
        bdf: None,
        pool: Some("r9700".into()),
        projects: vec![],
        tenants: vec!["*".into()],
        node: None,
    }];
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    assert!(server.manager.pci_settings().is_none());
    server.manager.migrate_pci_settings();
    let s = server
        .manager
        .pci_settings()
        .expect("the setting is written");
    assert_eq!(s.pools, cfg.pci.pools);
    assert_eq!(s.allow, cfg.pci.allow);
    let me = server.manager.local_node_id();
    assert_eq!(s.updated_by, format!("migrate:{me}"));

    // A file that changes afterwards is ignored, and migration doesn't run again.
    let mut later = cfg.clone();
    later.pci.pools = vec![pool("other", "0x7550")];
    later.pci.allow.clear();
    server.manager.configure(&later);
    server.manager.migrate_pci_settings();
    let names: Vec<String> = server
        .manager
        .defined_pools()
        .iter()
        .map(|p| p.name.clone())
        .collect();
    assert_eq!(names, ["r9700"]);
    assert_eq!(server.manager.pci_grants().len(), 1);
    assert_eq!(
        server.manager.pci_settings().unwrap().updated_at,
        s.updated_at
    );
}

/// spec/14-clustering.md §11.6, §13.2: a node's br-int datapath is a setting;
/// gateway nodes must map the edge's physical network and run br-int on the
/// kernel datapath, and the API says which step is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn gateway_nodes_need_the_physnet_and_the_kernel_datapath() {
    use glidex_control_plane::store::{Origin, TableId};
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let id = server.manager.local_node_id();
    let name = node_json(&server, &id).await["spec"]["name"]
        .as_str()
        .unwrap()
        .to_string();
    // What the node reports: OVN installed, DPDK running, no physical network mapped yet.
    let report = |physnets: Value, dpdk: bool| {
        let db = server.manager.database();
        let raw = {
            let txn = db.begin_read().unwrap();
            let t = txn.open_table(TableId::Nodes.definition()).unwrap();
            let v = t.get(id.as_str()).unwrap().unwrap();
            v.value().to_vec()
        };
        let mut n: Value = serde_json::from_slice(&raw).unwrap();
        n["status"]["versions"]["ovn"] = json!("24.03.2");
        n["status"]["features"]["ovn_central"] = json!(true);
        n["status"]["features"]["physnets"] = physnets;
        n["status"]["features"]["dpdk"] = json!(dpdk);
        db.write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Nodes.definition())?
                    .insert(id.as_str(), n.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    };
    let edge = json!({ "physnet": "uplink", "external_cidr": "192.0.2.0/24", "gateway": "192.0.2.1", "external_ip": "192.0.2.50", "gateway_nodes": [name] });
    let put_edge = || {
        call(
            &server,
            "PUT",
            "/cluster/settings/ovn",
            Some(json!({ "enabled": true, "edge": edge.clone() })),
            &[],
        )
    };

    report(json!({}), true);
    let (s, v) = put_edge().await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("doesn't map physical network uplink"),
        "{v}"
    );

    // Mapped through the API (no file, no restart), but DPDK runs and the
    // setting is auto: br-int would be userspace.
    let (s, v) = call(
        &server,
        "PUT",
        &format!("/nodes/{id}/ovn"),
        Some(json!({ "bridge_mappings": { "uplink": "gxbr-up" } })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["physnets"]["uplink"], "gxbr-up", "{v}");
    let (s, v) = call(
        &server,
        "PUT",
        &format!("/nodes/{id}/ovn"),
        Some(json!({ "bridge_mappings": { "bad name": "x" } })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = put_edge().await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("userspace datapath"),
        "{v}"
    );

    // The node's setting decides: system, then the edge is accepted.
    let (s, v) = call(
        &server,
        "PUT",
        &format!("/nodes/{id}/ovn"),
        Some(json!({ "br_int_datapath": "BR_INT_DATAPATH_SYSTEM" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["br_int_datapath"].as_str(), v["wanted"].as_str()),
        (Some("BR_INT_DATAPATH_SYSTEM"), Some("system")),
        "{v}"
    );
    assert_eq!(
        node_json(&server, &id).await["spec"]["br_int_datapath"],
        "BR_INT_DATAPATH_SYSTEM"
    );
    let (s, v) = put_edge().await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // A gateway node keeps its physical network...
    let (s, v) = call(
        &server,
        "PUT",
        &format!("/nodes/{id}/ovn"),
        Some(json!({ "bridge_mappings": {} })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("needs physical network uplink"),
        "{v}"
    );
    // ...and can't go back to the userspace datapath...
    let (s, v) = call(
        &server,
        "PUT",
        &format!("/nodes/{id}/ovn"),
        Some(json!({ "br_int_datapath": "BR_INT_DATAPATH_NETDEV" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "gateway_node", "{v}");
    // ...and the userspace datapath needs DPDK anywhere.
    report(json!({ "uplink": "gxbr-up" }), false);
    let (s, v) = call(
        &server,
        "PUT",
        &format!("/nodes/{id}/ovn"),
        Some(json!({ "br_int_datapath": "BR_INT_DATAPATH_NETDEV" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "dpdk_not_running", "{v}");
}

/// Rotating the secrets key (spec/19-tenancy.md §13): every server takes the
/// new key, the data keys are re-wrapped once, and every server still
/// opens the secrets.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn the_secrets_key_rotates_on_every_server() {
    use glidex_control_plane::directory::{Connector, Kind, Source};
    let _one = serial().await;
    let cps = form_with(2, || with_secrets(new_cp())).await;
    let leader = leader_index(&cps, &[0, 1]).await;
    let other = 1 - leader;
    let store = |i: usize| &cps[i].secrets.as_ref().unwrap().connectors;
    let c = Connector {
        id: "corp".into(),
        directory_id: "local".into(),
        kind: Kind::Oidc,
        display_name: "Corp".into(),
        enabled: true,
        jit: false,
        required_groups: vec![],
        require_mfa: false,
        group_teams: Default::default(),
        default_tenant: None,
        token_max_days: None,
        provisioning: Default::default(),
        group_mode: Default::default(),
        sync: None,
        settings: json!({"issuer": "https://idp.example", "client_id": "glidex"}),
        source: Source::Api,
        created_at: 0,
        updated_at: 0,
    };
    // Replicated writes block: off the test's runtime thread.
    let holder = cps[leader].secrets.clone().unwrap();
    let c2 = c.clone();
    tokio::task::spawn_blocking(move || {
        holder.connectors.create(&c2).unwrap();
        holder
            .connectors
            .set_secret(&c2, "client_secret", "s3cret-value")
            .unwrap();
    })
    .await
    .unwrap();
    let before = store(leader).kek_id();
    wait_for("the follower opens the secret", || {
        let ok = store(other)
            .secret(&c, "client_secret")
            .ok()
            .flatten()
            .is_some_and(|v| v.as_str() == "s3cret-value");
        async move { ok }
    })
    .await;

    let (st, out) = call(
        &cps[leader],
        "POST",
        "/cluster/rotate-secrets-key",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(out["servers"], 2, "{out}");
    assert_eq!(out["rewrapped"], 1, "{out}");
    let after = store(leader).kek_id();
    assert_ne!(before, after);
    assert_eq!(
        store(other).kek_id(),
        after,
        "the follower took the new key"
    );
    wait_for("the follower opens the re-wrapped secret", || {
        let ok = store(other)
            .secret(&c, "client_secret")
            .ok()
            .flatten()
            .is_some_and(|v| v.as_str() == "s3cret-value");
        async move { ok }
    })
    .await;
    // A follower doesn't rotate itself.
    assert!(cluster(&cps[other]).rotate_secrets_key().await.is_err());
}

/// Moving a disk (spec/24-storage.md §8.3): an agent's node-local disk goes to
/// a shared datastore, copied by the agent, and its VM can then be placed
/// on the server; a datastore the agent doesn't reach is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_node_local_disk_moves_to_a_shared_datastore_and_its_vm_can_go_anywhere() {
    let _one = serial().await;
    let root = datastore_root();
    let (server, agent) = server_and_agent().await;
    let server_id = server.manager.local_node_id();
    let agent_id = agent.manager.local_node_id();
    let server_name = server
        .manager
        .nodes()
        .get(&server_id)
        .unwrap()
        .unwrap()
        .spec
        .name;
    let nfs = root.join(format!("nfs-mv-{}", uuid::Uuid::new_v4().simple()));
    let ssd = root.join(format!("ssd-mv-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&nfs).unwrap();
    std::fs::create_dir(&ssd).unwrap();
    for body in [
        json!({ "name": "nfs-mv", "path": nfs, "driver": "DATASTORE_DRIVER_SHARED_DIR" }),
        json!({ "name": "ssd-mv", "path": ssd, "nodes": [server_name] }),
    ] {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let (s, v) = call(&server, "POST", "/datastores", Some(body.clone()), &[]).await;
            if s == StatusCode::CONFLICT && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            assert_eq!(s, StatusCode::CREATED, "{v}");
            break;
        }
    }
    wait_for("both nodes reaching nfs-mv", || async {
        let (_, v) = call(&server, "GET", "/datastores/nfs-mv", None, &[]).await;
        v["datastore"]["node_status"]
            .as_array()
            .is_some_and(|r| r.len() == 2 && r.iter().all(|r| r["reachable"] == true))
    })
    .await;
    wait_for("the server reaching ssd-mv", || async {
        let (_, v) = call(&server, "GET", "/datastores/ssd-mv", None, &[]).await;
        v["datastore"]["node_status"]
            .as_array()
            .is_some_and(|r| r.iter().any(|r| r["reachable"] == true))
    })
    .await;

    // A local disk on the agent, under a VM there that never started.
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let (s, d) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "al", "project": project, "size_gib": 1 })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    let disk_id = d["disk"]["id"].as_str().unwrap().to_string();
    let vm = json!({ "name": "al-vm", "vcpu_count": 1, "mem_size_mib": 256, "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
                     "kernel_image_path": "/path/to/vmlinux", "root_disk": "al", "node": "agent1" });
    let (s, v) = call(&server, "POST", "/vms", Some(vm), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let vm_id = vm_of(&v)["id"].as_str().unwrap().to_string();
    wait_for("the disk made on the agent", || async {
        server
            .manager
            .images()
            .get_disk(&disk_id)
            .is_ok_and(|d| d.phase == glidex_control_plane::images::DiskPhase::Ready)
    })
    .await;
    let images = agent.manager.images();
    let old = images.disk_path(&images.get_disk(&disk_id).unwrap());

    // Refused: a datastore only the server reaches, from the agent's disk.
    let (s, e) = call(
        &server,
        "POST",
        "/disks/al/move",
        Some(json!({ "datastore": "ssd-mv" })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
    // Refused: asking for the server's own copy (two steps, by shared).
    let (s, e) = call(
        &server,
        "POST",
        "/disks/al/move",
        Some(json!({ "datastore": "local", "node": server_name })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");

    // To the shared datastore: the agent copies it and stays its worker.
    // The agent reports the release before (feature level 4): the move runs
    // as before, without an operation (spec/34-operations.md D30), though
    // the cluster has operations.
    wait_for("operations on", || async {
        server.manager.operations_supported()
    })
    .await;
    set_node_feature_level(&server, &agent_id, 4).await;
    let (s, v) = call(
        &server,
        "POST",
        "/disks/al/move",
        Some(json!({ "datastore": "nfs-mv", "wait_secs": 60 })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["operation"].is_null(), "{v}");
    assert!(v["disk"]["operation"].is_null(), "{v}");
    wait_for("the move to finish", || async {
        server
            .manager
            .images()
            .get_disk(&disk_id)
            .is_ok_and(|d| d.moving.is_none() && d.node.is_none())
    })
    .await;
    let d = server.manager.images().get_disk(&disk_id).unwrap();
    assert_eq!(d.worker.as_deref(), Some(agent_id.as_str()), "{d:?}");
    assert!(d.operation.is_none(), "{d:?}");
    assert!(
        agent.manager.images().disk_path(&d).starts_with(&nfs),
        "{d:?}"
    );
    wait_for("the agent's old file removed", || async { !old.exists() }).await;
    assert!(
        server
            .manager
            .operations()
            .list()
            .unwrap()
            .iter()
            .all(|o| o.spec.target != format!("disk:{disk_id}")),
        "no operation below the mover's level"
    );

    // At level 5, back to the agent's own datastore and to the shared one
    // again: each move is an operation, named on the disk while it runs,
    // that ends done when the agent has moved it, audited once
    // (spec/34-operations.md D24, D25).
    set_node_feature_level(
        &server,
        &agent_id,
        glidex_control_plane::node::FEATURE_LEVEL,
    )
    .await;
    for (to, name) in [("local", "local"), ("nfs-mv", "nfs-mv")] {
        let (s, v) = call(
            &server,
            "POST",
            "/disks/al/move",
            Some(json!({ "datastore": to })),
            &[],
        )
        .await;
        assert_eq!(s, StatusCode::ACCEPTED, "{v}");
        let op = v["operation"]["id"]
            .as_str()
            .expect("an operation")
            .to_string();
        assert_eq!(v["operation"]["kind"], "move-disk", "{v}");
        assert_eq!(v["operation"]["target"], format!("disk:{disk_id}"), "{v}");
        let ended = || {
            let server = &server;
            let op = op.clone();
            async move { !operation(server, &op).running() }
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !ended().await {
            if tokio::time::Instant::now() > deadline {
                panic!(
                    "the move's operation didn't end: {:?}; disk {:?}",
                    operation(&server, &op),
                    server.manager.images().get_disk(&disk_id)
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let o = operation(&server, &op);
        assert_eq!(
            o.status.state,
            glidex_control_plane::operations::State::Done,
            "{o:?}"
        );
        assert_eq!(o.status.message, format!("moved to datastore {name}"));
        let (s, g) = call(&server, "GET", &format!("/operations/{op}"), None, &[]).await;
        assert_eq!(s, StatusCode::OK, "{g}");
        assert_eq!(g["operation"]["state"], "OPERATION_STATE_DONE", "{g}");
        let d = server.manager.images().get_disk(&disk_id).unwrap();
        assert!(d.moving.is_none() && d.operation.is_none(), "{d:?}");
        let (_, dv) = call(&server, "GET", "/disks/al", None, &[]).await;
        assert!(dv["disk"]["operation"].is_null(), "{dv}");
        wait_for("the end audited", || async {
            !op_ends(&server, &op).is_empty()
        })
        .await;
        let ends = op_ends(&server, &op);
        assert_eq!(ends.len(), 1, "{ends:?}");
        assert_eq!(ends[0]["action"], "moveDisk", "{ends:?}");
    }
    let d = server.manager.images().get_disk(&disk_id).unwrap();
    assert_eq!(d.worker.as_deref(), Some(agent_id.as_str()), "{d:?}");

    // Now its VM goes to the server.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/vms/{vm_id}/place"),
        Some(json!({ "node": server_name })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(vm_of(&v)["node"], server_id.as_str(), "{v}");
}

/// A kernel of an architecture the leader can't run is extracted on a node
/// of that architecture with a copy of the disk image, which reports it in
/// its cache row; the leader records it (spec/23-kernel-boot.md §10.2). A
/// failed run there fails the image, and a retry runs it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_kernel_is_extracted_on_a_node_of_its_architecture() {
    use glidex_control_plane::controller::image_cache::CachePhase;
    use glidex_control_plane::images::ImageStatus;
    use glidex_control_plane::store::{Origin, TableId};
    use sha2::{Digest, Sha256};
    let _one = serial().await;
    let (server, agent) = server_and_agent().await;
    let agent_id = agent.manager.local_node_id();

    // The other architecture than this host's: the server can't extract it.
    let arch = if std::env::consts::ARCH == "aarch64" {
        "x86_64"
    } else {
        "aarch64"
    };
    let db = server.manager.database();
    // A disk image only the agent has.
    let data = vec![3u8; 64 * 1024];
    let sha = glidex_control_plane::cluster::pki::hex(&Sha256::digest(&data));
    let src_id = "img-arm";
    let src = json!({
        "id": src_id, "name": "foreign", "kind": "disk", "source": { "kind": "url", "url": "http://example.invalid/x", "expected_sha256": sha },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": data.len(), "file_size_bytes": data.len(), "sha256": sha,
        "arch": arch, "created_at": 1, "pinned": [agent_id],
    });
    let agent_path = agent.manager.images().image_path(src_id);
    std::fs::create_dir_all(agent_path.parent().unwrap()).unwrap();
    std::fs::write(&agent_path, &data).unwrap();
    db.write(
        Origin::Api,
        |tx| -> Result<(), glidex_control_plane::store::StoreError> {
            tx.open_table(TableId::Images.definition())?
                .insert(src_id, src.to_string().as_bytes())?;
            Ok(())
        },
    )
    .unwrap();
    // No node of its architecture yet: refused.
    let (s, v) = call(
        &server,
        "POST",
        "/images",
        Some(json!({ "kernel_from": src_id })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v.to_string()
            .contains(&format!("no other ready node is {arch} with KVM")),
        "{v}"
    );
    // The agent says it is of that architecture, with KVM.
    node_with(&server, &agent_id, arch).await;
    wait_for("the agent's copy recorded", || async {
        server
            .manager
            .image_caches(src_id)
            .iter()
            .any(|(n, r)| *n == agent_id && r.phase == CachePhase::Ready)
    })
    .await;

    // The extractor, standing in on the agent: it fails first.
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    agent
        .manager
        .images()
        .set_extractor_job(fake_extractor(arch, Some(fail.clone())));

    let (s, v) = call_with_ready_node(
        &server,
        (&agent_id, arch),
        "POST",
        "/images",
        Some(json!({ "kernel_from": src_id })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let id = v["image"]["id"].as_str().unwrap().to_string();
    let state = |id: String| {
        let m = server.manager.clone();
        async move { m.images().get_image(&id).unwrap() }
    };
    wait_for("the extraction to fail", || async {
        matches!(state(id.clone()).await.status, ImageStatus::Failed { .. })
    })
    .await;
    let img = state(id.clone()).await;
    let ImageStatus::Failed { reason } = &img.status else {
        unreachable!()
    };
    assert!(
        reason.contains("on agent1") && reason.contains("the appliance stopped"),
        "{reason}"
    );
    assert_eq!(img.extract_node.as_deref(), Some(agent_id.as_str()));

    // Retried, it runs on the agent again and the leader records the kernel.
    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    let (s, v) = call(&server, "POST", &format!("/images/{id}/retry"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");
    wait_for("the kernel", || async {
        state(id.clone()).await.status == ImageStatus::Ready
    })
    .await;
    let img = state(id.clone()).await;
    let stored = agent.manager.images().image_file(&img);
    assert_eq!(
        img.sha256,
        glidex_control_plane::cluster::pki::hex(&Sha256::digest(std::fs::read(&stored).unwrap())),
    );
    assert!(
        img.cmdline
            .as_deref()
            .is_some_and(|c| c.contains("console=")),
        "{:?}",
        img.cmdline
    );
    assert_eq!(img.extract_node.as_deref(), Some(agent_id.as_str()));
    // No release in its header: the file's name gives it (§10.4).
    assert_eq!(img.kernel_release.as_deref(), Some("6.12.0-test"));
    assert!(
        !server.manager.images().image_file(&img).exists(),
        "only the agent has it"
    );
    let rows = server.manager.image_caches(&id);
    assert!(
        rows.iter()
            .any(|(n, r)| *n == agent_id && r.phase == CachePhase::Ready),
        "{rows:?}"
    );
    // It stays Ready: the agent's copy counts.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(state(id.clone()).await.status, ImageStatus::Ready);
}

/// A kernel for `arch` that passes the header check (K8): a bzImage with a
/// 64-bit entry, or an arm64 `Image`.
fn test_kernel(arch: &str) -> Vec<u8> {
    if arch == "x86_64" {
        let mut b = vec![0u8; 32 * 1024];
        b[0x202..0x206].copy_from_slice(b"HdrS");
        b[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes());
        b[0x236..0x238].copy_from_slice(&0x7fu16.to_le_bytes());
        b
    } else {
        let mut b = vec![0u8; 8192];
        b[..2].copy_from_slice(b"MZ");
        b[0x38..0x3c].copy_from_slice(b"ARM\x64");
        b
    }
}

/// Make node `id` say it is of `arch` with KVM, and wait until it is ready
/// so (the node reports itself again only every two minutes).
async fn node_with(cp: &Cp, id: &str, arch: &str) {
    use glidex_control_plane::store::{Origin, StoreError, TableId};
    use redb::ReadableTable;
    // Read and written in one transaction: the leader's liveness loop
    // writes the record's `ready`, and a copy read before its write would
    // put the old value back.
    cp.manager
        .database()
        .write(Origin::Api, |tx| -> Result<(), StoreError> {
            let mut t = tx.open_table(TableId::Nodes.definition())?;
            let raw = t.get(id)?.expect("the node's record").value().to_vec();
            let mut n: Value = serde_json::from_slice(&raw).unwrap();
            n["status"]["features"]["arch"] = json!(arch);
            n["status"]["features"]["kvm"] = json!(true);
            t.insert(id, n.to_string().as_bytes())?;
            Ok(())
        })
        .unwrap();
    wait_for("the node ready, of its architecture, with KVM", || async {
        cp.manager.nodes().get(id).ok().flatten().is_some_and(|n| {
            n.status.ready == glidex_control_plane::models::Tristate::True
                && n.status.features.kvm
                && n.status.features.arch == arch
        })
    })
    .await;
}

/// `call` as a request that node `id` (of `arch`, with KVM) must be ready
/// for: again while the leader refuses it as not ready. On a busy runner a
/// late heartbeat makes the leader count a node unreachable for a moment
/// (the tests' 8 s grace against its 5 s heartbeat), and the node's own
/// report may undo the test's features; both are set again first.
async fn call_with_ready_node(
    cp: &Cp,
    (id, arch): (&str, &str),
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        node_with(cp, id, arch).await;
        let (s, v) = call(cp, method, uri, body.clone(), &[]).await;
        let refused = v.to_string().contains("it is not ready")
            || v.to_string().contains("it has no KVM")
            || v.to_string().contains("no other ready node");
        if !refused || tokio::time::Instant::now() > deadline {
            return (s, v);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The extractor appliance, standing in (spec/23-kernel-boot.md §10.3): it
/// writes a stream with a kernel for `arch`, its initrd and a grub.cfg, or
/// fails while `fail` is set.
fn fake_extractor(
    arch: &str,
    fail: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> glidex_control_plane::images::ExtractorJob {
    use std::io::Write;
    let kernel = test_kernel(arch);
    Arc::new(move |disk, out| {
        assert!(disk.exists(), "the disk is on the node");
        if fail
            .as_ref()
            .is_some_and(|f| f.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err("the appliance stopped".into());
        }
        let mut o = std::fs::OpenOptions::new()
            .write(true)
            .open(out)
            .map_err(|e| e.to_string())?;
        let mut put = |name: &str, d: &[u8]| {
            o.write_all(format!("GXFILE vda1:/boot/{name} {}\n", d.len()).as_bytes())
                .and_then(|_| o.write_all(d))
        };
        put("vmlinuz-6.12.0-test", &kernel).map_err(|e| e.to_string())?;
        put("initrd.img-6.12.0-test", b"initrd").map_err(|e| e.to_string())?;
        put(
            "grub/grub.cfg",
            b"\tlinux /boot/vmlinuz-6.12.0-test root=LABEL=cloudimg-rootfs ro\n",
        )
        .map_err(|e| e.to_string())?;
        o.write_all(b"GXEND\n").map_err(|e| e.to_string())
    })
}

/// A VM on an agent with `kernel_from_disk` gets its kernel from its root
/// disk there: the agent creates the kernel image, extracts it and reports
/// it, and the leader records it (spec/23-kernel-boot.md §10.2, §10.5). The
/// server asks the disk's node for `extract-kernel` too.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_kernel_is_extracted_from_a_disk_on_its_node() {
    use glidex_control_plane::images::ImageStatus;
    use glidex_control_plane::store::{Origin, TableId};
    let _one = serial().await;
    let (server, agent) = server_and_agent().await;
    let agent_id = agent.manager.local_node_id();
    let arch = std::env::consts::ARCH;
    // The agent with KVM, and a kernel image to start from.
    node_with(&server, &agent_id, arch).await;
    let kernel = test_kernel(arch);
    let sha =
        glidex_control_plane::cluster::pki::hex(&<sha2::Sha256 as sha2::Digest>::digest(&kernel));
    let k0 = json!({
        "id": "k0", "name": "k0", "kind": "kernel", "source": { "kind": "url", "url": "http://example.invalid/k", "expected_sha256": sha },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": kernel.len(), "file_size_bytes": kernel.len(), "sha256": sha,
        "arch": arch, "created_at": 1,
    });
    server
        .manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Images.definition())?
                    .insert("k0", k0.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    for cp in [&server, &agent] {
        let p = cp.manager.images().image_file(
            &cp.manager
                .images()
                .get_image("k0")
                .unwrap_or_else(|_| serde_json::from_value(k0.clone()).unwrap()),
        );
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &kernel).unwrap();
    }
    agent
        .manager
        .images()
        .set_extractor_job(fake_extractor(arch, None));

    // A VM on the agent, its root disk made there.
    let (_, projects) = call(&server, "GET", "/projects", None, &[]).await;
    let project = projects["projects"][0]["id"].as_str().unwrap().to_string();
    let (s, d) = call(
        &server,
        "POST",
        "/disks",
        Some(json!({ "name": "kd", "project": project, "size_gib": 1 })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{d}");
    let disk_id = d["disk"]["id"].as_str().unwrap().to_string();
    let vm = json!({ "name": "kd-vm", "vcpu_count": 1, "mem_size_mib": 256, "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
                     "kernel": "k0", "root_disk": "kd", "kernel_from_disk": true, "node": "agent1" });
    let (s, v) = call(&server, "POST", "/vms", Some(vm), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let vm_id = vm_of(&v)["id"].as_str().unwrap().to_string();
    wait_for("the disk made on the agent", || async {
        server
            .manager
            .images()
            .get_disk(&disk_id)
            .is_ok_and(|d| d.phase == glidex_control_plane::images::DiskPhase::Ready)
    })
    .await;

    // `extract-kernel` from the server: the agent extracts, the leader records.
    let (s, v) = call_with_ready_node(
        &server,
        (&agent_id, arch),
        "POST",
        &format!("/vms/{vm_id}/extract-kernel"),
        None,
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    let id = v["image"]["id"].as_str().unwrap().to_string();
    let get = |id: String| {
        let m = server.manager.clone();
        async move { m.images().get_image(&id).unwrap() }
    };
    wait_for("the kernel from the disk", || async {
        get(id.clone()).await.status == ImageStatus::Ready
    })
    .await;
    let img = get(id.clone()).await;
    assert_eq!(img.extract_node.as_deref(), Some(agent_id.as_str()));
    assert_eq!(img.owner.as_deref(), Some(vm_id.as_str()));
    assert!(agent.manager.images().image_file(&img).exists());
    assert!(!server.manager.images().image_file(&img).exists());
    // The leader writes the event after the image's `Ready`, on its own.
    wait_for("the extraction's event", || async {
        let (_, ev) = call(&server, "GET", &format!("/images/{id}/events"), None, &[]).await;
        ev.to_string()
            .contains("from kd (vda1:/boot/vmlinuz-6.12.0-test) on agent1")
    })
    .await;

    // Started, the VM takes its kernel from the disk on the agent: the one
    // just extracted, as the disk hasn't changed since.
    let (s, v) = call(&server, "POST", &format!("/vms/{vm_id}/start"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");
    let booted = || async {
        server
            .manager
            .get_vm(&vm_id)
            .await
            .ok()
            .and_then(|v| v.status.disk_kernel)
    };
    wait_for("the VM's kernel from its disk", || async {
        booted().await.is_some()
    })
    .await;
    let first = booted().await.unwrap();
    assert_eq!(first.image, id);
    let owned = || {
        server
            .manager
            .images()
            .list_images()
            .into_iter()
            .filter(|i| i.id != id && i.owner.as_deref() == Some(vm_id.as_str()))
            .collect::<Vec<_>>()
    };
    assert!(owned().is_empty(), "{:?}", owned());

    // The disk changes (the guest ran): at the next launch the agent makes
    // a kernel image of its own, extracts it, and the leader records it.
    // Its files are the stored one's, so the VM boots that (K12).
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let images = agent.manager.images();
    std::fs::File::options()
        .write(true)
        .open(images.disk_path(&images.get_disk(&disk_id).unwrap()))
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();
    wait_for("the agent's own kernel image, Ready", || async {
        owned().iter().any(|i| i.status == ImageStatus::Ready)
    })
    .await;
    let made = owned();
    assert_eq!(made.len(), 1, "{made:?}");
    assert_eq!(made[0].extract_node.as_deref(), Some(agent_id.as_str()));
    assert_eq!(made[0].sha256, img.sha256);
    wait_for("the VM's kernel for the changed disk", || async {
        booted()
            .await
            .is_some_and(|k| k.disk_stamp != first.disk_stamp)
    })
    .await;
    let v = server.manager.get_vm(&vm_id).await.unwrap();
    assert_eq!(v.status.disk_kernel.unwrap().image, id);
    assert!(
        !v.status
            .conditions
            .iter()
            .any(|c| c.kind == "KernelExtracted" && c.reason == "ExtractFailed"),
        "{:?}",
        v.status.conditions
    );
}

/// spec/29-workload-identity.md §15 (WI1b-2): an agent can't sign or record,
/// so its metad answers come from the leader, asked as the agent (its
/// certificate on :8842); the leader answers only about a VM placed on the
/// asking node.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn an_agents_metadata_tokens_come_from_the_leader() {
    let _one = serial().await;
    let me = nix::unistd::User::from_uid(nix::unistd::getuid())
        .unwrap()
        .unwrap();
    let cfg = test_config();
    let server = with_secrets(new_cp());
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    // The leader's app, with an issuer and its keys.
    let mut scfg = test_config();
    scfg.auth.secrets_key = Some(server._dir.path().join("secrets.kek"));
    scfg.auth.issuer_base = Some("https://glidex.example.org".into());
    let sauth =
        glidex_control_plane::auth::AuthService::disabled_with(server.manager.database(), scfg)
            .unwrap();
    sauth
        .connectors
        .maintain_signing_keys("local", glidex_control_plane::auth::store::now())
        .unwrap();
    server
        .manager
        .set_api_app(Arc::new(glidex_control_plane::api::App {
            manager: server.manager.clone(),
            auth: sauth,
        }));

    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
            listen: Some(agent.addr),
        },
    )
    .await
    .unwrap();
    let link = agent.manager.node_link().unwrap().clone();
    assert!(link.wait_ready(Duration::from_secs(20)).await);
    agent.manager.initialize().await.unwrap();

    // A VM on the agent, running with NIC metadata index 3, as the agent's
    // controller would report it.
    let (s, vm) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_body("md-on-agent", "agent1")),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    wait_for("the VM in the agent's cache", || async {
        agent.manager.list_vms().await.iter().any(|v| v.id == id)
    })
    .await;
    let mut rec = agent
        .manager
        .list_vms()
        .await
        .into_iter()
        .find(|v| v.id == id)
        .unwrap();
    rec.resource_version += 1;
    rec.status.phase = glidex_control_plane::models::VmPhase::Running;
    rec.status.nics = vec![glidex_control_plane::models::NicStatus {
        network: "n".into(),
        nic_index: 0,
        mac: "02:00:00:00:00:03".into(),
        port: Some("gx00000000-0".into()),
        ipv4: None,
        port_ok: true,
        metadata_index: Some(3),
        backend: None,
        vfio: None,
        down: false,
    }];
    let ws = glidex_control_plane::store::WriteSet {
        format: 1,
        origin: glidex_control_plane::store::Origin::Controller,
        ops: vec![glidex_control_plane::store::Op::Put {
            table: glidex_control_plane::store::TableId::Vms,
            key: id.as_bytes().to_vec(),
            value: serde_json::to_vec(&rec).unwrap(),
        }],
    };
    let c = cluster(&agent);
    let r = c
        .client
        .request(
            &server.addr.to_string(),
            hyper::Method::POST,
            "/cluster/v1/status-write",
            &[("content-type", "application/json".into())],
            serde_json::to_vec(&ws).unwrap().into(),
        )
        .await
        .unwrap();
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    wait_for("the agent to see its VM running with index 3", || async {
        agent
            .manager
            .list_vms()
            .await
            .iter()
            .any(|v| v.id == id && v.status.nics.iter().any(|n| n.metadata_index == Some(3)))
    })
    .await;

    // The agent's metad router: the leader signs.
    let mut acfg = test_config();
    acfg.metad_user = me.name.clone();
    let aauth =
        glidex_control_plane::auth::AuthService::disabled_with(agent.manager.database(), acfg)
            .unwrap();
    let router =
        glidex_control_plane::api::metad::router(Arc::new(glidex_control_plane::api::App {
            manager: agent.manager.clone(),
            auth: aauth,
        }));
    let mut req = Request::post("/v1/identity")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"peer": "169.254.192.3", "audience": "gx-test"}).to_string(),
        ))
        .unwrap();
    req.extensions_mut()
        .insert(glidex_control_plane::api::PeerUid(me.uid.as_raw()));
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let jwt = body["token"].as_str().unwrap();
    let claims: Value = {
        use base64::Engine as _;
        let p = jwt.split('.').nth(1).unwrap();
        serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(p)
                .unwrap(),
        )
        .unwrap()
    };
    assert!(
        claims["sub"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/vm/{id}")),
        "{claims}"
    );
    assert_eq!(
        claims["iss"], "https://glidex.example.org/d/local",
        "{claims}"
    );

    // The leader answers nothing about a VM that isn't the asking node's.
    let (s, other) = call(
        &server,
        "POST",
        "/vms",
        Some(vm_body("md-on-server", &server.manager.local_node_id())),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{other}");
    let other_id = vm_of(&other)["id"].as_str().unwrap().to_string();
    let q = json!({"vm_id": other_id, "kind": "identity", "audience": "gx-test"});
    let r = c
        .client
        .request(
            &server.addr.to_string(),
            hyper::Method::POST,
            glidex_control_plane::api::metad::LEADER_PATH,
            &[("content-type", "application/json".into())],
            serde_json::to_vec(&q).unwrap().into(),
        )
        .await
        .unwrap();
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert!(String::from_utf8_lossy(&r.body).contains("not_placed_here"));
}

/// A write set near the store's entry limit (`MAX_WRITE_SET_BYTES`)
/// replicates to every server: the Raft endpoints take what the leader
/// may send, so no entry is refused on every retry (which stalls the log).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_large_write_set_replicates_to_every_server() {
    use glidex_control_plane::store::{Origin, StoreError, TableId};
    let _g = serial().await;
    let cps = form(3).await;
    let l = leader_index(&cps, &[0, 1, 2]).await;
    // Base64 in an entry: about 0.95 MB on the wire, near the store's
    // 1 MiB limit; four of them in one append are over axum's default body
    // limit (2 MB).
    let big = vec![b'a'; 700_000];
    let db = cluster(&cps[l]).db.clone();
    let value = big.clone();
    tokio::task::spawn_blocking(move || {
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(TableId::Meta.definition())?
                .insert("test-large-write-set", &value)?;
            Ok(())
        })
    })
    .await
    .unwrap()
    .expect("the leader commits it");
    for (i, cp) in cps.iter().enumerate() {
        let db = cluster(cp).db.clone();
        wait_for(&format!("cp{} to apply it", i + 1), || {
            let db = db.clone();
            let big = big.clone();
            async move {
                let txn = db.begin_read().unwrap();
                let t = txn.open_table(TableId::Meta.definition()).unwrap();
                t.get("test-large-write-set")
                    .unwrap()
                    .is_some_and(|v| v.value() == big.as_slice())
            }
        })
        .await;
    }
}

/// spec/14-clustering.md D33: an agent checks a peer's certificate as a
/// server does: against the certificates the cluster issued, its deny list,
/// and, for a server certificate, the nodes listed as current servers.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn an_agent_refuses_certificates_the_cluster_did_not_issue_or_revoked() {
    use glidex_control_plane::cluster::net::{ClusterTls, PeerClient, TlsMaterial};
    use glidex_control_plane::cluster::pki::NodeKey;
    use glidex_control_plane::store::{Origin, StoreError, TableId};
    let _one = serial().await;
    let (server, agent) = server_and_agent().await;
    let sc = cluster(&server);

    // A server certificate the CA signs for a node the cluster doesn't have.
    let key = NodeKey::generate().unwrap();
    let csr = key.csr(&["127.0.0.1".parse().unwrap()], &[]).unwrap();
    let (cert_pem, info) = sc
        .signing_ca()
        .unwrap()
        .sign_node(&csr, "ghost", true, 1, &["127.0.0.1".parse().unwrap()])
        .unwrap();
    let trust = sc.files.read(sc.files.trust()).unwrap();
    let ghost = PeerClient::new(
        ClusterTls::new(TlsMaterial::from_pem(&cert_pem, &key.key_pem(), &trust).unwrap()).unwrap(),
    );
    let ask = |client: Arc<PeerClient>| {
        let addr = agent.addr.to_string();
        async move {
            let r = client
                .request_timeout(
                    &addr,
                    hyper::Method::GET,
                    "/cluster/v1/status",
                    &[],
                    bytes::Bytes::new(),
                    Duration::from_secs(10),
                )
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            (r.status, body)
        }
    };

    // The server itself is answered.
    let (s, b) = ask(sc.client.clone()).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // Never issued: refused.
    let (s, b) = ask(ghost.clone()).await;
    assert_eq!(
        (s, b["error"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("unauthenticated")),
        "{b}"
    );

    // Issued, but not a node listed as a server: refused.
    server
        .manager
        .database()
        .write(Origin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(TableId::IssuedCerts.definition())?.insert(
                info.serial.as_str(),
                json!({ "node": "ghost", "kind": "node" })
                    .to_string()
                    .as_bytes(),
            )?;
            Ok(())
        })
        .unwrap();
    wait_for("the issued row on the agent", || async {
        ask(ghost.clone()).await.1["message"]
            .as_str()
            .is_some_and(|m| m.contains("not a current server"))
    })
    .await;

    // Revoked: refused as a removed node.
    server
        .manager
        .database()
        .write(Origin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(TableId::NodeDenylist.definition())?.insert(
                info.serial.as_str(),
                json!({ "node": "ghost", "at": 1, "why": "test" })
                    .to_string()
                    .as_bytes(),
            )?;
            Ok(())
        })
        .unwrap();
    wait_for("the deny row on the agent", || async {
        ask(ghost.clone()).await.1["error"] == "node_removed"
    })
    .await;
    let (s, b) = ask(sc.client.clone()).await;
    assert_eq!(s, StatusCode::OK, "the server is still answered: {b}");
}

/// glidex#657: a rejoined server catches up from a registry older than its
/// own certificate. The first rows from the CA of its new certificate may
/// come before the leader's, and it must still take the leader's messages,
/// or the row that vouches for the leader could never arrive. Its own row
/// ends that.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_registry_older_than_the_nodes_own_certificate_takes_its_cas_peers() {
    use glidex_control_plane::cluster::net::PeerCert;
    use glidex_control_plane::cluster::pki::{self, Ca, NodeKey};
    use glidex_control_plane::store::{Origin, StoreError, TableId};
    let _one = serial().await;
    let cps = form(1).await;
    let c = cluster(&cps[0]);
    let own = pki::inspect_node_cert(
        &pki::pem_bundle_ders(&c.files.read(c.files.cert()).unwrap()).unwrap()[0],
    )
    .unwrap();
    let peer = |ca: &Ca, node: &str| {
        let ip = ["127.0.0.1".parse().unwrap()];
        let csr = NodeKey::generate().unwrap().csr(&ip, &[]).unwrap();
        let (pem, info) = ca.sign_node(&csr, node, true, 1, &ip).unwrap();
        PeerCert {
            node_id: node.into(),
            server: true,
            serial: info.serial,
            der: Arc::new(pki::pem_bundle_ders(&pem).unwrap().remove(0)),
        }
    };
    let put = |table: TableId, serial: &str, v: Option<Value>| {
        cps[0]
            .manager
            .database()
            .write(Origin::Api, |tx| -> Result<(), StoreError> {
                let mut t = tx.open_table(table.definition())?;
                match &v {
                    Some(v) => t.insert(serial, v.to_string().as_bytes())?,
                    None => {
                        t.remove(serial)?;
                    }
                };
                Ok(())
            })
            .unwrap();
    };
    let ca = c.signing_ca().unwrap();
    let row = |node: &str| Some(json!({ "node": node, "kind": "node", "issuer": c.signing_fp() }));
    // The leader's certificate isn't here yet; another server's, from the
    // same CA, is.
    let leader = peer(&ca, "leader");
    put(
        TableId::IssuedCerts,
        &peer(&ca, "other").serial,
        row("other"),
    );

    // Our own is recorded: the registry can judge, and refuses it.
    assert_eq!(
        c.check_peer(&leader),
        Err("certificate was not issued by this cluster")
    );

    // Ours isn't: the registry is older than our rejoin.
    put(TableId::IssuedCerts, &own.serial, None);
    assert_eq!(c.check_peer(&leader), Ok(()));
    // Not for a CA other than the one that signed ours,
    let stranger = peer(&Ca::generate("another").unwrap(), "leader");
    assert!(c.check_peer(&stranger).is_err());
    // nor for a revoked certificate.
    let revoked = peer(&ca, "gone");
    put(
        TableId::NodeDenylist,
        &revoked.serial,
        Some(json!({ "node": "gone", "at": 1 })),
    );
    assert_eq!(c.check_peer(&revoked), Err("certificate revoked"));

    // Caught up as far as our own: judged again.
    put(TableId::IssuedCerts, &own.serial, row(&own.node_id));
    assert!(c.check_peer(&leader).is_err());
}

/// spec/14-clustering.md D35: a request to a node known by id is refused
/// when another node's certificate answers at its address.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_request_to_a_known_node_checks_its_certificate() {
    use glidex_control_plane::cluster::net::Target;
    let _one = serial().await;
    let (server, agent) = server_and_agent().await;
    let client = cluster(&server).client.clone();
    let ask = |to: Target| {
        let client = client.clone();
        async move {
            client
                .request_timeout(
                    to,
                    hyper::Method::GET,
                    "/cluster/v1/status",
                    &[],
                    bytes::Bytes::new(),
                    Duration::from_secs(10),
                )
                .await
        }
    };
    let agent_id = agent.manager.local_node_id();
    let r = ask(Target::node(&agent_id, agent.addr)).await.unwrap();
    assert_eq!(r.status, StatusCode::OK);
    // The agent's address, expecting the server: refused before any request.
    let server_id = server.manager.local_node_id();
    let Err(e) = ask(Target::node(&server_id, agent.addr)).await else {
        panic!("answered")
    };
    let e = e.to_string();
    assert!(e.contains(&format!("not node {server_id}'s")), "{e}");
    // A connection checked for the agent isn't reused for another node.
    let Err(e) = ask(Target::node("someone-else", agent.addr)).await else {
        panic!("answered")
    };
    let e = e.to_string();
    assert!(e.contains("not node someone-else's"), "{e}");
    // An address alone still checks only the CA.
    let r = ask(agent.addr.to_string().into()).await.unwrap();
    assert_eq!(r.status, StatusCode::OK);
    // D36: a request for "a server" (the leader, a seed) takes any server's
    // certificate, and no agent's.
    let r = ask(Target::server(server.addr)).await.unwrap();
    assert_eq!(r.status, StatusCode::OK);
    let Err(e) = ask(Target::server(agent.addr)).await else {
        panic!("answered")
    };
    let e = e.to_string();
    assert!(e.contains("not a server's"), "{e}");
}

/// spec/14-clustering.md D35: a relayed host request names the node it was
/// authorized for, and another node refuses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_relayed_host_request_runs_only_on_the_node_it_names() {
    use glidex_control_plane::api::relay::{AUTHORIZED_HEADER, RELAYED_TO_HEADER};
    let _one = serial().await;
    let (server, agent) = server_and_agent().await;
    let client = cluster(&server).client.clone();
    let send = |to: &str| {
        let client = client.clone();
        let addr = agent.addr.to_string();
        let headers = vec![
            (AUTHORIZED_HEADER, "readHost".to_string()),
            (RELAYED_TO_HEADER, to.to_string()),
        ];
        async move {
            let r = client
                .request_timeout(
                    addr.as_str(),
                    hyper::Method::GET,
                    "/cluster/v1/host/host/topology",
                    &headers,
                    bytes::Bytes::new(),
                    Duration::from_secs(30),
                )
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            (r.status, body)
        }
    };
    let (s, b) = send("another-node").await;
    assert_eq!(
        (s, b["error"].as_str()),
        (StatusCode::CONFLICT, Some("wrong_node")),
        "{b}"
    );
    let (s, b) = send(&agent.manager.local_node_id()).await;
    assert_ne!(b["error"].as_str(), Some("wrong_node"), "{s} {b}");
}

/// A server that joins from a snapshot follows what the snapshot holds
/// (here the OVN setting) without a restart: installing a snapshot tells
/// the store's subscribers, as a re-list does (#526).
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_server_joining_from_a_snapshot_follows_the_ovn_setting() {
    use glidex_control_plane::store::{Origin, TableId};
    let _one = serial().await;
    let cfg = test_config();
    let first = new_cp();
    first.manager.configure(&cfg);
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

    // OVN on (the node says it has OVN).
    let id = first.manager.local_node_id();
    let db = first.manager.database();
    let mut n: Value = {
        let txn = db.begin_read().unwrap();
        let t = txn.open_table(TableId::Nodes.definition()).unwrap();
        serde_json::from_slice(t.get(id.as_str()).unwrap().unwrap().value()).unwrap()
    };
    n["status"]["versions"]["ovn"] = json!("24.03.2");
    n["status"]["features"]["ovn_central"] = json!(true);
    db.write(
        Origin::Api,
        |tx| -> Result<(), glidex_control_plane::store::StoreError> {
            tx.open_table(TableId::Nodes.definition())?
                .insert(id.as_str(), n.to_string().as_bytes())?;
            Ok(())
        },
    )
    .unwrap();
    let (s, v) = call(
        &first,
        "PUT",
        "/cluster/settings/ovn",
        Some(json!({ "enabled": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(first.manager.ovn_enabled());

    // The log so far becomes a snapshot and is purged: a server joining now
    // gets the setting only in the snapshot.
    let raft = cluster(&first).node.as_ref().unwrap().raft.clone();
    let applied = raft.metrics().borrow_watched().last_applied.unwrap().index;
    raft.trigger().snapshot().await.unwrap();
    raft.wait(Some(Duration::from_secs(30)))
        .metrics(
            |m| m.snapshot.is_some_and(|s| s.index >= applied),
            "a snapshot",
        )
        .await
        .unwrap();
    raft.trigger().purge_log(applied).await.unwrap();
    raft.wait(Some(Duration::from_secs(30)))
        .metrics(
            |m| m.purged.is_some_and(|p| p.index >= applied),
            "the purge",
        )
        .await
        .unwrap();

    let second = new_cp();
    second.manager.configure(&cfg);
    assert!(!second.manager.ovn_enabled());
    let token = manage::join_token(&cluster(&first), NodeRole::Server, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &second.manager,
        &cfg,
        JoinOptions {
            server: first.addr,
            token,
            role: NodeRole::Server,
            advertise: Some(second.addr),
            tunnel_ip: None,
            name: Some("cp2".into()),
            listen: Some(second.addr),
        },
    )
    .await
    .unwrap();
    // The join can return before the leader's snapshot arrives.
    cluster(&second)
        .node
        .as_ref()
        .unwrap()
        .raft
        .wait(Some(Duration::from_secs(30)))
        .metrics(
            |m| m.snapshot.is_some_and(|s| s.index >= applied),
            "the joined server to install the snapshot",
        )
        .await
        .unwrap();
    wait_for("the joined server to follow the OVN setting", || async {
        second.manager.ovn_enabled()
    })
    .await;
}

/// glidex#657: openraft's shutdown joins its core task only, so another task
/// may hold the Raft log open after the member itself is gone. Detaching
/// waits for the file to close, so that the next runtime can open it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_detached_servers_raft_log_can_be_opened_again() {
    use glidex_control_plane::cluster::Cluster;
    let _one = serial().await;
    let cps = form(1).await;
    let cp = &cps[0];
    let log = cluster(cp).node.as_ref().unwrap().log.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        drop(log);
    });
    cp.manager.detach_cluster().await.unwrap();
    let files = glidex_control_plane::cluster::identity::Files::beside(cp.manager.db_path());
    let id = files.load_identity().unwrap().unwrap();
    let c = Cluster::start(
        cp.manager.database(),
        files,
        id,
        test_config().cluster.clone(),
        cp.addr,
    )
    .await
    .expect("the Raft log opens again");
    cp.manager.attach_cluster(c);

    // Never let go: an error that says so, not a failed open.
    let log = cluster(cp).node.as_ref().unwrap().log.clone();
    let e = cp.manager.detach_cluster().await.unwrap_err();
    assert!(e.contains("still holds its Raft log"), "{e}");
    drop(log);
}

/// glidex#631: a server forgotten while down, whose control plane then
/// starts again and runs its old runtime alone, rejoins through its API with
/// its Raft state intact: the rejoin reopens the same Raft log, so the old
/// runtime must have let go of it.
///
/// glidex#638: the forget rotated the CA and the other servers' certificates
/// were re-issued, so the rejoined server's replica knows neither the new CA
/// nor their certificates. It must still catch up: keep the bundle its
/// rejoin gave it, and take the leader's messages. And a bundle that lost
/// the CA of its own certificate (as an older release left one) is mended.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_forgotten_server_rejoins_with_its_raft_state_while_running() {
    use glidex_control_plane::cluster::Cluster;
    let _one = serial().await;
    let cps = form(3).await;
    // Long operations follow the rotation the forget starts (no controllers
    // run here), once the cluster is at OP4's level: below it a rotation has
    // none (D32).
    let _runners = run_operations(&cps);
    wait_for_op4_level(&cps).await;
    let lead = leader_index(&cps, &[0, 1, 2]).await;
    // A voter: alone, it stands for election.
    let learner = (0..3).find(|i| *i != lead).unwrap();
    let other = (0..3).find(|i| *i != lead && *i != learner).unwrap();
    let lname = cluster(&cps[learner]).identity.name.clone();
    let old_fp = cluster(&cps[lead]).signing_fp();
    let lc = cluster(&cps[lead]);
    let old_bundle = lc.files.read(lc.files.trust()).unwrap();
    // A server that joins, or rejoins after a forget, while OVN is on joins
    // OVN's databases afresh (glidex#641). The mark is a file of the node's
    // own, which no replicated write can undo. These joined while OVN was
    // off: none is marked, or the oldest server, which must make OVN's
    // databases when OVN is turned on, would join the others instead.
    let pending = |i: usize| cluster(&cps[i]).files.ovn_join_pending().exists();
    for i in 0..3 {
        assert!(!pending(i), "server {i} joined while OVN was off");
    }
    // OVN on, the setting written as `PUT /cluster/settings/ovn` writes it.
    glidex_control_plane::ovn_settings::write(
        &cluster(&cps[lead]).db,
        &glidex_control_plane::ovn_settings::OvnSettings {
            enabled: true,
            ..Default::default()
        },
    )
    .unwrap();

    // It goes silent and is forgotten.
    cluster(&cps[learner]).stop().await;
    wait_until("the node to be reported unreachable", || async {
        node_json(&cps[lead], &lname).await["status"]["ready"] != READY
    })
    .await;
    let (s, r) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{lname}/forget"),
        Some(json!({ "fenced": true, "force": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    // Forgetting a server rotates the CA; the servers left renew onto it.
    let issuer = |cp: &Cp| {
        let c = cluster(cp);
        let der = glidex_control_plane::cluster::pki::pem_bundle_ders(
            &c.files.read(c.files.cert()).unwrap(),
        )
        .unwrap()
        .remove(0);
        glidex_control_plane::cluster::pki::issuer_of(&der, &c.files.read(c.files.trust()).unwrap())
    };
    // A leader that loses its lead for a moment, on a loaded host, tries the
    // rotation again only a minute later (glidex#657).
    let renewal = Duration::from_secs(100);
    wait_within(
        renewal,
        "the remaining servers to renew onto the new CA",
        || async {
            let new_fp = cluster(&cps[lead]).signing_fp();
            new_fp != old_fp
                && [lead, other]
                    .iter()
                    .all(|i| issuer(&cps[*i]).as_deref() == Some(new_fp.as_str()))
        },
    )
    .await;
    let new_fp = cluster(&cps[lead]).signing_fp();
    // The leader's own rotation is an operation too, as `system:ca`
    // (spec/34-operations.md O19), and ends done once the old CA retires:
    // the forgotten server is left out of its count.
    let rot = cps[lead]
        .manager
        .operations()
        .list()
        .unwrap()
        .into_iter()
        .find(|o| o.spec.work.kind() == "rotate-ca")
        .expect("the rotation's operation");
    assert_eq!(rot.meta.created_by, "system:ca", "{rot:?}");
    wait_for("the rotation's operation to end", || async {
        !operation(&cps[lead], &rot.meta.id).running()
    })
    .await;
    let rot = operation(&cps[lead], &rot.meta.id);
    assert_eq!(
        rot.status.state,
        glidex_control_plane::operations::State::Done,
        "{rot:?}"
    );
    assert!(
        rot.status.message.starts_with("every node renewed from CA"),
        "{rot:?}"
    );

    // Its control plane starts again, as at boot: its old identity, its
    // Raft state, nobody to talk to.
    cps[learner].manager.detach_cluster().await.unwrap();
    let cfg = test_config();
    let files =
        glidex_control_plane::cluster::identity::Files::beside(cps[learner].manager.db_path());
    let id = files.load_identity().unwrap().unwrap();
    let c = Cluster::start(
        cps[learner].manager.database(),
        files,
        id,
        cfg.cluster.clone(),
        cps[learner].addr,
    )
    .await
    .unwrap();
    cps[learner].manager.attach_cluster(c);
    // Long enough for its controllers to retry writes it can't make.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let (s, t) = call(
        &cps[lead],
        "POST",
        &format!("/nodes/{lname}/rejoin-token"),
        Some(json!({ "raft_intact": true })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{t}");
    // Through its own API, as `gxctl cluster rejoin` does, with its
    // cluster listener where this test has it (the config's).
    let mut api_cfg = test_config();
    api_cfg.cluster.listen = cps[learner].addr;
    let api = Cp {
        manager: cps[learner].manager.clone(),
        router: glidex_control_plane::api::router(Arc::new(glidex_control_plane::api::App {
            manager: cps[learner].manager.clone(),
            auth: glidex_control_plane::auth::AuthService::disabled_with(
                cps[learner].manager.database(),
                api_cfg,
            )
            .unwrap(),
        })),
        addr: cps[learner].addr,
        secrets: None,
        _dir: tempfile::tempdir().unwrap(),
    };
    let (s, out) = call(
        &api,
        "POST",
        "/cluster/rejoin",
        Some(json!({
            "server": cps[lead].addr.to_string(),
            "token": t["token"],
            "advertise": cps[learner].addr.to_string(),
        })),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{out}");
    wait_until("the rejoined server to be a member again", || async {
        let c = cluster(&cps[lead]);
        let rid = cluster(&cps[learner]).identity.raft_id;
        let l = c.node.as_ref().unwrap();
        l.voters().contains(&rid) || l.learners().contains(&rid)
    })
    .await;
    // Its forget kicked it from OVN's NB and SB clusters: it joins them afresh.
    assert!(pending(learner), "a forgotten server that rejoined");
    // It trusts the CA of its new certificate, and catches up: its replica
    // learns the rotation only from the leader.
    assert_eq!(issuer(&cps[learner]).as_deref(), Some(new_fp.as_str()));
    wait_until("the rejoined server to catch up", || async {
        cluster(&cps[learner])
            .ca_state()
            .is_some_and(|st| st.signing_fp == new_fp)
    })
    .await;

    // A bundle that lost the CA of its own certificate is mended from a
    // server: only that CA comes back.
    let c = cluster(&cps[learner]);
    std::fs::write(c.files.trust(), &old_bundle).unwrap();
    assert_eq!(issuer(&cps[learner]), None);
    assert!(c.repair_trust().await);
    assert_eq!(issuer(&cps[learner]).as_deref(), Some(new_fp.as_str()));
    assert!(!c.repair_trust().await, "nothing to mend any more");
}

/// D37: an agent whose host moved rejoins at its new address, with its
/// control plane stopped (it serves no API of its own). The cluster records
/// the new address, and the tunnel address follows it.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn an_agent_rejoins_at_a_new_address() {
    let _one = serial().await;
    let cfg = test_config();
    let server = new_cp();
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    let agent = new_cp();
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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
    let agent_id = cluster(&agent).identity.node_id.clone();
    let (s, t) = call(
        &server,
        "POST",
        &format!("/nodes/{agent_id}/rejoin-token"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{t}");
    let moved: SocketAddr = format!("127.0.0.2:{}", free_port()).parse().unwrap();
    let opts = |token: &str| manage::RejoinOptions {
        server: server.addr,
        token: token.to_string(),
        node_id: None,
        advertise: Some(moved),
        tunnel_ip: None,
        listen: None,
    };

    // The control plane stops; the offline rejoin changes only its files.
    agent.manager.detach_cluster().await.unwrap();
    let db = agent.manager.db_path().to_path_buf();
    let (name, at) = manage::rejoin_offline(&db, &cfg, opts(t["token"].as_str().unwrap()))
        .await
        .unwrap();
    assert_eq!((name.as_str(), at), ("agent1", moved));
    let files = glidex_control_plane::cluster::identity::Files::beside(&db);
    let id = files.load_identity().unwrap().unwrap();
    assert_eq!(id.node_id, agent_id, "the same node");
    assert_eq!((id.advertise, id.tunnel_ip), (moved, Some(moved.ip())));
    let n = node_json(&server, &agent_id).await;
    assert_eq!(n["status"]["advertise"], moved.to_string(), "{n}");
    assert_eq!(n["status"]["tunnel_ip"], "127.0.0.2", "{n}");
    // The token was single-use.
    let again = manage::rejoin_offline(&db, &cfg, opts(t["token"].as_str().unwrap())).await;
    assert!(again.is_err(), "a used token is refused");

    // Started again (as at boot), it runs with its new identity, and the
    // server reaches it at the new address.
    let c = Cluster::start(
        agent.manager.database(),
        files,
        id,
        cfg.cluster.clone(),
        moved,
    )
    .await
    .unwrap();
    agent.manager.attach_cluster(c);
    wait_for(
        "the server to reach the agent at its new address",
        || async {
            let n = node_json(&server, &agent_id).await;
            n["status"]["ready"] == READY
        },
    )
    .await;

    // A server rejoins through its own API, not offline.
    let sdb = server.manager.db_path().to_path_buf();
    let e = manage::rejoin_offline(&sdb, &cfg, opts("x"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("own API"), "{e}");
}

/// A netd for the DPU chassis tests (spec/31-dpu.md D2): it speaks netd's
/// protocol on a run dir, answers the chassis ops the controllers send,
/// relays the DPU ops to a `RecordingDpuChassis` (the stand-in for the
/// agent) and keeps every request line, so a test can see what reached
/// netd. The DPU's key is made here and stays here, as on a DPU.
/// `dpu_probe` answers `probe`: no DPU until a test reports one.
struct DpuNetd {
    run_dir: std::path::PathBuf,
    requests: Arc<std::sync::Mutex<Vec<String>>>,
    probe: Arc<std::sync::Mutex<Value>>,
    /// The uplinks it was asked for; RoCE ones report `mac`.
    uplinks: Arc<std::sync::Mutex<Vec<glidex_ovs::uplink::UplinkSpec>>>,
    mac: Arc<std::sync::Mutex<String>>,
    dpu: Arc<glidex_netd::dpu_chassis::RecordingDpuChassis>,
    dpu_key_pem: String,
    _dir: tempfile::TempDir,
}

impl DpuNetd {
    fn start() -> DpuNetd {
        use glidex_control_plane::cluster::pki::NodeKey;
        use glidex_netd::dpu_chassis::DpuChassis;
        use glidex_netd::proto::{ErrorBody, Op, Request, Response};
        use std::io::{BufRead, BufReader, Write};

        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let key = NodeKey::generate().unwrap();
        let dpu = Arc::new(glidex_netd::dpu_chassis::RecordingDpuChassis::new(&[
            "dpu0",
        ]));
        *dpu.csr_pem.lock().unwrap() = key.csr(&[], &[]).unwrap();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let probe = Arc::new(std::sync::Mutex::new(json!({})));
        let uplinks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mac = Arc::new(std::sync::Mutex::new("02:00:00:00:00:01".to_string()));
        for name in ["netd.sock", "netd-ro.sock"] {
            let listener = std::os::unix::net::UnixListener::bind(run_dir.join(name)).unwrap();
            let (requests, dpu, probe) = (requests.clone(), dpu.clone(), probe.clone());
            let (uplinks, mac) = (uplinks.clone(), mac.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let (requests, dpu, probe) = (requests.clone(), dpu.clone(), probe.clone());
                    let (uplinks, mac) = (uplinks.clone(), mac.clone());
                    std::thread::spawn(move || {
                        let mut w = stream.try_clone().unwrap();
                        for line in BufReader::new(stream).lines().map_while(Result::ok) {
                            requests.lock().unwrap().push(line.clone());
                            let Ok(req) = serde_json::from_str::<Request>(&line) else {
                                return;
                            };
                            let status = |chassis: &str| {
                                json!({ "chassis": chassis, "controller_running": true, "sb_remotes": [],
                                        "br_int": true, "datapath": "system", "ports": [] })
                            };
                            let uplink = |s: &glidex_ovs::uplink::UplinkSpec| {
                                let mut u = json!({ "record": { "spec": s }, "phase": "active", "live": {} });
                                if let Some(r) = &s.roce {
                                    u["roce"] = json!({ "address": r.address, "subnet": r.subnet, "state": "ok",
                                                        "mac": *mac.lock().unwrap(), "mtu": 9000, "gid_v2": 3 });
                                }
                                u
                            };
                            let ok: Result<Value, glidex_ovs::OvsError> = match &req.op {
                                Op::Hello { .. } => {
                                    Ok(json!({ "protocol": 1, "netd_version": "test" }))
                                }
                                Op::ListUplinks => {
                                    Ok(uplinks.lock().unwrap().iter().map(uplink).collect())
                                }
                                Op::EnsureUplink(a) => {
                                    *uplinks.lock().unwrap() = vec![a.spec.clone()];
                                    Ok(uplink(&a.spec))
                                }
                                Op::EnsureRocePeers(_) => Ok(uplink(&uplinks.lock().unwrap()[0])),
                                Op::EnsureOvnChassis(a) => Ok(status(&a.spec.chassis)),
                                Op::DpuChassisCsr { id, chassis } => {
                                    dpu.csr(id, chassis).map(|csr| json!({ "csr": csr }))
                                }
                                Op::EnsureDpuChassis(a) => dpu
                                    .ensure(&a.id, &a.chassis, &a.sb_remotes, &a.certs)
                                    .map(|s| serde_json::to_value(s).unwrap()),
                                Op::DpuOvnStatus { id } => {
                                    dpu.status(id).map(|s| serde_json::to_value(s).unwrap())
                                }
                                Op::DpuProbe { .. } => Ok(probe.lock().unwrap().clone()),
                                Op::ForgetOvnMember(_) => Ok(Value::Null),
                                // Probe, the central: nothing to say.
                                _ => Ok(json!({})),
                            };
                            let resp = match ok {
                                Ok(v) => Response::ok(req.id, v),
                                Err(e) => Response::err(req.id, ErrorBody::from(&e)),
                            };
                            let mut out = serde_json::to_vec(&resp).unwrap();
                            out.push(b'\n');
                            if w.write_all(&out).is_err() {
                                return;
                            }
                        }
                    });
                }
            });
        }
        DpuNetd {
            run_dir,
            requests,
            probe,
            uplinks,
            mac,
            dpu,
            dpu_key_pem: key.key_pem().to_string(),
            _dir: dir,
        }
    }

    fn cp(&self) -> Cp {
        hypervisors_on_path();
        let dir = tempfile::tempdir().unwrap();
        let manager = VmManager::with_db_path_and_netd(
            dir.path().join("glidex.db"),
            glidex_control_plane::network::Netd::new(&self.run_dir),
        )
        .unwrap();
        let router = create_router(manager.clone());
        manager.set_api_router(router.clone());
        Cp {
            manager,
            router,
            addr: format!("127.0.0.1:{}", free_port()).parse().unwrap(),
            secrets: None,
            _dir: dir,
        }
    }

    /// The requests with op `op`.
    fn ops(&self, op: &str) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["op"] == op)
            .collect()
    }
}

/// spec/09-networking.md §8.7.3: each node's netd gets the other nodes'
/// RoCE addresses, and again when a node joins, its MAC changes or it goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn roce_peers_follow_the_nodes() {
    let _one = serial().await;
    let cfg = test_config();
    let netds = [DpuNetd::start(), DpuNetd::start(), DpuNetd::start()];
    for (i, n) in netds.iter().enumerate() {
        *n.mac.lock().unwrap() = format!("02:00:00:00:00:0{i}");
    }
    // The last list `n` was given: (address, MAC), or none.
    let given = |n: usize| -> Option<Vec<(String, String)>> {
        let r = netds[n].ops("ensure_roce_peers").pop()?;
        assert_eq!(
            (&r["args"]["bridge"], &r["args"]["uplink"]),
            (&json!("gxbr-up"), &json!("br0"))
        );
        let s = |v: &Value| v.as_str().unwrap().to_string();
        Some(
            r["args"]["peers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (s(&p["address"]), s(&p["mac"])))
                .collect(),
        )
    };
    let peer = |i: usize, mac: &str| (format!("192.0.2.{i}"), mac.to_string());

    let server = netds[0].cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    server.manager.start_controllers();
    let body = |address: &str| {
        json!({ "name": "br0", "kind": "UPLINK_KIND_KERNEL", "ifname": "br0",
                "roce": { "address": address, "subnet": "192.0.2.0/24" } })
    };
    let uplinks = "/ovs/bridges/gxbr-up/uplinks";
    let (s, r) = call(&server, "POST", uplinks, Some(body("192.0.2.0.1")), &[]).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{r}");
    let (s, r) = call(&server, "POST", uplinks, Some(body("192.0.2.10")), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{r}");
    assert_eq!(r["uplink"]["roce"]["gid_v2"], 3, "{r}");
    wait_for("the server alone to have no peers", || async {
        given(0) == Some(vec![])
    })
    .await;

    // Agents with an uplink of their own join.
    let mut agents = Vec::new();
    for i in [1, 2] {
        let agent = netds[i].cp();
        agent.manager.configure(&cfg);
        netds[i].uplinks.lock().unwrap().push(
            serde_json::from_value(json!({
                "name": "br0", "bridge": "gxbr-up", "kind": "kernel", "ifname": "br0",
                "roce": { "address": format!("192.0.2.1{i}"), "subnet": "192.0.2.0/24" },
            }))
            .unwrap(),
        );
        let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
            .await
            .unwrap();
        manage::join(
            &agent.manager,
            &cfg,
            JoinOptions {
                server: server.addr,
                token,
                role: NodeRole::Agent,
                advertise: Some(agent.addr),
                tunnel_ip: None,
                name: Some(format!("agent{i}")),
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
        agent.manager.start_controllers();
        let m = agent.manager.clone();
        tokio::task::spawn_blocking(move || m.report_self())
            .await
            .unwrap()
            .unwrap();
        agents.push(agent);
    }
    let (m0, m1, m2) = (
        "02:00:00:00:00:00",
        "02:00:00:00:00:01",
        "02:00:00:00:00:02",
    );
    wait_for("each node to have the two others", || async {
        given(0) == Some(vec![peer(11, m1), peer(12, m2)])
            && given(1) == Some(vec![peer(10, m0), peer(12, m2)])
            && given(2) == Some(vec![peer(10, m0), peer(11, m1)])
    })
    .await;

    // A node's address isn't another's.
    let (s, r) = call(&server, "POST", uplinks, Some(body("192.0.2.11")), &[]).await;
    assert_eq!(s, StatusCode::CONFLICT, "{r}");
    assert!(r.to_string().contains("agent1"), "{r}");

    // A new MAC reaches the others, through the agent's next report.
    *netds[1].mac.lock().unwrap() = "02:00:00:00:00:a1".into();
    let m = agents[0].manager.clone();
    tokio::task::spawn_blocking(move || m.report_self())
        .await
        .unwrap()
        .unwrap();
    let moved = "02:00:00:00:00:a1";
    wait_for("the new MAC", || async {
        given(0) == Some(vec![peer(11, moved), peer(12, m2)])
            && given(2) == Some(vec![peer(10, m0), peer(11, moved)])
    })
    .await;

    // Nothing changes, nothing is sent.
    let calls = || {
        netds
            .iter()
            .map(|n| n.ops("ensure_roce_peers").len())
            .sum::<usize>()
    };
    let before = calls();
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(calls(), before);

    // RoCE set again on an uplink: netd may have dropped the peers.
    let had = netds[0].ops("ensure_roce_peers").len();
    let (s, r) = call(&server, "POST", uplinks, Some(body("192.0.2.10")), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{r}");
    wait_for("the peers sent again", || async {
        netds[0].ops("ensure_roce_peers").len() > had
    })
    .await;

    // A removed node leaves both others.
    let (s, r) = call(
        &server,
        "POST",
        "/nodes/agent2/remove",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    wait_for("the removed node to be nobody's peer", || async {
        given(0) == Some(vec![peer(11, moved)]) && given(1) == Some(vec![peer(10, m0)])
    })
    .await;
}

/// The CN of a PEM certificate.
fn cert_cn(pem: &str) -> String {
    let der = glidex_control_plane::cluster::pki::pem_bundle_ders(pem).unwrap();
    let (_, cert) = x509_parser::parse_x509_certificate(&der[0]).unwrap();
    cert.subject()
        .iter_common_name()
        .next()
        .and_then(|cn| cn.as_str().ok())
        .unwrap()
        .to_string()
}

/// spec/31-dpu.md D2: an agent that reports a prepared DPU gets its chassis
/// enrolled, `node:<id>-dpu`, with a certificate the cluster CA signed for
/// that node and no other; the DPU's key never leaves its netd; removing
/// the node takes both of its chassis out of OVN.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_prepared_dpu_becomes_a_chassis_and_leaves_with_its_node() {
    use glidex_control_plane::node::{DpuState, DpuStatus};
    let _one = serial().await;
    let mut cfg = test_config();
    cfg.reconcile.resync_secs = 5;
    cfg.cluster.ovn.enabled = true;
    let (server_netd, agent_netd) = (DpuNetd::start(), DpuNetd::start());

    let server = server_netd.cp();
    server.manager.configure(&cfg);
    manage::init(
        &server.manager,
        &cfg,
        InitOptions {
            advertise: Some(server.addr),
            tunnel_ip: None,
            listen: Some(server.addr),
        },
    )
    .await
    .unwrap();
    server.manager.initialize().await.unwrap();
    server.manager.start_controllers();
    let agent = agent_netd.cp();
    agent.manager.configure(&cfg);
    let token = manage::join_token(&cluster(&server), NodeRole::Agent, 600, false, "test")
        .await
        .unwrap();
    manage::join(
        &agent.manager,
        &cfg,
        JoinOptions {
            server: server.addr,
            token,
            role: NodeRole::Agent,
            advertise: Some(agent.addr),
            tunnel_ip: None,
            name: Some("agent1".into()),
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
    let (server_id, agent_id) = (
        server.manager.local_node_id(),
        agent.manager.local_node_id(),
    );

    // No DPU reported: nothing is enrolled.
    agent.manager.ensure_ovn_node().await;
    assert!(
        !agent_netd.ops("ensure_ovn_chassis").is_empty(),
        "the node's own chassis"
    );
    assert!(agent_netd.ops("dpu_chassis_csr").is_empty());

    // The agent's netd finds a prepared DPU.
    *agent_netd.probe.lock().unwrap() =
        json!({ "id": "dpu0", "reachable": true, "missing": [], "vfs_total": 16, "vfs_free": 16 });
    wait_for("the DPU's chassis to be enrolled", || async {
        agent.manager.ensure_ovn_node().await;
        !agent_netd.dpu.ensured.lock().unwrap().is_empty()
    })
    .await;

    // spec/31-dpu.md §8.3: an enrolled DPU is not enrolled again on a
    // record that predates it. A report taken while the enrolment
    // restarted the DPU's controller says it isn't connected; netd says it
    // is, and the pass records that instead.
    let chassis = format!("node:{agent_id}-dpu");
    let stale = DpuStatus {
        id: "dpu0".into(),
        state: DpuState::Prepared,
        vfs_total: 16,
        vfs_free: 16,
        chassis: Some(chassis.clone()),
        sb_connected: false,
        ovn_version: None,
    };
    let mut n = server.manager.nodes().get(&agent_id).unwrap().unwrap();
    n.status.dpus = vec![stale];
    n.meta.resource_version += 1;
    server.manager.nodes().put(&n).unwrap();
    wait_for("the agent to see the stale record", || async {
        agent
            .manager
            .nodes()
            .get(&agent_id)
            .ok()
            .flatten()
            .is_some_and(|n| n.status.dpus.first().is_some_and(|d| !d.sb_connected))
    })
    .await;
    agent.manager.ensure_ovn_node().await;
    assert_eq!(
        agent_netd.dpu.ensured.lock().unwrap().len(),
        1,
        "enrolled once"
    );
    wait_for("the DPU recorded as connected", || async {
        server
            .manager
            .nodes()
            .get(&agent_id)
            .ok()
            .flatten()
            .is_some_and(|n| n.status.dpus.first().is_some_and(|d| d.sb_connected))
    })
    .await;

    let ensured = agent_netd.dpu.ensured.lock().unwrap()[0].clone();
    assert_eq!(
        (ensured.id.as_str(), ensured.chassis.as_str()),
        ("dpu0", chassis.as_str())
    );
    assert_eq!(
        ensured.sb_remotes,
        [format!("ssl:{}:6642", server.addr.ip())],
        "the same SB as the node's own chassis"
    );
    // Signed by the cluster CA, for this node's DPU: the CSR's subject
    // ("glidex node (CSR)") is not what names it.
    assert_eq!(cert_cn(&ensured.certs.cert_pem), chassis);
    let leaf =
        glidex_control_plane::cluster::pki::pem_bundle_ders(&ensured.certs.cert_pem).unwrap();
    let trust = std::fs::read_to_string(cluster(&server).files.trust()).unwrap();
    assert!(
        glidex_control_plane::cluster::pki::issuer_of(&leaf[0], &trust).is_some(),
        "issued by the cluster CA"
    );
    assert!(
        glidex_control_plane::cluster::pki::issuer_of(&leaf[0], &ensured.certs.ca_pem).is_some(),
        "the DPU is handed the CA it is checked against"
    );

    // The DPU's key never left its netd: no request to either netd carries
    // it, and the DPU's requests carry no private key at all.
    for netd in [&server_netd, &agent_netd] {
        for line in netd.requests.lock().unwrap().iter() {
            assert!(!line.contains(agent_netd.dpu_key_pem.trim()), "{line}");
        }
    }
    for op in ["dpu_chassis_csr", "ensure_dpu_chassis"] {
        let reqs = agent_netd.ops(op);
        assert!(!reqs.is_empty(), "{op}");
        for r in reqs {
            assert!(!r.to_string().contains("PRIVATE KEY"), "{op}: {r}");
        }
    }
    // The server's netd has no DPU: it was never asked about one.
    assert!(server_netd.ops("dpu_chassis_csr").is_empty());

    // A node can only have its own DPU's certificate: the server asking
    // gets `node:<server>-dpu`, whatever CSR it sends.
    let csr = agent_netd.dpu.csr_pem.lock().unwrap().clone();
    let (cert, _) = cluster(&server).dpu_chassis_cert(&csr).await.unwrap();
    assert_eq!(cert_cn(&cert), format!("node:{server_id}-dpu"));

    // Removing the agent takes both its chassis out of OVN, through the
    // leader's netd.
    let (s, r) = call(
        &server,
        "POST",
        "/nodes/agent1/remove",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let forgotten: Vec<String> = server_netd
        .ops("forget_ovn_member")
        .iter()
        .filter_map(|r| r["args"]["chassis"].as_str().map(str::to_string))
        .collect();
    assert!(
        forgotten.contains(&format!("node:{agent_id}")),
        "{forgotten:?}"
    );
    assert!(forgotten.contains(&chassis), "{forgotten:?}");
    // And a removed node gets no more certificates.
    assert!(cluster(&agent).dpu_chassis_cert(&csr).await.is_err());
}

/// A peer's request (another organization's directory or cluster, signed
/// with an assertion in `Authorization: GlidexPeer …`) taken by a follower
/// reaches the leader with its assertion. The leader's refusal (audited)
/// then says the cluster isn't trusted, not that no assertion came.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_request_on_a_follower_reaches_the_leader_with_its_assertion() {
    let _one = serial().await;
    let cps = form(2).await;
    let leader = leader_index(&cps, &[0, 1]).await;
    let follower = 1 - leader;
    // A write right after an election can answer 503 while the new leader
    // settles (as create_project knows); retry those.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let s = loop {
        let (s, _) = call(
            &cps[follower],
            "POST",
            "/d/local/feed/v1",
            Some(json!({"cluster_id": "storage-1", "revision": ""})),
            &[("authorization", "GlidexPeer not-a-real-assertion")],
        )
        .await;
        if s == StatusCode::SERVICE_UNAVAILABLE && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        break s;
    };
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (_, v) = call(&cps[leader], "GET", "/audit?limit=20", None, &[]).await;
    let seen: Vec<&str> = v["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["action"] == "readFeed")
        .filter_map(|e| e["details"]["why"].as_str())
        .collect();
    assert!(
        seen.contains(&"not a trusted cluster"),
        "the leader met the assertion: {seen:?}"
    );
    assert!(!seen.contains(&"no assertion"), "{seen:?} {v}");
}

/// A test-kind operation (spec/34-operations.md D16) begun on `cp`, as a
/// kind's start path would; the store's write waits for Raft, so off the
/// runtime's threads. A refusal is its status and code.
async fn begin_sleep(
    cp: &Cp,
    ms: u64,
    steps: u32,
) -> Result<glidex_control_plane::operations::Op, (StatusCode, String)> {
    let m = cp.manager.clone();
    tokio::task::spawn_blocking(move || {
        glidex_control_plane::service::operation::begin(
            &m,
            glidex_control_plane::operations::Work::Sleep { ms, steps, fail: 0 },
            "cluster".into(),
            Default::default(),
            None,
            "api:test".into(),
        )
        .map(|(o, _)| o)
        .map_err(|e| (e.status, e.code))
    })
    .await
    .unwrap()
}

/// A VM on `node` asked to run, which is what an evacuation moves, whose
/// launch fails before it records an instance: a directory is where its
/// `launch.json` goes. The tests' firmware and disk don't exist, so a launch
/// that got further would leave an instance whose hypervisor has exited. To
/// a migration's source that is a guest that has left: it would write `sent`
/// and `Switching`, also after a cancel, in the middle of the stand-ins'
/// steps (#436).
async fn asked_to_run_but_not_launched(server: &Cp, name: &str, node: &str) -> String {
    let (s, v) = call(server, "POST", "/vms", Some(vm_body(name, node)), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = vm_of(&v)["id"].as_str().unwrap().to_string();
    glidex_control_plane::paths::ensure_vm_dir(&id).unwrap();
    std::fs::create_dir(glidex_control_plane::paths::vm_paths(&id).launch).unwrap();
    let (s, v) = call(server, "POST", &format!("/vms/{id}/start"), None, &[]).await;
    assert!(s.is_success(), "{s} {v}");
    id
}

/// A node's evacuation (spec/34-operations.md D33–D35, O15–O17), with
/// stand-in migrations as the migration tests have: `POST
/// /nodes/{id}/evacuate` drains the node and starts the operation, its
/// plan in `children`; a repeat answers it (D6); below OP4's level it is
/// refused (D32). A VM already migrating is followed as its child (D35) and
/// moves at the stand-ins' commit; one the check refuses is left, and the
/// evacuation ends `failed`, listing it (O16), the node still draining. A
/// second evacuation, cancelled while its child copies, cancels the child
/// through its own operation as the asker (D34), and ends `cancelled`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_is_evacuated_by_one_migration_per_vm() {
    use glidex_control_plane::models::{InstanceRef, Migration, MigrationPhase};
    use glidex_control_plane::operations::State;
    let _one = serial().await;
    let (server, _other) = server_and_agent().await;
    let agent = idle_agent(&server, "agent2").await;
    let server_id = server.manager.local_node_id();
    let agent_id = agent.manager.local_node_id();
    wait_for("OP4's feature level", || async {
        server.manager.op4_operations_supported()
    })
    .await;
    let mut ids = Vec::new();
    for name in ["moved", "refused"] {
        ids.push(asked_to_run_but_not_launched(&server, name, &server_id).await);
    }
    for id in &ids {
        wait_for("the VMs placed", || async {
            server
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
    let (moved, refused) = (ids[0].clone(), ids[1].clone());
    let record = |placement: glidex_control_plane::models::Placement| {
        let mut p = placement;
        p.node = agent_id.clone();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Migration {
            target: agent_id.clone(),
            phase: MigrationPhase::Preparing,
            started_at: now,
            updated_at: now,
            downtime_ms: 300,
            placement: Some(p),
            ..Default::default()
        }
    };
    let start = |id: String| {
        let (mgr, node) = (server.manager.clone(), agent_id.clone());
        let record = &record;
        async move {
            let p = mgr.get_vm(&id).await.unwrap().status.placement.unwrap();
            mgr.__start_migration_for_tests(&id, Some(&node), record(p), "user:test")
                .await
                .unwrap()
                .operation
                .unwrap()
                .0
                .meta
                .id
        }
    };
    let received: InstanceRef = serde_json::from_value(json!({
        "instance_id": "received-1", "runner": { "kind": "detached" }, "boot_id": "b",
        "launched_generation": 1, "launched_at": 5,
    }))
    .unwrap();
    let seen_by_target = |id: String| {
        let agent = agent.manager.clone();
        async move {
            wait_for("the target to see the record", || async {
                agent
                    .get_vm(&id)
                    .await
                    .ok()
                    .and_then(|v| v.status.migration)
                    .is_some()
            })
            .await;
        }
    };
    let ended = |id: String| {
        let server = &server;
        async move {
            wait_for("the operation's end", || async {
                !operation(server, &id).running()
            })
            .await;
            operation(server, &id)
        }
    };

    // Below OP4's level: refused, and nothing drained.
    set_feature_level(&server, 5).await;
    let (s, v) = call(
        &server,
        "POST",
        &format!("/nodes/{server_id}/evacuate"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"], "operations_unavailable", "{v}");
    set_feature_level(&server, glidex_control_plane::node::FEATURE_LEVEL).await;
    wait_for("OP4's feature level again", || async {
        server.manager.op4_operations_supported()
    })
    .await;

    // A VM already migrating, by a person.
    let theirs = start(moved.clone()).await;
    let (s, v) = call(
        &server,
        "POST",
        &format!("/nodes/{server_id}/evacuate"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["phase"], "NODE_PHASE_DRAINING", "{v}");
    let op = v["operation"]["id"].as_str().unwrap().to_string();
    assert_eq!(v["operation"]["kind"], "evacuate", "{v}");
    assert_eq!(v["operation"]["target"], format!("node:{server_id}"), "{v}");
    assert_eq!(v["operation"]["unit"], "vms", "{v}");
    let names: Vec<&str> = v["children"]
        .as_array()
        .unwrap_or_else(|| panic!("no children: {v}"))
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["moved", "refused"], "{v}");
    // A repeat answers it (D6).
    let (s, v) = call(
        &server,
        "POST",
        &format!("/nodes/{server_id}/evacuate"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["operation"]["id"], op.as_str(), "{v}");
    let node = server.manager.nodes().get(&server_id).unwrap().unwrap();
    assert!(node.spec.unschedulable, "drained");

    // The migration running is followed as its child.
    wait_for("the running migration followed as its child", || async {
        let (_, v) = call(&server, "GET", &format!("/operations/{op}"), None, &[]).await;
        v["children"][0]["operation"] == theirs.as_str()
    })
    .await;
    seen_by_target(moved.clone()).await;
    // A write of the source's after the target saw the record, as the
    // source's own status writes may be (#793): the target's write meets
    // a newer record than its replica has, and is made again.
    server
        .manager
        .write_migration(&moved, |m| m.bytes = 1)
        .await
        .unwrap();
    target_writes(&agent.manager, &moved, "the target's ready", |m| {
        m.phase = MigrationPhase::Copying
    })
    .await;
    server
        .manager
        .write_migration(&moved, |m| {
            m.sent = true;
            m.phase = MigrationPhase::Switching;
        })
        .await
        .unwrap();
    wait_for("the target to see Switching", || async {
        agent
            .manager
            .get_vm(&moved)
            .await
            .ok()
            .and_then(|v| v.status.migration)
            .is_some_and(|m| m.phase == MigrationPhase::Switching)
    })
    .await;
    target_writes(&agent.manager, &moved, "the target's received", |m| {
        m.received = Some(received.clone())
    })
    .await;
    server
        .manager
        .write_migration(&moved, |m| m.source_released = true)
        .await
        .unwrap();
    // Then the next VM, which the check refuses: left, and it fails.
    let o = ended(op.clone()).await;
    assert_eq!(o.status.state, State::Failed, "{o:?}");
    assert_eq!(o.status.phase, "left", "{o:?}");
    assert!(
        o.status.message.starts_with("1 VM still running on ")
            && o.status.message.contains("refused (it can't migrate: ")
            && o.status.message.ends_with("; 1 VM moved"),
        "{}",
        o.status.message
    );
    assert_eq!((o.status.done, o.status.total), (2, 2));
    let (s, v) = call(&server, "GET", &format!("/operations/{op}"), None, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ch = v["children"].as_array().unwrap();
    assert_eq!(ch[0]["outcome"], "moved", "{v}");
    assert_eq!(ch[0]["operation"], theirs.as_str(), "{v}");
    assert_eq!(ch[1]["outcome"], "left", "{v}");
    assert!(
        ch[1]["reason"]
            .as_str()
            .unwrap()
            .starts_with("it can't migrate: "),
        "{v}"
    );
    assert_eq!(
        operation(&server, &theirs).status.state,
        State::Done,
        "the child moved it"
    );
    assert_eq!(
        server
            .manager
            .get_vm(&moved)
            .await
            .unwrap()
            .status
            .placement
            .unwrap()
            .node,
        agent_id
    );
    // The refused VM stays where it was, running: nothing is stopped.
    let r = server.manager.get_vm(&refused).await.unwrap();
    assert_eq!(r.status.placement.unwrap().node, server_id);
    assert_eq!(
        r.spec.power,
        glidex_control_plane::models::PowerState::Running
    );
    // The node stays draining (D33); the end audited as the evacuation's.
    let node = server.manager.nodes().get(&server_id).unwrap().unwrap();
    assert!(node.spec.unschedulable);
    wait_for("the end's audit line", || async {
        !op_ends(&server, &op).is_empty()
    })
    .await;
    let ends = op_ends(&server, &op);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0]["principal"], json!({ "system": "evacuate" }));
    assert_eq!(ends[0]["action"], "drainNode", "{ends:?}");

    // A second evacuation, cancelled while its child copies.
    let (s, v) = call(
        &server,
        "POST",
        &format!("/nodes/{server_id}/undrain"),
        None,
        &[],
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    let cancelled = asked_to_run_but_not_launched(&server, "cancelled", &server_id).await;
    wait_for("the VM placed", || async {
        server
            .manager
            .get_vm(&cancelled)
            .await
            .unwrap()
            .status
            .placement
            .is_some()
    })
    .await;
    let child = start(cancelled.clone()).await;
    let (s, v) = call(
        &server,
        "POST",
        &format!("/nodes/{server_id}/evacuate"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let op2 = v["operation"]["id"].as_str().unwrap().to_string();
    assert_ne!(op2, op);
    wait_for("its child followed", || async {
        let (_, v) = call(&server, "GET", &format!("/operations/{op2}"), None, &[]).await;
        v["children"][0]["operation"] == child.as_str()
    })
    .await;
    seen_by_target(cancelled.clone()).await;
    let (s, v) = call(
        &server,
        "POST",
        &format!("/operations/{op2}/cancel"),
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let asker = operation(&server, &op2).spec.cancel.unwrap().by;
    wait_for("the child's cancel, asked as the asker", || async {
        operation(&server, &child)
            .spec
            .cancel
            .is_some_and(|c| c.by == asker)
    })
    .await;
    wait_for("the migration to cancel", || async {
        agent
            .manager
            .get_vm(&cancelled)
            .await
            .ok()
            .and_then(|v| v.status.migration)
            .is_some_and(|m| m.phase == MigrationPhase::Cancelling)
    })
    .await;
    let vm = server.manager.get_vm(&cancelled).await.unwrap();
    assert!(vm.status.instance.is_none(), "no guest to have left");
    target_writes(&agent.manager, &cancelled, "the target's release", |m| {
        m.target_released = true
    })
    .await;
    server
        .manager
        .write_migration(&cancelled, |m| m.phase = MigrationPhase::Failed)
        .await
        .unwrap();
    let o = ended(op2.clone()).await;
    assert_eq!(o.status.state, State::Cancelled, "{o:?}");
    assert_eq!(o.status.phase, "cancelled", "{o:?}");
    assert!(
        o.status.message.starts_with("cancelled; 0 VMs moved off ")
            && o.status
                .message
                .ends_with(", 1 VM left there, 1 VM not reached"),
        "{}",
        o.status.message
    );
    assert_eq!(operation(&server, &child).status.state, State::Cancelled);
    assert_eq!(
        server
            .manager
            .get_vm(&cancelled)
            .await
            .unwrap()
            .status
            .placement
            .unwrap()
            .node,
        server_id,
        "it stays where it was"
    );
}

fn operation(cp: &Cp, id: &str) -> glidex_control_plane::operations::Op {
    cp.manager
        .operations()
        .get(id)
        .unwrap()
        .expect("the operation")
}

/// The long operations' runner on each of `cps` (only the leader's steps
/// them), for tests whose control planes run no controllers; aborted when
/// the handles drop.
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
/// (spec/34-operations.md D32). A new cluster starts at level 1, and the
/// leader raises it only once every server has reported its own, a few
/// seconds after they joined (longer on a loaded host).
async fn wait_for_op4_level(cps: &[Cp]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !cps.iter().all(|cp| cp.manager.op4_operations_supported()) {
        if tokio::time::Instant::now() >= deadline {
            // Why not: what each server records of every node, and of the
            // cluster.
            let seen: Vec<String> = cps
                .iter()
                .map(|cp| {
                    let nodes: Vec<String> = cp
                        .manager
                        .nodes()
                        .list()
                        .unwrap_or_default()
                        .iter()
                        .map(|n| {
                            format!(
                                "{} {:?} {:?} level {}",
                                n.spec.name,
                                n.spec.role,
                                n.status.phase,
                                n.status.features.feature_level
                            )
                        })
                        .collect();
                    format!(
                        "{}: cluster level {}, nodes [{}]",
                        cluster(cp).identity.name,
                        cluster(cp).feature_level(),
                        nodes.join("; ")
                    )
                })
                .collect();
            panic!(
                "timed out waiting for the cluster to reach OP4's feature level:\n{}",
                seen.join("\n")
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A task aborted when this drops.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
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

/// Sets the cluster's feature level, and what each server reports, to
/// `level` (the leader's lifecycle round raises the cluster's back to the
/// lowest a server reports).
async fn set_feature_level(cp: &Cp, level: u32) {
    let m = cp.manager.clone();
    tokio::task::spawn_blocking(move || {
        for mut n in m.nodes().list().unwrap() {
            n.status.features.feature_level = level;
            m.nodes().put(&n).unwrap();
        }
        m.database()
            .write(
                glidex_control_plane::store::Origin::Controller,
                |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                    tx.open_table(glidex_control_plane::store::TableId::Meta.definition())?
                        .insert("feature_level", level.to_string().as_bytes())?;
                    Ok(())
                },
            )
            .unwrap();
    })
    .await
    .unwrap();
}

/// Sets what node `id` reports as its feature level, and only that.
async fn set_node_feature_level(cp: &Cp, id: &str, level: u32) {
    let (m, id) = (cp.manager.clone(), id.to_string());
    tokio::task::spawn_blocking(move || {
        let mut n = m.nodes().get(&id).unwrap().expect("the node");
        n.status.features.feature_level = level;
        m.nodes().put(&n).unwrap();
    })
    .await
    .unwrap();
}

/// Long operations in a cluster (spec/34-operations.md D3, D5, D15): none
/// is written before every server has the table; one runs on the leader,
/// and when the leader goes the new one resumes it to its end, and ends
/// one cancelled through a follower, each exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn operations_resume_on_a_new_leader_and_wait_for_every_server() {
    let _one = serial().await;
    let cps = form(3).await;
    for cp in &cps {
        cp.manager.start_controllers();
    }
    let leader = leader_index(&cps, &[0, 1, 2]).await;

    // A server of the release before (feature level 2): nothing starts,
    // and the API shows none (D15).
    set_feature_level(&cps[leader], 2).await;
    assert!(!cps[leader].manager.operations_supported());
    let (status, code) = begin_sleep(&cps[leader], 10, 1).await.unwrap_err();
    assert_eq!(
        (status, code.as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "operations_unavailable")
    );
    let (s, v) = call(&cps[leader], "GET", "/operations", None, &[]).await;
    assert_eq!(
        (s, v["operations"].as_array().map(Vec::len)),
        (StatusCode::OK, None),
        "{v}"
    );
    // Every server has it again: the leader raises the level.
    set_feature_level(&cps[leader], glidex_control_plane::node::FEATURE_LEVEL).await;
    wait_until("the feature level to come back", || async {
        cps.iter().all(|cp| cp.manager.operations_supported())
    })
    .await;

    // Two operations on the leader: one to run to its end, one to cancel.
    let a = begin_sleep(&cps[leader], 400, 12).await.unwrap().meta.id;
    let b = begin_sleep(&cps[leader], 1000, 60).await.unwrap().meta.id;
    wait_until("both to make progress on the leader", || async {
        operation(&cps[leader], &a).status.done >= 2 && operation(&cps[leader], &b).status.done >= 1
    })
    .await;
    let before = operation(&cps[leader], &a).status.done;

    // The leader goes; a new one resumes them from their records.
    cluster(&cps[leader]).stop().await;
    let rest: Vec<usize> = (0..3).filter(|i| *i != leader).collect();
    let new_leader = leader_index(&cps, &rest).await;
    let follower = rest.iter().copied().find(|i| *i != new_leader).unwrap();
    wait_until("the new leader to carry them on", || async {
        operation(&cps[new_leader], &a).status.done > before
    })
    .await;

    // Cancelled through the follower (forwarded to the leader).
    let (s, v) = loop {
        let (s, v) = call(
            &cps[follower],
            "POST",
            &format!("/operations/{b}/cancel"),
            None,
            &[],
        )
        .await;
        if s != StatusCode::SERVICE_UNAVAILABLE {
            break (s, v);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["operation"]["cancel_requested_by"].is_string(), "{v}");
    wait_until("the cancel to end it", || async {
        !operation(&cps[new_leader], &b).running()
    })
    .await;
    let ob = operation(&cps[new_leader], &b);
    assert_eq!(
        ob.status.state,
        glidex_control_plane::operations::State::Cancelled,
        "{ob:?}"
    );
    assert!(ob.status.done < 60, "{ob:?}");

    wait_until("the first to end", || async {
        !operation(&cps[new_leader], &a).running()
    })
    .await;
    let oa = operation(&cps[new_leader], &a);
    assert_eq!(
        oa.status.state,
        glidex_control_plane::operations::State::Done,
        "{oa:?}"
    );
    assert_eq!((oa.status.done, oa.status.total), (12, 12));
    // Each ended once, as the runner's, and the replicas agree. The end is
    // audited just after the record ends: waited for.
    for id in [&a, &b] {
        wait_until("the end's audit line", || async {
            !op_ends(&cps[new_leader], id).is_empty()
        })
        .await;
        let ends = op_ends(&cps[new_leader], id);
        assert_eq!(ends.len(), 1, "{id}: {ends:?}");
        assert_eq!(ends[0]["principal"], json!({ "system": "sleep" }));
    }
    wait_until("the follower to have both ends", || async {
        !operation(&cps[follower], &a).running() && !operation(&cps[follower], &b).running()
    })
    .await;
    assert_eq!(operation(&cps[follower], &a), oa);
    assert_eq!(operation(&cps[follower], &b), ob);
}

/// Whether `body` has the series line `line` (a help line can read the same).
fn has(body: &str, line: &str) -> bool {
    body.lines().any(|l| l == line)
}

/// spec/37-metrics.md D3, D6: every server exports its own Raft view; only
/// the leader exports the membership, each follower's lag, and the
/// cluster-wide series, whose labels name nodes but never a VM.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn every_server_exports_its_raft_view_and_the_leader_the_cluster() {
    let _one = serial().await;
    let cps = form(3).await;
    let lead = leader_index(&cps, &[0, 1, 2]).await;
    let node = cps[lead].manager.local_node_id();
    let node_name = cluster(&cps[lead]).identity.name.clone();
    let (s, v) = call(
        &cps[lead],
        "POST",
        "/vms",
        Some(vm_body("secret-vm-name", &node)),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    for (i, cp) in cps.iter().enumerate() {
        let body = glidex_control_plane::metrics::render(&cp.manager).await;
        let leader = i == lead;
        assert!(
            has(&body, &format!("glidex_raft_leader {}", u8::from(leader))),
            "server {i}: {body}"
        );
        assert!(has(&body, "glidex_raft_has_leader 1"), "server {i}: {body}");
        assert!(has(&body, "glidex_raft_stalled 0"), "server {i}: {body}");
        let state = if leader { "leader" } else { "follower" };
        assert!(
            body.contains(&format!("glidex_raft_state{{state=\"{state}\"}} 1")),
            "server {i}: {body}"
        );
        assert_eq!(
            has(&body, "glidex_raft_voters 3"),
            leader,
            "server {i}: {body}"
        );
        assert_eq!(
            body.matches("glidex_raft_replication_lag_entries{node=")
                .count(),
            if leader { 2 } else { 0 },
            "server {i}: {body}"
        );
        // Three nodes, each one-hot over three readiness values.
        assert_eq!(
            body.matches("glidex_node_ready{").count(),
            if leader { 9 } else { 0 },
            "server {i}: {body}"
        );
        assert_eq!(
            body.contains(&format!(
                "glidex_vms{{phase=\"stopped\",node=\"{node_name}\"}} 1"
            )),
            leader,
            "server {i}: {body}"
        );
        assert_eq!(
            has(&body, "glidex_vms_pending 0"),
            leader,
            "server {i}: {body}"
        );
        assert_eq!(
            body.contains(&format!("glidex_node_vms{{node=\"{node_name}\"}} 1")),
            leader,
            "server {i}: {body}"
        );
        assert!(!body.contains("secret-vm-name"), "server {i}: {body}");
    }
}

/// `GET /metrics` on `cp`, through its router; it must answer within 5 s.
async fn scrape(cp: &Cp) -> String {
    let req = Request::builder()
        .uri("/metrics")
        .body(Body::empty())
        .unwrap();
    let resp = tokio::time::timeout(Duration::from_secs(5), cp.router.clone().oneshot(req))
        .await
        .expect("/metrics answers promptly")
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// spec/37-metrics.md D8, and `glidex_raft_stalled` (spec/14-clustering.md
/// D30): a server left alone without a quorum still answers `/metrics`
/// promptly, from its own Raft view and without the cluster-wide series,
/// and says its log stalled once 10 election timeouts pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_server_without_a_quorum_exports_its_own_view_and_its_stall() {
    let _one = serial().await;
    let cps = form(3).await;
    let leader = leader_index(&cps, &[0, 1, 2]).await;
    let rest: Vec<usize> = (0..3).filter(|i| *i != leader).collect();
    let survivor = rest[0];
    let body = scrape(&cps[survivor]).await;
    assert!(has(&body, "glidex_raft_has_leader 1"), "{body}");
    assert!(has(&body, "glidex_raft_stalled 0"), "{body}");
    assert!(has(&body, "glidex_raft_stalled_seconds 0"), "{body}");
    cluster(&cps[leader]).stop().await;
    cluster(&cps[rest[1]]).stop().await;
    // Each scrape answers within `scrape`'s limit; the cache (D10) holds a
    // body for 5 s, and the stall shows after 10 election timeouts of
    // 1.2 s, so 40 s is a margin.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    let body = loop {
        let body = scrape(&cps[survivor]).await;
        if has(&body, "glidex_raft_stalled 1") {
            break body;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the survivor doesn't say its log stalled: {body}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    assert!(has(&body, "glidex_raft_leader 0"), "{body}");
    assert!(has(&body, "glidex_raft_has_leader 0"), "{body}");
    assert!(!has(&body, "glidex_raft_stalled_seconds 0"), "{body}");
    assert!(
        !has(&body, "glidex_raft_state{state=\"leader\"} 1"),
        "{body}"
    );
    // Nobody leads, so nobody exports the cluster-wide series (D3, D8).
    assert!(!body.contains("glidex_raft_voters"), "{body}");
    assert!(!body.contains("glidex_node_ready"), "{body}");
    assert!(!body.contains("glidex_vms_pending"), "{body}");
    // The quorum is gone: a read through the barrier is refused.
    let (s, v) = call(&cps[survivor], "GET", "/projects", None, &[]).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
}
