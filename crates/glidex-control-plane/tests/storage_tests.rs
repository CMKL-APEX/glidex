//! The storage family on its RPCs and REST twins (spec/18-grpc.md §9.1,
//! G2): proto-shaped answers, the old request shape still read, and disk
//! names unique per tenant (spec/19-tenancy.md D24).

mod common;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use buffa::Message;
use glidex_api::proto::glidex::storage::v1 as pb;
use glidex_control_plane::api::{self, App, AppState};
use glidex_control_plane::auth::{AuthService, store::TokenKind};
use glidex_control_plane::authz::Ent;
use glidex_control_plane::config::Config;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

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

const ORIGIN: &str = "https://localhost:5173";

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

    /// A fresh browser session (`cookie|csrf`): a recent login, for the
    /// step-up actions (deleting tenants, admissions).
    fn session(&self, user: &str) -> String {
        let u = self.app.auth.store.user(user).unwrap().unwrap();
        let (cookie, csrf) = self
            .app
            .auth
            .create_session(&u, glidex_control_plane::auth::Method::Pam)
            .unwrap();
        format!("session:{cookie}|{csrf}")
    }

    /// A system administrator as bootstrap or migration makes one.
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

    async fn rest(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        token: &str,
    ) -> (StatusCode, Value) {
        let b = Request::builder().method(method).uri(path);
        let b = match token
            .strip_prefix("session:")
            .and_then(|s| s.split_once('|'))
        {
            Some((cookie, csrf)) => b
                .header(
                    header::COOKIE,
                    format!("{}={}", glidex_control_plane::auth::SESSION_COOKIE, cookie),
                )
                .header(glidex_control_plane::auth::CSRF_HEADER, csrf)
                .header(header::ORIGIN, ORIGIN),
            None => b.header(header::AUTHORIZATION, format!("Bearer {token}")),
        };
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// The Connect protocol with JSON: what curl or a script sends.
    async fn connect(&self, method: &str, body: Value, token: &str) -> (StatusCode, Value) {
        let req = Request::post(format!("/{method}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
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

    /// gRPC with a binary message; returns grpc-status and the reply.
    async fn grpc<M: Message>(&self, path: &str, msg: &M, token: &str) -> (String, Vec<u8>) {
        let bytes = msg.encode_to_vec();
        let mut body = vec![0u8];
        body.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        body.extend_from_slice(&bytes);
        let req = Request::post(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/grpc")
            .body(Body::from(body))
            .unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let headers = resp.headers().clone();
        let collected = resp.into_body().collect().await.unwrap();
        let status = collected
            .trailers()
            .and_then(|t| t.get("grpc-status"))
            .or_else(|| headers.get("grpc-status"))
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let b = collected.to_bytes();
        let msg = if b.len() >= 5 {
            b[5..5 + u32::from_be_bytes([b[1], b[2], b[3], b[4]]) as usize].to_vec()
        } else {
            Vec::new()
        };
        (status, msg)
    }
}

/// A tenant `slug`, admitted here, with one project; returns the
/// project's id.
async fn tenant_with_project(h: &H, s: &str, slug: &str, project: &str) -> String {
    let (st, v) = h
        .rest("POST", "/tenants", Some(json!({"slug": slug})), s)
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let (st, v) = h
        .rest("PUT", &format!("/admissions/{slug}"), Some(json!({})), s)
        .await;
    assert!(st.is_success(), "{v}");
    let tenant = h.app.auth.tenants.resolve(slug).unwrap().id;
    h.app
        .manager
        .projects()
        .create_in(&tenant, project, String::new(), None)
        .unwrap()
        .id
}

fn blank(name: &str, project: &str) -> Value {
    json!({"name": name, "project": project, "size_bytes": "1048576"})
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_names_are_unique_per_tenant() {
    let h = harness();
    let admin = h.admin("ada");
    let s = h.session(&admin);
    let pa = tenant_with_project(&h, &s, "acme", "pa").await;
    let pa2 = h
        .app
        .manager
        .projects()
        .create_in(
            &h.app.auth.tenants.resolve("acme").unwrap().id,
            "pa2",
            String::new(),
            None,
        )
        .unwrap()
        .id;
    let pd = h
        .app
        .manager
        .projects()
        .create("pd", String::new(), None)
        .unwrap()
        .id;

    // The same name in two tenants; not twice in one.
    let (st, v) = h.rest("POST", "/disks", Some(blank("data", &pd)), &s).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let in_default = v["disk"]["id"].as_str().unwrap().to_string();
    let (st, v) = h.rest("POST", "/disks", Some(blank("data", &pa)), &s).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let in_acme = v["disk"]["id"].as_str().unwrap().to_string();
    let (st, v) = h
        .rest("POST", "/disks", Some(blank("data", &pa2)), &s)
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("conflict")),
        "{v}"
    );

    // Someone who sees both tenants names the disk by id.
    let t = h.token(&admin);
    let (st, v) = h.rest("GET", "/disks/data", None, &t).await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("ambiguous")),
        "{v}"
    );
    let (st, v) = h.rest("GET", &format!("/disks/{in_acme}"), None, &t).await;
    assert_eq!(
        (st, v["disk"]["project"].as_str()),
        (StatusCode::OK, Some(pa.as_str())),
        "{v}"
    );

    // A member of acme only gets acme's.
    let bob = h.user("bob");
    h.app
        .auth
        .add_link(
            "role.editor",
            Ent::User(bob.clone()),
            Ent::Project(pa.clone()),
            "test",
        )
        .unwrap();
    let (st, v) = h.rest("GET", "/disks/data", None, &h.token(&bob)).await;
    assert_eq!(
        (st, v["disk"]["id"].as_str()),
        (StatusCode::OK, Some(in_acme.as_str())),
        "{v}"
    );
    let (st, _) = h
        .rest("GET", &format!("/disks/{in_default}"), None, &h.token(&bob))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // And the manager resolves a VM's disk names in the VM's tenant.
    let d = h.app.manager.get_disk_for(&pa2, "data").await.unwrap();
    assert_eq!(d.id, in_acme);
    let d = h.app.manager.get_disk_for(&pd, "data").await.unwrap();
    assert_eq!(d.id, in_default);
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_answers_in_the_proto_shape_and_refuses_the_old_one() {
    let h = harness();
    let admin = h.admin("ada");
    let s = h.session(&admin);
    let p = h
        .app
        .manager
        .projects()
        .create("p", String::new(), None)
        .unwrap()
        .id;

    // An old enum value is refused (spec/18-grpc.md G-D12).
    let (st, v) = h
        .rest(
            "POST",
            "/disks",
            Some(json!({"name": "old", "project": p, "size_bytes": 2097152, "format": "raw"})),
            &s,
        )
        .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid")),
        "{v}"
    );
    // A numeric size still reads (proto3 JSON takes a number or a string).
    let body =
        json!({"name": "old", "project": p, "size_bytes": 2097152, "format": "DISK_FORMAT_RAW"});
    let req = Request::post("/disks")
        .header(header::AUTHORIZATION, format!("Bearer {}", h.token(&admin)))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let v: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let d = &v["disk"];
    assert_eq!(d["format"], "DISK_FORMAT_RAW", "{v}");
    let sized = pb::Disk {
        size_bytes: 2_097_152,
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(&sized).unwrap()["size_bytes"],
        "2097152",
        "64-bit numbers are strings"
    );
    assert_eq!(d["origin"], json!({"blank": {}}));
    assert_eq!(d["phase"], "DISK_PHASE_PENDING");
    assert!(d["created_at"].as_str().unwrap().ends_with('Z'), "RFC 3339");

    // Lists are wrapped.
    let (st, v) = h
        .rest("GET", &format!("/disks?project={p}"), None, &s)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["disks"].as_array().unwrap().len(), 1, "{v}");

    // Credentials: the update changes what it names.
    let c = json!({"project": p, "username": "dev", "password": "pw-1-long-enough", "ssh_authorized_keys": ["ssh-ed25519 AAAA k"]});
    let (st, v) = h.rest("POST", "/credentials", Some(c), &s).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["credential"]["has_password"], true);
    assert!(!v.to_string().contains("pw-1-long-enough"));
    let (st, v) = h
        .rest(
            "PUT",
            &format!("/credentials/dev?project={p}"),
            Some(json!({"ssh_authorized_keys": []})),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["credential"]["has_password"], true, "the password stays");
    assert!(
        v["credential"].get("ssh_authorized_keys").is_none(),
        "keys cleared: {v}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn storage_services_over_connect_and_grpc() {
    let h = harness();
    let admin = h.admin("ada");
    let t = h.token(&admin);
    let p = h
        .app
        .manager
        .projects()
        .create("p", String::new(), None)
        .unwrap()
        .id;

    // gRPC: create a disk, then read it.
    let req = pb::CreateDiskRequest {
        name: "g".into(),
        project: Some(p.clone()),
        size_bytes: Some(1 << 20),
        ..Default::default()
    };
    let (st, bytes) = h
        .grpc("/glidex.storage.v1.DiskService/CreateDisk", &req, &t)
        .await;
    assert_eq!(st, "0");
    let made = pb::CreateDiskResponse::decode_from_slice(&bytes).unwrap();
    let id = made.disk.as_option().unwrap().id.clone();
    assert_eq!(made.settled, None, "not waited for");
    let (st, bytes) = h
        .grpc(
            "/glidex.storage.v1.DiskService/GetDisk",
            &pb::GetDiskRequest {
                id: "g".into(),
                ..Default::default()
            },
            &t,
        )
        .await;
    assert_eq!(st, "0");
    assert_eq!(
        pb::GetDiskResponse::decode_from_slice(&bytes)
            .unwrap()
            .disk
            .as_option()
            .unwrap()
            .id,
        id
    );
    let (st, _) = h
        .grpc(
            "/glidex.storage.v1.DiskService/GetDisk",
            &pb::GetDiskRequest {
                id: "nope".into(),
                ..Default::default()
            },
            &t,
        )
        .await;
    assert_eq!(st, "5", "not found");

    // Connect JSON: credentials and images.
    let (st, v) = h
        .connect(
            "glidex.storage.v1.CredentialService/CreateCredential",
            json!({"project": p, "username": "ops", "password": "pw-2-long-enough"}),
            &t,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(!v.to_string().contains("pw-2-long-enough"));
    let (st, v) = h
        .connect(
            "glidex.storage.v1.CredentialService/ListCredentials",
            json!({"project": p}),
            &t,
        )
        .await;
    assert_eq!(
        (st, v["credentials"][0]["username"].as_str()),
        (StatusCode::OK, Some("ops")),
        "{v}"
    );
    let (st, v) = h
        .connect("glidex.storage.v1.ImageService/ListImages", json!({}), &t)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v) = h
        .connect(
            "glidex.storage.v1.ImageService/GetImageCatalog",
            json!({"arch": "ARCH_X86_64"}),
            &t,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(v["items"].as_array().is_some_and(|i| !i.is_empty()), "{v}");

    // Deleting answers without the disk once it is gone.
    let (st, bytes) = h
        .grpc(
            "/glidex.storage.v1.DiskService/DeleteDisk",
            &pb::DeleteDiskRequest {
                id: id.clone(),
                ..Default::default()
            },
            &t,
        )
        .await;
    assert_eq!(st, "0");
    assert!(
        pb::DeleteDiskResponse::decode_from_slice(&bytes)
            .unwrap()
            .disk
            .as_option()
            .is_none()
    );
}

/// A disk that can't be made yet waits between attempts. Each attempt
/// writes the disk, and that write queues it again; it used to run again at
/// once, about ten times a second, each with two store writes and a call to
/// the datastore (a hyperstor project not linked yet, S34).
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_that_cant_be_made_yet_waits_between_attempts() {
    use glidex_control_plane::store::{Origin, TableId};
    let dir = TempDir::new().unwrap();
    let manager = common::with_db_path(dir.path().join("glidex.db")).unwrap();
    // An image the catalog says is ready, whose file this host hasn't got.
    let id = "img-elsewhere";
    let img = json!({
        "id": id, "name": "elsewhere", "kind": "disk",
        "source": { "kind": "url", "url": "http://example.invalid/x", "expected_sha256": "00" },
        "status": { "state": "ready" }, "format": "qcow2", "virtual_size_bytes": 64 << 20,
        "file_size_bytes": 1, "sha256": "00", "arch": "x86_64", "created_at": 1,
    });
    manager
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
    manager
        .images()
        .sync_keys(TableId::Images, &[id.to_string()]);
    let disk = manager
        .create_disk(glidex_control_plane::images::CreateDiskRequest {
            name: "later".into(),
            image: Some(id.into()),
            ..Default::default()
        })
        .await
        .unwrap();

    let wait = manager.reconcile_disk(&disk.id).await.unwrap();
    assert!(wait.is_some_and(|w| !w.is_zero()), "{wait:?}");
    let d = manager.images().get_disk(&disk.id).unwrap();
    assert!(
        d.conditions
            .iter()
            .any(|c| c.reason == "ImageNotReady" && c.message.contains("copied")),
        "{:?}",
        d.conditions
    );
    // Queued again at once (its own write did that): it doesn't try yet.
    let rev = manager.database().revision();
    for _ in 0..5 {
        let again = manager.reconcile_disk(&disk.id).await.unwrap();
        assert!(again.is_some_and(|w| !w.is_zero()), "{again:?}");
    }
    assert_eq!(
        manager.database().revision(),
        rev,
        "no writes while it waits"
    );
}

/// The checkpoint controller on its node (spec/33-agent-sandboxes.md §5.1):
/// one whose VM is gone fails, saying so; one still `taking` when a round
/// starts (the control plane stopped meanwhile) fails, saying why; one
/// asked to go has its directory removed, then its record; another node's
/// is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn the_checkpoint_controller_fails_cleans_up_and_keeps_to_its_node() {
    use glidex_control_plane::sandbox::checkpoint::{self, Checkpoint, CheckpointPhase};
    let dir = TempDir::new().unwrap();
    let manager = common::with_db_path(dir.path().join("glidex.db")).unwrap();
    let db = manager.database();
    let me = manager.local_node_id();

    let gone = Checkpoint::new(
        "c-gone".into(),
        "no-such-vm".into(),
        "p".into(),
        me.clone(),
        1,
    );
    checkpoint::create(&db, &gone).unwrap();
    manager.reconcile_checkpoint("c-gone").await.unwrap();
    let c = checkpoint::find(&db, "c-gone").unwrap().unwrap();
    assert_eq!(c.phase, CheckpointPhase::Failed);
    assert!(
        c.message.as_deref().unwrap().contains("VM is gone"),
        "{c:?}"
    );

    let mut taking = Checkpoint::new(
        "c-taking".into(),
        "no-such-vm".into(),
        "p".into(),
        me.clone(),
        1,
    );
    taking.phase = CheckpointPhase::Taking;
    checkpoint::create(&db, &taking).unwrap();
    manager.reconcile_checkpoint("c-taking").await.unwrap();
    let c = checkpoint::find(&db, "c-taking").unwrap().unwrap();
    assert_eq!(c.phase, CheckpointPhase::Failed);
    assert!(
        c.message.as_deref().unwrap().contains("stopped while"),
        "{c:?}"
    );

    // Asked to go: its directory, then its record.
    let files = checkpoint::dir_of(dir.path(), "c-gone");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("state.json"), "{}").unwrap();
    checkpoint::request_delete(&db, "c-gone", 2).unwrap();
    manager.reconcile_checkpoint("c-gone").await.unwrap();
    assert!(checkpoint::find(&db, "c-gone").unwrap().is_none());
    assert!(!files.exists());

    let theirs = Checkpoint::new(
        "c-theirs".into(),
        "no-such-vm".into(),
        "p".into(),
        "another-node".into(),
        1,
    );
    checkpoint::create(&db, &theirs).unwrap();
    manager.reconcile_checkpoint("c-theirs").await.unwrap();
    assert_eq!(
        checkpoint::find(&db, "c-theirs").unwrap().unwrap().phase,
        CheckpointPhase::Pending
    );
}

