//! Long operations through the real router (spec/34-operations.md D8, D17,
//! D18), with authentication on: `GET /operations`, `GET /operations/{id}`
//! (`?wait`), `POST /operations/{id}/cancel` and `OperationService` over
//! Connect, with the test kind (D16) and the leader's runner; and how they
//! are watched (D13): `GET /system/operations` and `cluster status`.

mod common;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use glidex_control_plane::api::{self, App, AppState};
use glidex_control_plane::auth::{AuthService, store::TokenKind};
use glidex_control_plane::authz::Ent;
use glidex_control_plane::config::Config;
use glidex_control_plane::operations::{Scope, State, Work};
use glidex_control_plane::store::TableId;
use http_body_util::BodyExt;
use redb::ReadableTable as _;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

const ORIGIN: &str = "https://localhost:5173";
const SVC: &str = "/glidex.operation.v1.OperationService";

struct H {
    router: Router,
    app: AppState,
    _dir: TempDir,
}

fn harness() -> H {
    let dir = TempDir::new().unwrap();
    // SAFETY: test-only; every test sets it the same way before reading it.
    unsafe { std::env::set_var("GLIDEX_RUN_DIR", dir.path().join("run")) };
    let manager = common::with_db_path(dir.path().join("t.db")).unwrap();
    let mut cfg = Config::default();
    cfg.authz.policy_files_dir = dir.path().join("policies");
    cfg.auth.allowed_origins = vec![ORIGIN.into()];
    let auth = AuthService::new(manager.database(), cfg).unwrap();
    let app = Arc::new(App { manager, auth });
    H {
        router: api::router(app.clone()),
        app,
        _dir: dir,
    }
}

impl H {
    fn user(&self, name: &str) -> String {
        self.app
            .auth
            .store
            .user_for_identity("pam", name, name, None, true)
            .unwrap()
            .unwrap()
            .id
    }

    fn admin(&self, name: &str) -> String {
        let id = self.user(name);
        self.app
            .auth
            .add_link(
                "role.system-admin",
                Ent::User(id.clone()),
                Ent::Cluster,
                "test",
            )
            .unwrap();
        self.app
            .auth
            .make_administrator(&Ent::User(id.clone()), "test")
            .unwrap();
        id
    }

    fn token(&self, user: &str) -> String {
        self.app
            .auth
            .create_token(
                "t",
                TokenKind::Personal { owner: user.into() },
                user,
                None,
                None,
                None,
            )
            .unwrap()
            .0
    }

    /// A fresh browser session, for the step-up a cluster action takes.
    fn session(&self, user: &str) -> String {
        let u = self.app.auth.store.user(user).unwrap().unwrap();
        let (cookie, csrf) = self
            .app
            .auth
            .create_session(&u, glidex_control_plane::auth::Method::Pam)
            .unwrap();
        format!("session:{cookie}|{csrf}")
    }

    fn request(&self, method: &str, path: &str, who: &str) -> axum::http::request::Builder {
        let b = Request::builder().method(method).uri(path);
        match who.strip_prefix("session:").and_then(|s| s.split_once('|')) {
            Some((cookie, csrf)) => b
                .header(
                    header::COOKIE,
                    format!("{}={}", glidex_control_plane::auth::SESSION_COOKIE, cookie),
                )
                .header(glidex_control_plane::auth::CSRF_HEADER, csrf)
                .header(header::ORIGIN, ORIGIN),
            None => b.header(header::AUTHORIZATION, format!("Bearer {who}")),
        }
    }

    async fn rest(&self, method: &str, path: &str, who: &str) -> (StatusCode, Value) {
        let req = self.request(method, path, who).body(Body::empty()).unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A unary RPC of `OperationService` over Connect with JSON.
    async fn rpc(&self, method: &str, body: Value, who: &str) -> (StatusCode, Value) {
        self.rpc_on(&format!("{SVC}/{method}"), body, who).await
    }

    /// A unary RPC at `path` over Connect with JSON.
    async fn rpc_on(&self, path: &str, body: Value, who: &str) -> (StatusCode, Value) {
        let req = self
            .request("POST", path, who)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A test-kind operation, started as a kind's start path would.
    fn start(&self, work: Work) -> String {
        let (op, new) = glidex_control_plane::service::operation::begin(
            &self.app.manager,
            work,
            "cluster".into(),
            Scope::default(),
            None,
            "api:starter".into(),
        )
        .unwrap();
        assert!(new);
        op.meta.id
    }

    /// The audit entries (oldest first).
    fn audit(&self) -> Vec<Value> {
        let db = self.app.manager.database();
        let txn = db.begin_read().unwrap();
        let t = txn.open_table(TableId::Audit.definition()).unwrap();
        t.iter()
            .unwrap()
            .map(|r| serde_json::from_slice(r.unwrap().1.value()).unwrap())
            .collect()
    }
}

fn ops_of(v: &Value) -> Vec<Value> {
    v["operations"].as_array().cloned().unwrap_or_default()
}

/// A proto3 JSON 64-bit integer: a string, or absent at 0.
fn num(v: &Value) -> u64 {
    match v {
        Value::Null => 0,
        Value::String(s) => s.parse().unwrap(),
        _ => v.as_u64().unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn operations_are_seen_with_their_target_and_cancelled_under_their_kinds_action() {
    let h = harness();
    let admin = h.admin("ada");
    let at = h.token(&admin);
    let bob = h.user("bob");
    let bt = h.token(&bob);
    let id = h.start(Work::Sleep {
        ms: 60_000,
        steps: 3,
        fail: 0,
    });

    // Reading the target (`readCluster`) sees it.
    let (st, v) = h.rest("GET", "/operations", &at).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let ops = ops_of(&v);
    assert_eq!(ops.len(), 1, "{v}");
    let o = &ops[0];
    assert_eq!(o["id"], id.as_str());
    assert_eq!(
        (
            o["kind"].as_str(),
            o["target"].as_str(),
            o["state"].as_str()
        ),
        (
            Some("sleep"),
            Some("cluster"),
            Some("OPERATION_STATE_RUNNING")
        )
    );
    assert_eq!(o["created_by"], "api:starter");
    assert!(
        num(&o["started_unix"]) > 0 && num(&o["deadline_unix"]) > 0,
        "{o}"
    );
    let (st, v) = h.rest("GET", &format!("/operations/{id}"), &at).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["operation"]["id"], id.as_str());

    // Filters.
    for (q, n) in [
        ("kind=sleep", 1),
        ("kind=migrate", 0),
        ("target=cluster", 1),
        ("target=vm%20x", 0),
        ("state=running", 1),
        ("state=done", 0),
    ] {
        let (st, v) = h.rest("GET", &format!("/operations?{q}"), &at).await;
        assert_eq!((st, ops_of(&v).len()), (StatusCode::OK, n), "{q}: {v}");
    }
    let (st, _) = h.rest("GET", "/operations?state=asleep", &at).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Without read on the target: none listed, not found, can't cancel.
    let (st, v) = h.rest("GET", "/operations", &bt).await;
    assert_eq!((st, ops_of(&v).len()), (StatusCode::OK, 0), "{v}");
    let (st, v) = h.rest("GET", &format!("/operations/{id}"), &bt).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("not_found"))
    );
    let (st, _) = h
        .rest("POST", &format!("/operations/{id}/cancel"), &bt)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, v) = h.rpc("GetOperation", json!({ "id": id }), &bt).await;
    assert_eq!(
        (st, v["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("not_found")),
        "{v}"
    );
    let (st, _) = h.rest("GET", "/operations/0000000000000000", &at).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // A cancel takes the kind's start action (a cluster administrator's,
    // with a recent login) and is audited under it, as the one who asked.
    let s = h.session(&admin);
    let (st, v) = h
        .rest("POST", &format!("/operations/{id}/cancel"), &s)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let o = &v["operation"];
    assert_eq!(
        o["state"], "OPERATION_STATE_RUNNING",
        "the runner ends it: {o}"
    );
    assert_eq!(o["cancel_requested_by"], format!("api:{admin}"));
    let audit = h.audit();
    let cancel = audit
        .iter()
        .find(|e| e["details"]["operation"] == id.as_str() && e["details"]["http"].is_string())
        .unwrap_or_else(|| panic!("no audit of the cancel: {audit:?}"));
    assert_eq!(cancel["action"], "snapshotCluster", "{cancel}");
    assert_eq!(cancel["result"], "ok", "{cancel}");
    assert_eq!(cancel["target"], "cluster", "{cancel}");
    assert!(cancel["principal"].to_string().contains(&admin), "{cancel}");
    // Bob's tries were audited as denied reads... and not as cancels.
    assert!(
        !audit
            .iter()
            .any(|e| e["action"] == "snapshotCluster" && e["result"] != "ok"),
        "{audit:?}"
    );

    // The runner ends it cancelled; `?wait` answers when it has.
    let runner = tokio::spawn(glidex_control_plane::operations::runner::run(
        h.app.manager.clone(),
    ));
    let (st, v) = h
        .rest("GET", &format!("/operations/{id}?wait=20"), &at)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let o = &v["operation"];
    assert_eq!(o["state"], "OPERATION_STATE_CANCELLED", "{o}");
    assert_eq!(o["message"], "cancelled; stopped after step 0 of 3", "{o}");
    assert!(num(&o["finished_unix"]) > 0);
    // Its end is audited as the runner's (D18), with who started it: just
    // after the record ends, so looked for until it's there.
    let mut tries = 0;
    let end = loop {
        let audit = h.audit();
        if let Some(e) = audit
            .iter()
            .find(|e| e["details"]["operation"] == id.as_str() && e["details"]["step"] == "end")
        {
            break e.clone();
        }
        tries += 1;
        assert!(tries < 100, "no audit of the end: {audit:?}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    assert_eq!(end["principal"], json!({ "system": "sleep" }), "{end}");
    assert_eq!(end["action"], "snapshotCluster", "{end}");
    assert_eq!(end["details"]["state"], "cancelled", "{end}");
    assert_eq!(end["details"]["started_by"], "api:starter", "{end}");
    assert_eq!(
        end["details"]["cancelled_by"],
        format!("api:{admin}"),
        "{end}"
    );
    // A cancel of one that has ended answers it as it is.
    let (st, v) = h
        .rest("POST", &format!("/operations/{id}/cancel"), &s)
        .await;
    assert_eq!(
        (st, v["operation"]["state"].as_str()),
        (StatusCode::OK, Some("OPERATION_STATE_CANCELLED"))
    );
    runner.abort();
}

/// The next message of a Connect server stream; `None` at its end.
async fn next_frame(body: &mut Body, buf: &mut Vec<u8>) -> Option<Value> {
    loop {
        if buf.len() >= 5 {
            let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
            if buf.len() >= 5 + len {
                let flags = buf[0];
                let msg: Value = serde_json::from_slice(&buf[5..5 + len]).unwrap();
                buf.drain(..5 + len);
                return (flags & 0x02 == 0).then_some(msg);
            }
        }
        let frame = tokio::time::timeout(Duration::from_secs(20), body.frame())
            .await
            .expect("a frame within 20 s")?
            .unwrap();
        if let Ok(data) = frame.into_data() {
            buf.extend_from_slice(&data);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rpcs_list_get_and_watch_an_operation_to_its_end() {
    let h = harness();
    let admin = h.admin("ada");
    let at = h.token(&admin);
    let runner = tokio::spawn(glidex_control_plane::operations::runner::run(
        h.app.manager.clone(),
    ));
    let id = h.start(Work::Sleep {
        ms: 300,
        steps: 4,
        fail: 1,
    });

    let (st, v) = h
        .rpc("ListOperations", json!({ "kind": "sleep" }), &at)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(ops_of(&v)[0]["id"], id.as_str(), "{v}");

    // The stream: the operation now, then each change, until it ends.
    let msg = json!({ "id": id }).to_string();
    let mut req = vec![0u8];
    req.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    req.extend_from_slice(msg.as_bytes());
    let resp = h
        .router
        .clone()
        .oneshot(
            h.request("POST", &format!("{SVC}/WatchOperation"), &at)
                .header(header::CONTENT_TYPE, "application/connect+json")
                .body(Body::from(req))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let mut buf = Vec::new();
    let mut seen = Vec::new();
    while let Some(m) = next_frame(&mut body, &mut buf).await {
        seen.push(m["operation"].clone());
    }
    let last = seen.last().unwrap();
    assert_eq!(last["state"], "OPERATION_STATE_DONE", "{seen:?}");
    assert_eq!((num(&last["done"]), num(&last["total"])), (4, 4), "{last}");
    assert_eq!(last["unit"], "steps");
    // The failed first try was retried (D4).
    assert_eq!(last["attempts"], 1, "{last}");
    assert_eq!(last["last_error"], "step 1 failed", "{last}");
    let done: Vec<u64> = seen.iter().map(|o| num(&o["done"])).collect();
    assert!(done.windows(2).all(|w| w[0] <= w[1]), "{done:?}");
    assert!(done.len() >= 3, "{seen:?}");

    let (st, v) = h.rpc("GetOperation", json!({ "id": id }), &at).await;
    assert_eq!(
        (st, v["operation"]["state"].as_str()),
        (StatusCode::OK, Some("OPERATION_STATE_DONE")),
        "{v}"
    );
    let (st, v) = h
        .rpc(
            "ListOperations",
            json!({ "state": "OPERATION_STATE_RUNNING" }),
            &at,
        )
        .await;
    assert_eq!((st, ops_of(&v).len()), (StatusCode::OK, 0), "{v}");
    runner.abort();
}

/// Three test-kind operations: one retried 3 times, one ended, one fresh.
/// Their ids, in that order.
fn three_operations(h: &H) -> (String, String, String) {
    let sleep = |steps| Work::Sleep {
        ms: 60_000,
        steps,
        fail: 0,
    };
    let retrying = h.start(sleep(3));
    let ended = h.start(sleep(4));
    let fresh = h.start(sleep(5));
    let ops = h.app.manager.operations();
    let now = glidex_ops::now_ms();
    ops.update(&retrying, |o| {
        for _ in 0..3 {
            o.retry("step 1 failed", now);
        }
    })
    .unwrap();
    ops.update(&ended, |o| {
        o.finish(State::Done, "done", now);
    })
    .unwrap();
    (retrying, ended, fresh)
}

#[tokio::test(flavor = "multi_thread")]
async fn system_operations_counts_by_kind_and_lists_the_ones_that_need_a_look() {
    let h = harness();
    let admin = h.admin("ada");
    let at = h.token(&admin);
    let bob = h.user("bob");
    let bt = h.token(&bob);

    // None yet.
    let (st, v) = h.rest("GET", "/system/operations", &at).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({ "enabled": true, "kinds": {}, "slow": [] }));
    // It takes `readSystemStatus`.
    let (st, v) = h.rest("GET", "/system/operations", &bt).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");

    let (retrying, _, fresh) = three_operations(&h);
    let (st, v) = h.rest("GET", "/system/operations", &at).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["enabled"], true);
    let k = &v["kinds"]["sleep"];
    assert_eq!(k["running"], 2, "{v}");
    assert_eq!(
        k["ended_last_hour"],
        json!({ "done": 1, "failed": 0, "cancelled": 0 }),
        "{v}"
    );
    assert!(k["oldest_running_secs"].is_u64(), "{v}");
    let slow = v["slow"].as_array().unwrap();
    assert_eq!(slow.len(), 1, "{v}");
    let s = &slow[0];
    assert_eq!(s["id"], retrying.as_str());
    assert_eq!(
        (
            s["kind"].as_str(),
            s["target"].as_str(),
            s["reason"].as_str()
        ),
        (Some("sleep"), Some("cluster"), Some("retrying")),
        "{s}"
    );
    assert_eq!(
        (s["attempts"].as_u64(), s["last_error"].as_str()),
        (Some(3), Some("step 1 failed")),
        "{s}"
    );
    assert!(s["age_secs"].is_u64(), "{s}");
    assert!(!v.to_string().contains(&fresh), "{v}");
    // The same counts in /metrics (spec/37-metrics.md §3.3), with no id.
    let body = glidex_control_plane::metrics::render(&h.app.manager).await;
    for line in [
        "glidex_operations_running{kind=\"sleep\"} 2",
        "glidex_operations_ended_last_hour{kind=\"sleep\",result=\"done\"} 1",
        "glidex_operations_ended_last_hour{kind=\"sleep\",result=\"failed\"} 0",
        "glidex_operations_slow{kind=\"sleep\",reason=\"retrying\"} 1",
    ] {
        assert!(body.contains(line), "{line}: {body}");
    }
    assert!(
        body.contains("glidex_operations_oldest_running_seconds{kind=\"sleep\"}"),
        "{body}"
    );
    assert!(
        !body.contains(&retrying) && !body.contains(&fresh),
        "{body}"
    );
    // Still refused with operations to show.
    let (st, _) = h.rest("GET", "/system/operations", &bt).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread")]
async fn cluster_status_carries_the_slow_operations() {
    let h = harness();
    let admin = h.admin("ada");
    let at = h.token(&admin);
    let (st, v) = h.rest("GET", "/cluster/status", &at).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(v.get("slow_operations").is_none(), "none: absent: {v}");

    // Here on a standalone host, which runs operations too.
    let (retrying, _, _) = three_operations(&h);
    let (st, v) = h.rest("GET", "/cluster/status", &at).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["clustered"], false, "{v}");
    assert_eq!(
        v["slow_operations"],
        json!({
            "count": 1,
            "operations": [{
                "id": retrying,
                "kind": "sleep",
                "target": "cluster",
                "reason": "retrying",
                "attempts": 3,
            }],
        }),
        "{v}"
    );
    let (st, v) = h
        .rpc_on(
            "/glidex.cluster.v1.ClusterService/GetClusterStatus",
            json!({}),
            &at,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["slow_operations"]["count"], 1, "{v}");

    // It counts them all and names the oldest 5.
    let now = glidex_ops::now_ms();
    for steps in 10..16 {
        let id = h.start(Work::Sleep {
            ms: 60_000,
            steps,
            fail: 0,
        });
        h.app
            .manager
            .operations()
            .update(&id, |o| {
                o.meta.created_ms = now + u64::from(steps);
                for _ in 0..4 {
                    o.retry("no", now);
                }
            })
            .unwrap();
    }
    let (st, v) = h.rest("GET", "/cluster/status", &at).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let s = &v["slow_operations"];
    assert_eq!(s["count"], 7, "{v}");
    let shown = s["operations"].as_array().unwrap();
    assert_eq!(shown.len(), 5, "{v}");
    assert_eq!(shown[0]["id"], retrying.as_str(), "the oldest first: {v}");
}

/// spec/34-operations.md D21, D9, D18: the old cancel route of a migration
/// followed by an operation cancels through it. Its request is audited
/// under `migrateVm` as the user who asked, with `details.operation`; the
/// runner's ask of the migration's cancel as `system:migration` with the
/// one who asked; the end as `system:migration`, cancelled by that user.
/// A second ask changes nothing, through either route.
#[tokio::test(flavor = "multi_thread")]
async fn the_old_cancel_route_goes_through_a_migrations_operation_as_the_one_who_asked() {
    use glidex_control_plane::models::{Migration, MigrationPhase};
    let h = harness();
    let admin = h.admin("ada");
    let at = h.token(&admin);
    let m = h.app.manager.clone();
    let config = serde_json::from_value(json!({
        "vcpu_count": 1, "mem_size_mib": 256, "kernel_image_path": "/k",
        "rootfs_path": "/r", "kernel_args": ""
    }))
    .unwrap();
    let vm = m.create_vm("moving".into(), config).await.unwrap().id;
    let now = glidex_ops::now_ms() / 1000;
    let record = Migration {
        target: "node-b".into(),
        phase: MigrationPhase::Copying,
        started_at: now,
        updated_at: now,
        downtime_ms: 300,
        ..Default::default()
    };
    let (op, _) = m
        .__start_migration_for_tests(&vm, Some("node-b"), record, "api:starter")
        .await
        .unwrap()
        .operation
        .expect("operations are on");
    let op = op.meta.id;
    let runner = tokio::spawn(glidex_control_plane::operations::runner::run(m.clone()));

    // While it runs, the VM can't stop: `migrating`, naming the operation
    // (D22), over REST and RPC alike.
    let (st, v) = h.rest("POST", &format!("/vms/{vm}/stop"), &at).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "migrating", "{v}");
    assert_eq!(v["details"]["operation"], op.as_str(), "{v}");

    let (st, v) = h
        .rest("POST", &format!("/vms/{vm}/migrate/cancel"), &at)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        v["vm"]["migration"]["phase"], "MIGRATION_PHASE_CANCELLING",
        "answered as before: {v}"
    );
    assert_eq!(v["operation"]["id"], op.as_str(), "{v}");
    assert_eq!(
        v["operation"]["cancel_requested_by"],
        format!("api:{admin}"),
        "{v}"
    );
    let audit = h.audit();
    let asked: Vec<&Value> = audit
        .iter()
        .filter(|e| e["details"]["operation"] == op.as_str() && e["details"]["http"].is_string())
        .collect();
    assert_eq!(asked.len(), 1, "{audit:?}");
    assert_eq!(asked[0]["action"], "migrateVm", "{}", asked[0]);
    assert_eq!(asked[0]["result"], "ok", "{}", asked[0]);
    assert_eq!(asked[0]["target"], format!("vm:{vm}"), "{}", asked[0]);
    assert_eq!(asked[0]["details"]["operation_kind"], "migrate");
    assert!(
        asked[0]["principal"].to_string().contains(&admin),
        "{}",
        asked[0]
    );

    // The runner asks the migration's cancel (already asked: nothing more
    // to write) and audits that step as the migration's controller.
    let step = |what: &'static str| {
        let (h, op) = (&h, op.clone());
        async move {
            for _ in 0..200 {
                let audit = h.audit();
                if let Some(e) = audit.iter().find(|e| {
                    e["details"]["operation"] == op.as_str() && e["details"]["step"] == what
                }) {
                    return e.clone();
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("no audit of the {what} step of {op}");
        }
    };
    let cancel = step("cancel").await;
    assert_eq!(
        cancel["principal"],
        json!({ "system": "migration" }),
        "{cancel}"
    );
    assert_eq!(cancel["action"], "migrateVm", "{cancel}");
    assert_eq!(cancel["target"], format!("vm:{vm}"), "{cancel}");
    assert_eq!(cancel["details"]["started_by"], "api:starter", "{cancel}");
    assert_eq!(
        cancel["details"]["cancelled_by"],
        format!("api:{admin}"),
        "{cancel}"
    );

    // Asked again, through either route: the same, once.
    let (st, v) = h
        .rest("POST", &format!("/vms/{vm}/migrate/cancel"), &at)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["operation"]["id"], op.as_str(), "{v}");
    let s = h.session(&admin);
    let (st, v) = h
        .rest("POST", &format!("/operations/{op}/cancel"), &s)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        v["operation"]["cancel_requested_by"],
        format!("api:{admin}"),
        "the first ask stands: {v}"
    );

    // The nodes let go, the record fails as cancelled, and the operation
    // ends cancelled; its end is audited as the migration's controller.
    m.write_migration(&vm, |r| r.target_released = true)
        .await
        .unwrap();
    m.write_migration(&vm, |r| r.phase = MigrationPhase::Failed)
        .await
        .unwrap();
    let (st, v) = h
        .rest("GET", &format!("/operations/{op}?wait=20"), &at)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["operation"]["state"], "OPERATION_STATE_CANCELLED", "{v}");
    let end = step("end").await;
    assert_eq!(end["principal"], json!({ "system": "migration" }), "{end}");
    assert_eq!(end["action"], "migrateVm", "{end}");
    assert_eq!(end["details"]["state"], "cancelled", "{end}");
    assert_eq!(end["details"]["started_by"], "api:starter", "{end}");
    assert_eq!(
        end["details"]["cancelled_by"],
        format!("api:{admin}"),
        "{end}"
    );
    let audit = h.audit();
    for what in ["cancel", "end"] {
        let n = audit
            .iter()
            .filter(|e| e["details"]["operation"] == op.as_str() && e["details"]["step"] == what)
            .count();
        assert_eq!(n, 1, "{what}: {audit:?}");
    }
    // Then nothing migrates: as before.
    let (st, v) = h
        .rest("POST", &format!("/vms/{vm}/migrate/cancel"), &at)
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("not_migrating")),
        "{v}"
    );
    runner.abort();
}