/// A fork's disk on a datastore other than hyperstor fails for good, saying
/// why, rather than being made blank (spec/33-agent-sandboxes.md D1, §6).
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_disk_off_hyperstor_fails_saying_why() {
    use glidex_control_plane::images::qemu_img::DiskFormat;
    use glidex_control_plane::images::{Disk, DiskOrigin, DiskPhase};
    use glidex_control_plane::store::{Origin, TableId};
    let dir = TempDir::new().unwrap();
    let manager = common::with_db_path(dir.path().join("glidex.db")).unwrap();
    let mut d = Disk::new(
        "d-fork".into(),
        "fork-root".into(),
        manager.default_project_id(),
        DiskFormat::Raw,
        1 << 30,
        DiskOrigin::Fork {
            checkpoint: "c1".into(),
            disk: "d-parent".into(),
            volume: "vol-parent".into(),
            epoch: 1,
        },
    );
    d.phase = DiskPhase::Pending;
    manager
        .database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Disks.definition())?
                    .insert("d-fork", serde_json::to_vec(&d).unwrap().as_slice())?;
                Ok(())
            },
        )
        .unwrap();
    manager
        .images()
        .sync_keys(TableId::Disks, &["d-fork".to_string()]);
    manager.reconcile_disk("d-fork").await.unwrap();
    let d = manager.images().get_disk("d-fork").unwrap();
    assert_eq!(d.phase, DiskPhase::Failed, "{d:?}");
    assert!(
        d.conditions
            .iter()
            .any(|c| c.message.contains("only a hyperstor datastore")),
        "{:?}",
        d.conditions
    );
}