/// spec/34-operations.md D25, O9, through the router: while a disk moves
/// with an operation, the disk names it; deleting the disk, resizing it and
/// a move elsewhere answer `409 conflict` with `details.operation`, over
/// REST and Connect. The runner follows the move, its progress (D27)
/// seen through `GetOperation`, to its end (the test plays the mover), and
/// the end is audited once under `moveDisk` as `system:disk-move`.
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_moves_operation_is_named_by_its_refusals() {
    use glidex_control_plane::images::{Disk, DiskOrigin, MoveSpec, qemu_img::DiskFormat};
    let h = harness();
    let admin = h.admin("ada");
    let at = h.token(&admin);
    let m = h.app.manager.clone();
    let config = serde_json::from_value(json!({
        "vcpu_count": 1, "mem_size_mib": 256, "kernel_image_path": "/k",
        "rootfs_path": "/r", "kernel_args": ""
    }))
    .unwrap();
    let project = m.create_vm("holder".into(), config).await.unwrap().project;
    let d = Disk::new(
        "dm1".into(),
        "data-mv".into(),
        project,
        DiskFormat::Qcow2,
        1 << 30,
        DiskOrigin::Blank,
    );
    m.images().put_disk(&d).unwrap();
    let spec = MoveSpec {
        datastore: "ds-b".into(),
        node: None,
        mover: m.local_node_id(),
        flatten: false,
        raw: false,
        operation: None,
        cancel_asked: false,
        bytes: 0,
        records_source: false,
        volume_made: None,
        stopped: None,
        checking: false,
    };
    let (op, _) = m
        .__start_move_for_tests("dm1", spec, "api:starter")
        .await
        .unwrap()
        .operation
        .expect("operations are on");
    let op = op.meta.id;
    let runner = tokio::spawn(glidex_control_plane::operations::runner::run(m.clone()));

    let (st, v) = h.rest("GET", "/disks/dm1", &at).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["disk"]["operation"], op.as_str(), "{v}");
    assert_eq!(v["disk"]["moving_to"], "ds-b", "{v}");

    // A delete (O9), refused with the operation.
    let (st, v) = h.rest("DELETE", "/disks/dm1", &at).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "conflict", "{v}");
    assert_eq!(v["details"]["operation"], op.as_str(), "{v}");
    assert!(
        m.images()
            .get_disk("dm1")
            .unwrap()
            .deletion_requested_at
            .is_none()
    );
    // A move to another datastore, and a resize, over Connect.
    let disks = "/glidex.storage.v1.DiskService";
    for (method, body) in [
        ("MoveDisk", json!({ "id": "dm1", "datastore": "local" })),
        ("ResizeDisk", json!({ "id": "dm1", "size_gib": 2 })),
    ] {
        let (st, v) = h.rpc_on(&format!("{disks}/{method}"), body, &at).await;
        assert_ne!(st, StatusCode::OK, "{method}: {v}");
        assert_eq!(v["code"], "aborted", "{method}: {v}");
        let (reason, details) = connect_error(&v);
        assert_eq!(reason.as_deref(), Some("conflict"), "{method}: {v}");
        assert_eq!(details, json!({ "operation": op }), "{method}: {v}");
    }
    // Its progress (D27), as the mover records it: seen through
    // GetOperation, in bytes of the disk's size.
    let mut cur = m.images().get_disk("dm1").unwrap();
    cur.moving.as_mut().unwrap().bytes = 300 << 20;
    m.images().put_disk(&cur).unwrap();
    let mut seen = Value::Null;
    for _ in 0..100 {
        let (st, v) = h.rpc("GetOperation", json!({ "id": op }), &at).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        seen = v["operation"].clone();
        if num(&seen["done"]) == 300 << 20 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(num(&seen["done"]), 300 << 20, "{seen}");
    assert_eq!(num(&seen["total"]), 1 << 30, "{seen}");
    assert_eq!(seen["unit"], "bytes", "{seen}");
    assert_eq!(seen["phase"], "copying", "{seen}");
    // The mover moves it: the operation ends done, the disk names none.
    let cur = m.images().get_disk("dm1").unwrap();
    let mut moved = m.images().moved_record(&cur, cur.moving.as_ref().unwrap());
    moved.conditions.clear();
    m.images().put_disk(&moved).unwrap();
    let (st, v) = h
        .rest("GET", &format!("/operations/{op}?wait=20"), &at)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["operation"]["state"], "OPERATION_STATE_DONE", "{v}");
    assert_eq!(v["operation"]["message"], "moved to datastore ds-b", "{v}");
    assert_eq!(v["operation"]["phase"], "moved", "{v}");
    let (_, v) = h.rest("GET", "/disks/dm1", &at).await;
    assert!(v["disk"]["operation"].is_null(), "{v}");
    // The end's audit line is written after its record: waited for.
    let ends = |h: &H| -> Vec<Value> {
        h.audit()
            .into_iter()
            .filter(|e| e["details"]["operation"] == op.as_str() && e["details"]["step"] == "end")
            .collect()
    };
    for _ in 0..200 {
        if !ends(&h).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let ends = ends(&h);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0]["action"], "moveDisk", "{}", ends[0]);
    assert_eq!(
        ends[0]["principal"],
        json!({ "system": "disk-move" }),
        "{}",
        ends[0]
    );
    assert_eq!(ends[0]["target"], "disk:dm1", "{}", ends[0]);
    runner.abort();
}