/// A fork's first launch (spec/33-agent-sandboxes.md §5.4): its mapping,
/// from its checkpoint (a real snapshot of a glidex VM) and its own
/// bindings, covers every device: the parent's volume onto its clone, the
/// parent's seed onto its own, the NIC onto its own tap and MAC; the fork
/// directory written from it names the parent nowhere. A VM that isn't a
/// fork has none.
#[tokio::test(flavor = "multi_thread")]
async fn a_forks_mapping_covers_its_checkpoints_devices() {
    use glidex_control_plane::images::qemu_img::DiskFormat;
    use glidex_control_plane::images::{Disk, DiskOrigin};
    use glidex_control_plane::models::{ForkOf, NicBinding, Vm, VmConfig};
    use glidex_control_plane::sandbox::checkpoint::{self, Checkpoint, CheckpointPhase};
    use glidex_control_plane::store::{Origin, TableId};
    const PARENT: &str = "0f0f0f0f-1111-4222-8333-444455556666";
    const PARENT_VOLUME: &str = "1111111111111111111111111111aaaa";
    let dir = TempDir::new().unwrap();
    let manager = common::with_db_path(dir.path().join("glidex.db")).unwrap();
    let db = manager.database();

    let mut c = Checkpoint::new(
        "c1".into(),
        PARENT.into(),
        "p".into(),
        manager.local_node_id(),
        1,
    );
    c.phase = CheckpointPhase::Ready;
    checkpoint::create(&db, &c).unwrap();
    let ck = checkpoint::dir_of(dir.path(), "c1");
    std::fs::create_dir_all(&ck).unwrap();
    std::fs::write(
        ck.join("config.json"),
        include_str!("../src/sandbox/testdata/config.json"),
    )
    .unwrap();
    std::fs::write(
        ck.join("state.json"),
        include_str!("../src/sandbox/testdata/state.json"),
    )
    .unwrap();
    std::fs::write(ck.join("memory-ranges"), b"memory").unwrap();

    let disk = Disk::new(
        "d-fork".into(),
        "labkit-fork-1-root".into(),
        "p".into(),
        DiskFormat::Raw,
        10 << 30,
        DiskOrigin::Fork {
            checkpoint: "c1".into(),
            disk: "d-parent".into(),
            volume: PARENT_VOLUME.into(),
            epoch: 1,
        },
    );
    db.write(
        Origin::Api,
        |tx| -> Result<(), glidex_control_plane::store::StoreError> {
            tx.open_table(TableId::Disks.definition())?
                .insert("d-fork", serde_json::to_vec(&disk).unwrap().as_slice())?;
            Ok(())
        },
    )
    .unwrap();
    manager
        .images()
        .sync_keys(TableId::Disks, &["d-fork".to_string()]);

    let mut config: VmConfig = serde_json::from_value(json!({
        "vcpu_count": 1, "mem_size_mib": 1024, "kernel_args": "", "rootfs_path": "",
        "root_disk": "d-fork",
    }))
    .unwrap();
    let mut vm = Vm::new("labkit-fork-1".into(), config.clone());
    let fork_seed = format!("/run/glidex-cp/vms/{}/cloudinit.img", vm.id);
    config.cloud_init_path = Some(fork_seed.clone());
    let tap = format!("gx{}-0", &vm.id[..8]);
    config.nic_bindings = vec![NicBinding {
        id: "net0".into(),
        mac: "02:5a:5a:5a:5a:01".into(),
        binding: glidex_ovs::vm_port::VmPortBinding::Tap {
            ifname: tap.clone(),
        },
        queue_pairs: 1,
        mtu: None,
    }];
    assert!(manager.fork_mapping(&vm, &config).is_err(), "not a fork");
    vm.spec.fork_of = Some(ForkOf {
        checkpoint: "c1".into(),
        vm: PARENT.into(),
        root: PARENT.into(),
        token_ttl: None,
    });
    vm.status.restore_pending = true;

    let (ck_dir, m) = manager.fork_mapping(&vm, &config).unwrap();
    assert_eq!(ck_dir, ck);
    assert_eq!(m.parent_vm, PARENT);
    assert_eq!(m.fork_vm, vm.id);
    assert_eq!(
        m.volumes.get(PARENT_VOLUME),
        Some(&glidex_control_plane::datastore::hyperstor::volume_id(
            &disk
        ))
    );
    assert_eq!(
        m.seed,
        Some((
            format!("/run/glidex-cp/vms/{PARENT}/cloudinit.img"),
            fork_seed
        ))
    );
    assert_eq!(m.nics["net0"].mac, [0x02, 0x5a, 0x5a, 0x5a, 0x5a, 0x01]);

    // Its post-fork hook's NICs (D27): the parent's MAC from the
    // checkpoint, its own from its status.
    vm.status.nics = vec![
        serde_json::from_value(json!({"network": "n", "nic_index": 0, "mac": "02:5A:5A:5A:5A:01"}))
            .unwrap(),
    ];
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(ck.join("config.json")).unwrap()).unwrap();
    let parent_mac = saved["net"][0]["mac"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase();
    assert_eq!(
        manager.fork_nic_macs(&vm).unwrap(),
        vec![(parent_mac, "02:5a:5a:5a:5a:01".to_string())]
    );
    vm.status.nics.clear();
    assert!(manager.fork_nic_macs(&vm).is_err(), "a NIC without status");

    let fork = dir.path().join("fork");
    glidex_control_plane::sandbox::fork_dir::write_fork_dir(&ck, &fork, &m).unwrap();
    let written = std::fs::read_to_string(fork.join("config.json")).unwrap();
    assert!(
        written.contains(&tap) && !written.contains(PARENT) && !written.contains(PARENT_VOLUME)
    );
}