/// spec/34-operations.md D26, through the router: `CancelOperation` on a
/// disk move's operation takes `moveDisk` on the disk and is accepted; the
/// runner asks the move's cancel once (the leader sets
/// `moving.cancel_asked`), audited as its `cancel` step; the mover (played by
/// the test) ends the move with the disk where it was; the operation ends
/// cancelled, its end audited once as `system:disk-move` under `moveDisk`
/// with who cancelled it; the disk stays on its datastore and names no
/// operation.
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_moves_cancel_goes_through_its_operation() {
    use glidex_control_plane::images::{Disk, DiskOrigin, MoveSpec, qemu_img::DiskFormat};
    let h = harness();
    let admin = h.admin("ada");
    let at = h.token(&admin);
    let m = h.app.manager.clone();
    let config = serde_json::from_value(json!({
        "vcpu_count": 1, "mem_size_mib": 256, "kernel_image_path": "/k",
        "rootfs_path": "/r", "kernel_args": ""
    }))
    .unwrap();
    let project = m.create_vm("holder".into(), config).await.unwrap().project;
    let d = Disk::new(
        "dm2".into(),
        "data-cx".into(),
        project,
        DiskFormat::Qcow2,
        1 << 30,
        DiskOrigin::Blank,
    );
    m.images().put_disk(&d).unwrap();
    let spec = MoveSpec {
        datastore: "ds-b".into(),
        node: None,
        mover: m.local_node_id(),
        flatten: false,
        raw: false,
        operation: None,
        cancel_asked: false,
        bytes: 0,
        records_source: false,
        volume_made: None,
        stopped: None,
        checking: false,
    };
    let (op, _) = m
        .__start_move_for_tests("dm2", spec, "api:starter")
        .await
        .unwrap()
        .operation
        .expect("operations are on");
    let op = op.meta.id;
    let runner = tokio::spawn(glidex_control_plane::operations::runner::run(m.clone()));

    let s = h.session(&admin);
    let (st, v) = h
        .rest("POST", &format!("/operations/{op}/cancel"), &s)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        v["operation"]["cancel_requested_by"],
        format!("api:{admin}"),
        "{v}"
    );
    // The runner asks the move's cancel of its mover.
    let mut asked = None;
    for _ in 0..200 {
        let d = m.images().get_disk("dm2").unwrap();
        if d.moving.as_ref().is_some_and(|m| m.cancel_asked) {
            asked = Some(d);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let cur = asked.expect("the leader asks the mover to cancel");
    let (_, v) = h.rest("GET", &format!("/operations/{op}"), &at).await;
    assert_eq!(v["operation"]["state"], "OPERATION_STATE_RUNNING", "{v}");

    // The mover stops: the move ends, the disk where it was.
    let mut w = cur.clone();
    w.end_move();
    m.images().put_disk(&w).unwrap();
    let (st, v) = h
        .rest("GET", &format!("/operations/{op}?wait=20"), &at)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["operation"]["state"], "OPERATION_STATE_CANCELLED", "{v}");
    assert_eq!(
        v["operation"]["message"], "cancelled; it stays on datastore local",
        "{v}"
    );
    assert_eq!(v["operation"]["phase"], "cancelled", "{v}");
    let (_, v) = h.rest("GET", "/disks/dm2", &at).await;
    assert!(v["disk"]["operation"].is_null(), "{v}");
    assert!(v["disk"]["moving_to"].is_null(), "{v}");
    assert_eq!(m.images().get_disk("dm2").unwrap().datastore, "local");

    // Audited: the cancel step and the end, once each, as the runner's,
    // under `moveDisk`, with who cancelled; the end is written after its
    // record: waited for.
    let steps = |h: &H, what: &str| -> Vec<Value> {
        h.audit()
            .into_iter()
            .filter(|e| e["details"]["operation"] == op.as_str() && e["details"]["step"] == what)
            .collect()
    };
    for _ in 0..200 {
        if !steps(&h, "end").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for what in ["cancel", "end"] {
        let e = steps(&h, what);
        assert_eq!(e.len(), 1, "{what}: {e:?}");
        let e = &e[0];
        assert_eq!(e["principal"], json!({ "system": "disk-move" }), "{e}");
        assert_eq!(e["action"], "moveDisk", "{e}");
        assert_eq!(e["target"], "disk:dm2", "{e}");
        assert_eq!(e["details"]["started_by"], "api:starter", "{e}");
        assert_eq!(e["details"]["cancelled_by"], format!("api:{admin}"), "{e}");
    }
    assert_eq!(steps(&h, "end")[0]["details"]["state"], "cancelled");
    // The request itself, as the user, under `moveDisk`.
    let asked: Vec<Value> = h
        .audit()
        .into_iter()
        .filter(|e| {
            e["details"]["operation"] == op.as_str()
                && e["action"] == "moveDisk"
                && e["principal"] != json!({ "system": "disk-move" })
        })
        .collect();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(
        asked[0]["details"]["operation_kind"], "move-disk",
        "{}",
        asked[0]
    );
    runner.abort();
}

/// A new image to download from a URL, as a pull records it.
fn pulled_image(id: &str, name: &str) -> glidex_control_plane::images::Image {
    serde_json::from_value(json!({
        "id": id,
        "name": name,
        "source": {"kind": "url", "url": format!("https://example.com/{name}.img")},
        "status": {"state": "downloading", "received_bytes": 0},
        "format": "qcow2",
        "virtual_size_bytes": 0,
        "file_size_bytes": 0,
        "sha256": "",
        "arch": "x86_64",
        "created_at": 0,
    }))
    .unwrap()
}

/// The download's write of image `id`'s status.
fn download(m: &glidex_control_plane::state::VmManager, id: &str, status: Value) {
    let mut i = m.images().get_image(id).unwrap();
    i.status = serde_json::from_value(status).unwrap();
    m.images().put_image(&i).unwrap();
}

/// spec/34-operations.md D28, D29: a pull's `import-image` operation through
/// the router, with authentication on: the image names it; its progress is
/// the bytes received, read with `GetOperation`; `CancelOperation` deletes
/// the image as the caller (`deleteImage`, audited once under it as the
/// user) and it ends cancelled; `DELETE /images/{id}` does the same; one
/// that downloads to the end is done; each end is audited once, as
/// `system:image-import` under `pullImage`; a retry answers a new operation.
#[tokio::test(flavor = "multi_thread")]
async fn an_image_pulls_operation_is_followed_and_cancelled_by_deleting_it() {
    let h = harness();
    let admin = h.admin("ada");
    let at = h.token(&admin);
    let m = h.app.manager.clone();
    let start = |id: &str, name: &str| -> String {
        m.__start_pull_for_tests(pulled_image(id, name), None, "api:starter")
            .unwrap()
            .1
            .expect("operations are on")
            .meta
            .id
    };
    let op = start("im1", "noble-op");
    let runner = tokio::spawn(glidex_control_plane::operations::runner::run(m.clone()));

    let (st, v) = h.rest("GET", "/images/im1", &at).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["operation"], op.as_str(), "{v}");
    download(
        &m,
        "im1",
        json!({"state": "downloading", "received_bytes": 300, "total_bytes": 1000}),
    );
    let mut seen = Value::Null;
    for _ in 0..200 {
        let (_, v) = h.rest("GET", &format!("/operations/{op}"), &at).await;
        if num(&v["operation"]["done"]) == 300 {
            seen = v;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let o = &seen["operation"];
    assert_eq!(o["kind"], "import-image", "{seen}");
    assert_eq!(o["target"], "image:im1", "{seen}");
    assert_eq!(o["unit"], "bytes", "{seen}");
    assert_eq!(o["phase"], "downloading", "{seen}");
    assert_eq!(num(&o["total"]), 1000, "{seen}");
    assert_eq!(o["message"], "downloading noble-op", "{seen}");
    // Over Connect too.
    let (st, v) = h.rpc("GetOperation", json!({ "id": op }), &at).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(num(&v["operation"]["done"]), 300, "{v}");

    // The cancel deletes the image, as the caller.
    let s = h.session(&admin);
    let (st, v) = h
        .rest("POST", &format!("/operations/{op}/cancel"), &s)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        v["operation"]["cancel_requested_by"],
        format!("api:{admin}"),
        "{v}"
    );
    let (st, v) = h
        .rest("GET", &format!("/operations/{op}?wait=20"), &at)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["operation"]["state"], "OPERATION_STATE_CANCELLED", "{v}");
    assert_eq!(
        v["operation"]["message"], "cancelled; image im1 was deleted before its pull ended",
        "{v}"
    );
    let (st, _) = h.rest("GET", "/images/im1", &at).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // `DELETE /images/{id}` during a pull: cancelled too, as the deleter.
    let op2 = start("im2", "jammy-op");
    let (st, v) = h.rest("DELETE", "/images/im2", &s).await;
    assert!(st.is_success(), "{st} {v}");
    let (_, v) = h
        .rest("GET", &format!("/operations/{op2}?wait=20"), &at)
        .await;
    assert_eq!(v["operation"]["state"], "OPERATION_STATE_CANCELLED", "{v}");
    assert_eq!(
        v["operation"]["cancel_requested_by"],
        format!("api:{admin}"),
        "{v}"
    );

    // A pull to its end: done.
    let op3 = start("im3", "trixie-op");
    download(&m, "im3", json!({"state": "verifying"}));
    download(&m, "im3", json!({"state": "ready"}));
    let (_, v) = h
        .rest("GET", &format!("/operations/{op3}?wait=20"), &at)
        .await;
    assert_eq!(v["operation"]["state"], "OPERATION_STATE_DONE", "{v}");
    assert_eq!(v["operation"]["message"], "trixie-op is ready", "{v}");
    let (_, v) = h.rest("GET", "/images/im3", &at).await;
    assert!(v["image"]["operation"].is_null(), "{v}");

    // A failed one, retried: a new operation, in the answer.
    let op4 = start("im4", "alma-op");
    download(&m, "im4", json!({"state": "failed", "reason": "HTTP 500"}));
    let (_, v) = h
        .rest("GET", &format!("/operations/{op4}?wait=20"), &at)
        .await;
    assert_eq!(v["operation"]["state"], "OPERATION_STATE_FAILED", "{v}");
    assert_eq!(v["operation"]["message"], "HTTP 500", "{v}");
    let (st, v) = h.rest("POST", "/images/im4/retry", &s).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{v}");
    let op5 = v["operation"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!op5.is_empty() && op5 != op4, "{v}");
    assert_eq!(v["operation"]["kind"], "import-image", "{v}");
    assert_eq!(v["image"]["operation"], op5.as_str(), "{v}");

    // Audited: each end once, as the runner's, under `pullImage`; the
    // cancel's request and the delete's once each, as the user, under
    // `deleteImage`.
    let ends = |h: &H, op: &str| -> Vec<Value> {
        h.audit()
            .into_iter()
            .filter(|e| e["details"]["operation"] == op && e["details"]["step"] == "end")
            .collect()
    };
    for (op, state) in [
        (&op, "cancelled"),
        (&op2, "cancelled"),
        (&op3, "done"),
        (&op4, "failed"),
    ] {
        for _ in 0..200 {
            if !ends(&h, op).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let e = ends(&h, op);
        assert_eq!(e.len(), 1, "{op}: {e:?}");
        let e = &e[0];
        assert_eq!(e["principal"], json!({ "system": "image-import" }), "{e}");
        assert_eq!(e["action"], "pullImage", "{e}");
        assert_eq!(e["details"]["kind"], "import-image", "{e}");
        assert_eq!(e["details"]["started_by"], "api:starter", "{e}");
        assert_eq!(e["details"]["state"], state, "{e}");
        if state == "cancelled" {
            assert_eq!(e["details"]["cancelled_by"], format!("api:{admin}"), "{e}");
        }
    }
    for op in [&op, &op2] {
        let asked: Vec<Value> = h
            .audit()
            .into_iter()
            .filter(|e| {
                e["details"]["operation"] == op.as_str()
                    && e["action"] == "deleteImage"
                    && e["principal"] != json!({ "system": "image-import" })
            })
            .collect();
        assert_eq!(asked.len(), 1, "{asked:?}");
    }
    let cancel = h
        .audit()
        .into_iter()
        .find(|e| e["details"]["operation"] == op.as_str() && e["action"] == "deleteImage")
        .unwrap();
    assert_eq!(
        cancel["details"]["operation_kind"], "import-image",
        "{cancel}"
    );
    // No runner cancel step: the request deleted the image itself.
    assert!(
        !h.audit()
            .iter()
            .any(|e| e["details"]["operation"] == op.as_str() && e["details"]["step"] == "cancel")
    );
    runner.abort();
}

/// The reason and `glidex.api.v1.ErrorDetails` of a Connect error.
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

/// spec/24-storage.md S41, OP3 task 6's finding 1, through the router: a
/// move off hyperstor to another datastore, onto it on a node that doesn't
/// reach it, or between two hyperstor clusters, is refused at the start, `400 invalid_disk` over
/// REST and `invalid_argument` (reason `invalid_disk`) over Connect, with
/// no operation made and nothing recorded on the disk.
#[tokio::test(flavor = "multi_thread")]
async fn moves_onto_off_or_between_hyperstor_clusters_are_refused_at_the_start() {
    use glidex_control_plane::datastore::record::{self, Datastore, DriverSpec, HyperstorIdentity};
    use glidex_control_plane::images::{Disk, DiskOrigin, qemu_img::DiskFormat};
    let h = harness();
    let admin = h.admin("ada");
    let at = h.token(&admin);
    let m = h.app.manager.clone();
    // Two hyperstor clusters' pools: their identities name the cluster.
    for (id, cluster, pool) in [("hs-a", "c-one", 1), ("hs-x", "c-two", 1)] {
        let ds = Datastore {
            id: id.into(),
            name: id.into(),
            driver: DriverSpec::Hyperstor {
                api: vec!["192.0.2.11:8850".into()],
                map: "192.0.2.11:8849".into(),
                pool,
                identity: Some(HyperstorIdentity {
                    cert: String::new(),
                    root: String::new(),
                    name: format!("hyperstor://{cluster}/mgmt/glidex"),
                    not_after: u64::MAX,
                }),
                mgmt_url: None,
                addresses_checked: None,
                node_paths: Default::default(),
            },
            nodes: Vec::new(),
            default_for_disks: false,
            default_for_vms: false,
            overcommit: true,
            created_at: 1,
        };
        record::put(&m.database(), &ds, &record::root()).unwrap();
    }
    let config = serde_json::from_value(json!({
        "vcpu_count": 1, "mem_size_mib": 256, "kernel_image_path": "/k",
        "rootfs_path": "/r", "kernel_args": ""
    }))
    .unwrap();
    let project = m.create_vm("holder".into(), config).await.unwrap().project;
    let mut on_hs = Disk::new(
        "dh1".into(),
        "on-hyperstor".into(),
        project.clone(),
        DiskFormat::Raw,
        1 << 30,
        DiskOrigin::Blank,
    );
    on_hs.datastore = "hs-a".into();
    m.images().put_disk(&on_hs).unwrap();
    let mut on_local = Disk::new(
        "dl1".into(),
        "on-local".into(),
        project,
        DiskFormat::Qcow2,
        1 << 30,
        DiskOrigin::Blank,
    );
    on_local.node = Some(m.local_node_id());
    m.images().put_disk(&on_local).unwrap();

    let cases = [
        (
            "dh1",
            "local",
            "can't be moved off a hyperstor datastore yet",
        ),
        ("dl1", "hs-a", "doesn't reach datastore hs-a"),
        (
            "dh1",
            "hs-x",
            "can't be moved between hyperstor clusters yet",
        ),
    ];
    for (disk, to, says) in cases {
        // REST.
        let req = h
            .request("POST", &format!("/disks/{disk}/move"), &at)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "datastore": to }).to_string()))
            .unwrap();
        let resp = h.router.clone().oneshot(req).await.unwrap();
        let st = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(st, StatusCode::BAD_REQUEST, "{disk} to {to}: {v}");
        assert_eq!(v["error"], "invalid_disk", "{v}");
        assert!(v["message"].as_str().unwrap().contains(says), "{v}");
        // Connect.
        let (st, v) = h
            .rpc_on(
                "/glidex.storage.v1.DiskService/MoveDisk",
                json!({ "id": disk, "datastore": to }),
                &at,
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{disk} to {to}: {v}");
        assert_eq!(v["code"], "invalid_argument", "{v}");
        assert_eq!(connect_error(&v).0.as_deref(), Some("invalid_disk"), "{v}");
        assert!(v["message"].as_str().unwrap().contains(says), "{v}");
        let d = m.images().get_disk(disk).unwrap();
        assert!(d.moving.is_none() && d.operation.is_none(), "{d:?}");
    }
    assert!(m.operations().list().unwrap().is_empty(), "no operation");
}