/// Forks of a checkpoint (spec/33-agent-sandboxes.md §5.4, task 5d): each
/// is named under its family's root (D23), pinned to the checkpoint's node
/// (D15), with a clone of each of the checkpoint's disks (the root first)
/// that is its own; a fork's forks are the root's family too, and the
/// family's limit holds (D13). A checkpoint not ready, or whose VM's disks
/// changed since, is refused. Deleting a fork deletes its clones.
#[tokio::test(flavor = "multi_thread")]
async fn forks_are_named_under_their_root_and_own_their_clones() {
    use glidex_control_plane::controller::checkpoint::ForkError;
    use glidex_control_plane::images::qemu_img::DiskFormat;
    use glidex_control_plane::images::{Disk, DiskOrigin};
    use glidex_control_plane::models::{DiskSelection, VmConfig};
    use glidex_control_plane::sandbox::checkpoint::{
        self, Checkpoint, CheckpointDisk, CheckpointPhase,
    };
    use glidex_control_plane::store::{Origin, TableId};
    use glidex_control_plane::tenancy::QuotaMode;
    let dir = TempDir::new().unwrap();
    let manager = common::with_db_path(dir.path().join("glidex.db")).unwrap();
    let db = manager.database();
    let project = manager.default_project_id();
    let me = manager.local_node_id();
    for (id, gib) in [("d-root", 2u64), ("d-data", 1)] {
        let d = Disk::new(
            id.into(),
            id.into(),
            project.clone(),
            DiskFormat::Raw,
            gib << 30,
            DiskOrigin::Blank,
        );
        db.write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Disks.definition())?
                    .insert(id, serde_json::to_vec(&d).unwrap().as_slice())?;
                Ok(())
            },
        )
        .unwrap();
        manager
            .images()
            .sync_keys(TableId::Disks, &[id.to_string()]);
    }
    let config: VmConfig = serde_json::from_value(json!({
        "vcpu_count": 1, "mem_size_mib": 1024, "kernel_args": "console=ttyS0 root=/dev/vda1",
        "kernel_image_path": "/tmp/vmlinux", "rootfs_path": "",
    }))
    .unwrap();
    let (parent, _) = manager
        .create_vm_with_disks(
            "labkit".into(),
            config,
            DiskSelection {
                root_disk: Some("d-root".into()),
                data_disks: vec!["d-data".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let snap = |disk: &str, volume: &str| CheckpointDisk {
        disk: disk.into(),
        volume: volume.into(),
        epoch: 7,
    };
    let mut c = Checkpoint::new(
        "c1".into(),
        parent.id.clone(),
        project.clone(),
        me.clone(),
        1,
    );
    c.disks = vec![snap("d-root", "vol-root"), snap("d-data", "vol-data")];
    c.token_ttl = Some(600);
    checkpoint::create(&db, &c).unwrap();
    let refused = |r: Result<_, ForkError>| match r {
        Err(ForkError::Refused(why)) => why,
        Err(ForkError::Manager(e)) => panic!("{e}"),
        Ok(_) => panic!("made"),
    };
    let why = refused(manager.create_forks(&c, 1, QuotaMode::MayExceed, "t").await);
    assert!(why.contains("isn't ready"), "{why}");
    c.phase = CheckpointPhase::Ready;
    checkpoint::put_status(&db, &c).unwrap();

    let (forks, _) = manager
        .create_forks(&c, 2, QuotaMode::MayExceed, "t")
        .await
        .unwrap();
    let names: Vec<&str> = forks.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(names, ["labkit-fork-1", "labkit-fork-2"]);
    for f in &forks {
        let of = f.spec.fork_of.as_ref().unwrap();
        assert_eq!(
            (&*of.checkpoint, &*of.vm, &*of.root),
            ("c1", &*parent.id, &*parent.id)
        );
        assert_eq!(of.token_ttl, Some(600), "its checkpoint's (D30)");
        assert!(f.status.restore_pending);
        assert_eq!(
            f.status.placement.as_ref().map(|p| p.node.as_str()),
            Some(me.as_str())
        );
        let cfg = f.config();
        assert!(cfg.owns_root_disk);
        let disks: Vec<Disk> = cfg
            .root_disk
            .iter()
            .chain(&cfg.data_disks)
            .map(|id| manager.images().get_disk(id).unwrap())
            .collect();
        assert_eq!(disks.len(), 2);
        for (d, (origin, volume)) in disks
            .iter()
            .zip([("d-root", "vol-root"), ("d-data", "vol-data")])
        {
            assert_eq!(d.owner.as_deref(), Some(f.id.as_str()));
            assert_eq!(d.attached_to.as_deref(), Some(f.id.as_str()));
            assert_eq!(
                d.origin,
                DiskOrigin::Fork {
                    checkpoint: "c1".into(),
                    disk: origin.into(),
                    volume: volume.into(),
                    epoch: 7,
                }
            );
        }
        assert_eq!(disks[0].name, format!("{}-root", f.name));
        assert_eq!(disks[0].create.as_ref().unwrap().size_bytes, Some(2 << 30));
    }
    // The checkpoint knows its forks' clones, to purge them from
    // hyperstor's trash when it goes (D24).
    let recorded = checkpoint::find(&db, "c1").unwrap().unwrap().fork_disks;
    let made: Vec<String> = forks
        .iter()
        .flat_map(|f| {
            let cfg = f.config();
            cfg.root_disk
                .iter()
                .chain(&cfg.data_disks)
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(recorded, made);

    // A fork of a fork is named under the root, and counts in its family.
    let f1 = &forks[0];
    let f1c = f1.config();
    let mut c2 = Checkpoint::new("c2".into(), f1.id.clone(), project.clone(), me.clone(), 2);
    c2.phase = CheckpointPhase::Ready;
    // Longer than its parent's: the fork's forks keep the shorter (D30).
    c2.token_ttl = Some(1_200);
    c2.disks = vec![
        snap(f1c.root_disk.as_ref().unwrap(), "vol-f1-root"),
        snap(&f1c.data_disks[0], "vol-f1-data"),
    ];
    checkpoint::create(&db, &c2).unwrap();
    let (deeper, _) = manager
        .create_forks(&c2, 1, QuotaMode::MayExceed, "t")
        .await
        .unwrap();
    assert_eq!(deeper[0].name, "labkit-fork-3");
    assert_eq!(deeper[0].spec.fork_of.as_ref().unwrap().root, parent.id);
    assert_eq!(
        deeper[0].spec.fork_of.as_ref().unwrap().token_ttl,
        Some(600)
    );
    let why = refused(
        manager
            .create_forks(&c, 14, QuotaMode::MayExceed, "t")
            .await,
    );
    assert!(why.contains("has 3 forks"), "{why}");

    // The VM's disks are no longer the checkpoint's.
    let mut stale = c.clone();
    stale.id = "c3".into();
    stale.disks.pop();
    checkpoint::create(&db, &stale).unwrap();
    let why = refused(
        manager
            .create_forks(&stale, 1, QuotaMode::MayExceed, "t")
            .await,
    );
    assert!(why.contains("disks changed"), "{why}");

    assert_eq!(
        manager.forks_of("c1").await,
        ["labkit-fork-1", "labkit-fork-2"]
    );
    // A deleted fork takes its clones with it.
    let gone = &deeper[0];
    let clones: Vec<String> = gone
        .config()
        .root_disk
        .iter()
        .chain(&gone.config().data_disks)
        .cloned()
        .collect();
    manager.delete_vm(&gone.id).await.unwrap();
    let _ = manager.reconcile_vm(&gone.id).await;
    assert!(manager.get_vm(&gone.id).await.is_err());
    for id in &clones {
        assert!(manager.images().get_disk(id).is_err(), "{id} left behind");
    }
    assert!(manager.forks_of("c2").await.is_empty());
}

/// Purging a disk's storage from the trash is the project owner's, not an
/// editor's, who may still delete it into the trash (spec/24-storage.md
/// S46, S47).
#[tokio::test(flavor = "multi_thread")]
async fn purging_a_disk_is_for_the_projects_owner() {
    let h = harness();
    let admin = h.admin("ada");
    let s = h.session(&admin);
    let p = h
        .app
        .manager
        .projects()
        .create("p", String::new(), None)
        .unwrap()
        .id;
    let make = |name: &'static str| {
        let (h, s, p) = (&h, &s, &p);
        async move {
            let (st, v) = h.rest("POST", "/disks", Some(blank(name, p)), s).await;
            assert!(st.is_success(), "{st} {v}");
            v["disk"]["id"].as_str().unwrap().to_string()
        }
    };
    let (d1, d2) = (make("d1").await, make("d2").await);
    let (bob, carol) = (h.user("bob"), h.user("carol"));
    for (role, u) in [("role.editor", &bob), ("role.owner", &carol)] {
        h.app
            .auth
            .add_link(role, Ent::User(u.clone()), Ent::Project(p.clone()), "test")
            .unwrap();
    }

    let (st, v) = h
        .rest(
            "DELETE",
            &format!("/disks/{d1}?purge=true"),
            None,
            &h.token(&bob),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert!(
        h.app.manager.get_disk(&d1).await.is_ok(),
        "nothing recorded"
    );
    let (st, v) = h
        .rest("DELETE", &format!("/disks/{d1}"), None, &h.token(&bob))
        .await;
    assert!(st.is_success(), "an editor deletes it: {st} {v}");

    let (st, v) = h
        .rest(
            "DELETE",
            &format!("/disks/{d2}?purge=true"),
            None,
            &h.token(&carol),
        )
        .await;
    assert!(st.is_success(), "the owner purges it: {st} {v}");
    assert!(h.app.manager.get_disk(&d2).await.is_err());
}
