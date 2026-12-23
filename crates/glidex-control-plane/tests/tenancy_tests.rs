//! Tenants, operators and admission on one host (spec/19-tenancy.md T0,
//! §17): the tenant API on REST, the Connect protocol and gRPC; the
//! tenant, operator and directory boundaries; admission and caps; the
//! host-link boundary; and the migration of a pre-tenancy database.

mod common;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use buffa::Message;
use glidex_api::proto::glidex::tenancy::v1 as pb;
use glidex_control_plane::api::{self, App, AppState};
use glidex_control_plane::auth::{AuthService, store::TokenKind};
use glidex_control_plane::authz::Ent;
use glidex_control_plane::config::Config;
use glidex_control_plane::tenants::{ADMIN_TENANT, DEFAULT_TENANT};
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
    harness_with(|_| {})
}

fn harness_with(f: impl FnOnce(&mut Config)) -> H {
    let dir = TempDir::new().unwrap();
    // SAFETY: test-only; every test sets it the same way before reading it.
    unsafe { std::env::set_var("GLIDEX_RUN_DIR", dir.path().join("run")) };
    let manager = common::with_db_path(dir.path().join("t.db")).unwrap();
    let mut cfg = Config::default();
    cfg.authz.policy_files_dir = dir.path().join("policies");
    cfg.auth.allowed_origins = vec![ORIGIN.into()];
    f(&mut cfg);
    // The manager has the pools from the same file (main.rs configures it).
    manager.configure(&cfg);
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
        let req = Request::post(format!("/glidex.tenancy.v1.TenantService/{method}"))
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

/// The VM in a `{vm}` answer (`POST /vms`), in the proto3 JSON shape
/// (spec/18-grpc.md §9.1).
fn vm_of(v: &Value) -> &Value {
    assert!(v["vm"].is_object(), "not a VM answer: {v}");
    &v["vm"]
}

fn vm_body(name: &str, project: &str) -> Value {
    json!({
        "name": name, "project": project, "vcpu_count": 1, "mem_size_mib": 128,
        "kernel_image_path": "/tmp/vmlinux", "rootfs_path": "/tmp/rootfs.ext4",
    })
}

#[tokio::test]
async fn upgraded_host_has_its_directory_two_tenants_and_admissions() {
    let h = harness();
    let admin = h.admin("ada");
    let t = h.token(&admin);
    let (s, v) = h.rest("GET", "/tenants", None, &t).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let slugs: Vec<&str> = v["tenants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["slug"].as_str().unwrap())
        .collect();
    assert_eq!(slugs, ["admin", "default"]);
    let admin_t = &v["tenants"][0];
    assert_eq!(admin_t["owns_directory"], true);
    assert_eq!(admin_t["operator"], true);
    assert_eq!(admin_t["admission"]["status"], "ADMISSION_STATUS_ADMITTED");
    // The default project is in the default tenant.
    let p = h.app.manager.projects().resolve("default").unwrap();
    assert_eq!(p.tenant_id, DEFAULT_TENANT);
}

#[tokio::test]
async fn the_tenant_api_is_the_same_on_rest_connect_and_grpc() {
    let h = harness();
    let t = h.token(&h.admin("ada"));

    let (s, v) = h
        .rest(
            "POST",
            "/tenants",
            Some(json!({ "slug": "acme", "display_name": "Acme" })),
            &t,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let acme = v["tenant"]["id"].as_str().unwrap().to_string();

    let (s, v) = h
        .connect("CreateTenant", json!({ "slug": "lab" }), &t)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["tenant"]["slug"], "lab");

    let req = pb::CreateTenantRequest {
        slug: "uni".into(),
        operator: Some(true),
        ..Default::default()
    };
    let (status, msg) = h
        .grpc("/glidex.tenancy.v1.TenantService/CreateTenant", &req, &t)
        .await;
    assert_eq!(status, "0");
    let created = pb::CreateTenantResponse::decode_from_slice(&msg).unwrap();
    assert_eq!(created.tenant.as_option().unwrap().operator, Some(true));

    // One answer whichever way it is asked.
    let (_, rest) = h.rest("GET", &format!("/tenants/{acme}"), None, &t).await;
    let (_, conn) = h.connect("GetTenant", json!({ "id": "acme" }), &t).await;
    assert_eq!(rest, conn);

    // The same error code on each: a duplicate slug is a conflict.
    let (s, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "acme" })), &t)
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("conflict"))
    );
    let (s, v) = h
        .connect("CreateTenant", json!({ "slug": "acme" }), &t)
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::CONFLICT, Some("aborted"))
    );
    let (status, _) = h
        .grpc(
            "/glidex.tenancy.v1.TenantService/CreateTenant",
            &pb::CreateTenantRequest {
                slug: "acme".into(),
                ..Default::default()
            },
            &t,
        )
        .await;
    assert_eq!(status, "10", "ABORTED");
}

#[tokio::test]
async fn tenants_are_closed_to_each_other_and_to_non_owners() {
    let h = harness();
    let at = h.session(&h.admin("ada"));
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "acme" })), &at)
        .await;
    let acme = v["tenant"]["id"].as_str().unwrap().to_string();
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "lab" })), &at)
        .await;
    let lab = v["tenant"]["id"].as_str().unwrap().to_string();

    // acme's admin: projects in acme, nothing of lab, no tenants of its own making.
    let alice = h.user("alice");
    let (s, _) = h.rest("POST", &format!("/tenants/{acme}/bindings"), Some(json!({ "role": "role.tenant-admin", "principal": { "type": "User", "id": alice } })), &at).await;
    assert_eq!(s, StatusCode::CREATED);
    let a = h.token(&alice);
    let (s, v) = h
        .rest(
            "POST",
            "/projects",
            Some(json!({ "name": "web", "tenant": "acme" })),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["project"]["tenant_id"], acme.as_str());
    let (s, _) = h
        .rest(
            "POST",
            "/projects",
            Some(json!({ "name": "web", "tenant": "lab" })),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "base.tenant-boundary");
    let (s, _) = h.rest("GET", &format!("/tenants/{lab}"), None, &a).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "another tenant is invisible");
    let (s, _) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "mine" })), &a)
        .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "only the directory's owner creates tenants"
    );
    // Her list shows acme only.
    let (_, v) = h.rest("GET", "/tenants", None, &a).await;
    assert_eq!(v["tenants"].as_array().unwrap().len(), 1, "{v}");
    // Project names are per tenant (D24). The directory's admin works in a
    // tenant through a delegated binding (D15), visible to that tenant.
    let ada = h
        .app
        .auth
        .store
        .user_for_identity("pam", "ada", "ada", None, false)
        .unwrap()
        .unwrap()
        .id;
    let (s, _) = h
        .rest(
            "POST",
            &format!("/tenants/{lab}/bindings"),
            Some(
                json!({ "role": "role.tenant-admin", "principal": { "type": "User", "id": ada } }),
            ),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, v) = h
        .rest(
            "POST",
            "/projects",
            Some(json!({ "name": "web", "tenant": "lab" })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    // Deleting is a step-up action: an old login (a personal token) can't.
    let tok = h.token(&ada);
    let (s, v) = h
        .rest("DELETE", &format!("/tenants/{acme}"), None, &tok)
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("reauth_required"))
    );
    // A tenant with projects can't be deleted.
    let (s, v) = h
        .rest("DELETE", &format!("/tenants/{acme}"), None, &at)
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("tenant_in_use"))
    );
}

#[tokio::test]
async fn host_roles_need_the_operator_and_reach_only_its_cluster() {
    let h = harness();
    let at = h.session(&h.admin("ada"));
    // A host role written straight into the store, for someone who isn't
    // a member of the operator tenant: it hands out nothing.
    let mallory = h.user("mallory");
    h.app
        .auth
        .add_link(
            "role.auditor",
            Ent::User(mallory.clone()),
            Ent::Cluster,
            "test",
        )
        .unwrap();
    let m = h.token(&mallory);
    let (s, _) = h.rest("GET", "/admissions", None, &m).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "base.host-operator");
    // The API refuses to give a host role to a non-member.
    let bob = h.user("bob");
    let (s, v) = h
        .rest(
            "POST",
            "/system/bindings",
            Some(json!({ "role": "role.auditor", "principal": { "type": "User", "id": bob } })),
            &at,
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("not_operator_member")
        ),
        "{v}"
    );
    let (s, _) = h
        .rest(
            "POST",
            &format!("/tenants/{ADMIN_TENANT}/members"),
            Some(json!({ "principal": { "type": "User", "id": bob } })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _) = h
        .rest(
            "POST",
            "/system/bindings",
            Some(json!({ "role": "role.auditor", "principal": { "type": "User", "id": bob } })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _) = h.rest("GET", "/admissions", None, &h.token(&bob)).await;
    assert_eq!(s, StatusCode::OK);
}

/// spec/19-tenancy.md D101: directory roles are given, listed and removed
/// on the directory, by and to its owner tenant's people only, and the
/// directory keeps an administrator.
#[tokio::test]
async fn directory_roles_are_given_and_kept_by_the_directorys_owners() {
    use glidex_control_plane::auth::store::Identity;
    let h = harness();
    let ada = h.admin("ada");
    let at = h.session(&ada);
    let mine = |v: &Value, role: &str, id: &str| -> Option<String> {
        v["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["role"] == role && b["principal"]["id"] == id)
            .map(|b| b["id"].as_str().unwrap().to_string())
    };
    let (s, v) = h
        .rest("GET", "/directories/local/bindings", None, &at)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ada_link = mine(&v, "role.directory-admin", &ada).expect("the bootstrap's link");

    // Only directory roles, only to the owner tenant's members (D7).
    let bob = h.user("bob");
    let bind = |role: &str, p: Value| json!({ "role": role, "principal": p });
    let (s, v) = h
        .rest(
            "POST",
            "/directories/local/bindings",
            Some(bind(
                "role.tenant-admin",
                json!({ "type": "User", "id": bob }),
            )),
            &at,
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid"))
    );
    let (s, v) = h
        .rest(
            "POST",
            "/directories/local/bindings",
            Some(bind(
                "role.directory-auditor",
                json!({ "type": "User", "id": bob }),
            )),
            &at,
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("not_owner_member")),
        "{v}"
    );
    let (s, _) = h
        .rest(
            "POST",
            &format!("/tenants/{ADMIN_TENANT}/members"),
            Some(json!({ "principal": { "type": "User", "id": bob } })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    // Writes need a recent login: a personal token is refused.
    let (s, v) = h
        .rest(
            "POST",
            "/directories/local/bindings",
            Some(bind(
                "role.directory-auditor",
                json!({ "type": "User", "id": bob }),
            )),
            &h.token(&ada),
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("reauth_required"))
    );
    // By verified email (D83).
    h.app
        .auth
        .store
        .put_identity(&Identity {
            provider: "oidc:https://idp.example.org".into(),
            subject: "bob".into(),
            user_id: bob.clone(),
            email: Some("bob@example.org".into()),
            email_verified: true,
            created_at: 0,
        })
        .unwrap();
    let (s, v) = h
        .rest(
            "POST",
            "/directories/local/bindings",
            Some(bind(
                "role.directory-auditor",
                json!({ "type": "User", "email": "bob@example.org" }),
            )),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["binding"]["principal"]["id"], bob.as_str());

    // An auditor reads the roles and changes none.
    let b = h.token(&bob);
    let (s, v) = h.rest("GET", "/directories/local/bindings", None, &b).await;
    assert_eq!(s, StatusCode::OK);
    assert!(mine(&v, "role.directory-auditor", &bob).is_some(), "{v}");
    let (s, _) = h
        .rest(
            "DELETE",
            &format!("/directories/local/bindings/{ada_link}"),
            None,
            &h.session(&bob),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // A tenant's admin outside the owner tenant sees nothing of them.
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "acme" })), &at)
        .await;
    let acme = v["tenant"]["id"].as_str().unwrap().to_string();
    let alice = h.user("alice");
    h.rest(
        "POST",
        &format!("/tenants/{acme}/bindings"),
        Some(bind(
            "role.tenant-admin",
            json!({ "type": "User", "id": alice }),
        )),
        &at,
    )
    .await;
    let (s, _) = h
        .rest("GET", "/directories/local/bindings", None, &h.token(&alice))
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "base.directory-owner");
    let (s, _) = h
        .rest("GET", "/directories/nowhere/bindings", None, &at)
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // The last directory-admin stays; with a second one (a team), it goes.
    let (s, v) = h
        .rest(
            "DELETE",
            &format!("/directories/local/bindings/{ada_link}"),
            None,
            &at,
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("last_admin")),
        "{v}"
    );
    let (_, v) = h
        .rest("POST", "/teams", Some(json!({ "name": "owners" })), &at)
        .await;
    let owners = v["team"]["id"].as_str().unwrap().to_string();
    let (s, _) = h
        .rest(
            "POST",
            &format!("/tenants/{ADMIN_TENANT}/members"),
            Some(json!({ "principal": { "type": "Team", "id": owners } })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, v) = h
        .rest(
            "POST",
            "/directories/local/bindings",
            Some(bind(
                "role.directory-admin",
                json!({ "type": "Team", "id": owners }),
            )),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, _) = h
        .rest(
            "DELETE",
            &format!("/directories/local/bindings/{ada_link}"),
            None,
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, v) = h.rest("GET", "/directories/local/bindings", None, &b).await;
    assert!(mine(&v, "role.directory-admin", &ada).is_none(), "{v}");
    assert!(mine(&v, "role.directory-admin", &owners).is_some(), "{v}");
}

/// spec/14-clustering.md §12.2: a host role can be given on one node's host.
#[tokio::test]
async fn a_host_role_on_one_node_covers_that_node_only() {
    use glidex_control_plane::node::{Node, NodeStore};
    let h = harness();
    let at = h.session(&h.admin("ada"));
    let nodes = NodeStore::new(h.app.manager.database());
    let spec =
        |name: &str| serde_json::from_value(json!({ "name": name, "role": "agent" })).unwrap();
    nodes.put(&Node::new("n2-id", spec("n2"))).unwrap();
    let mut gone = Node::new("n3-id", spec("n3"));
    gone.status.phase = glidex_control_plane::node::NodePhase::Removed;
    nodes.put(&gone).unwrap();
    let bob = h.user("bob");
    let (s, _) = h
        .rest(
            "POST",
            &format!("/tenants/{ADMIN_TENANT}/members"),
            Some(json!({ "principal": { "type": "User", "id": bob } })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let grant = |role: &str, node: &str| json!({ "role": role, "principal": { "type": "User", "id": bob }, "node": node });
    // Cluster-wide roles aren't given on a host.
    for role in ["role.system-admin", "role.image-admin"] {
        let (s, v) = h
            .rest("POST", "/system/bindings", Some(grant(role, "n2")), &at)
            .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{role}: {v}");
    }
    // A node is named by id or name; it has to be there.
    let (s, v) = h
        .rest(
            "POST",
            "/system/bindings",
            Some(grant("role.auditor", "nope")),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let (s, v) = h
        .rest(
            "POST",
            "/system/bindings",
            Some(grant("role.auditor", "n3")),
            &at,
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("node_departed")),
        "{v}"
    );
    let (s, v) = h
        .rest(
            "POST",
            "/system/bindings",
            Some(grant("role.auditor", "n2")),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(
        v["binding"]["resource"],
        json!({ "type": "Host", "id": "n2-id" })
    );
    let link = v["binding"]["id"].as_str().unwrap().to_string();

    // Bob reads n2, not the cluster's node list nor this host.
    let bt = h.token(&bob);
    let (s, v) = h.rest("GET", "/nodes/n2", None, &bt).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, _) = h.rest("GET", "/nodes", None, &bt).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let local = glidex_control_plane::authz::node_id();
    let (s, _) = h.rest("GET", &format!("/nodes/{local}"), None, &bt).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Listed with every system binding, and by node.
    let (_, v) = h.rest("GET", "/system/bindings", None, &at).await;
    assert!(
        v["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["id"] == link),
        "{v}"
    );
    let (_, v) = h.rest("GET", "/system/bindings?node=n2", None, &at).await;
    let ids: Vec<&str> = v["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [link.as_str()]);
    let (_, v) = h
        .rest("GET", &format!("/system/bindings?node={local}"), None, &at)
        .await;
    assert!(v.get("bindings").is_none(), "{v}");

    let (s, _) = h
        .rest("DELETE", &format!("/system/bindings/{link}"), None, &at)
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = h.rest("GET", "/nodes/n2", None, &bt).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn allocation_needs_an_admission_and_the_tenant_cap_binds() {
    let h = harness();
    let at = h.session(&h.admin("ada"));
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "acme" })), &at)
        .await;
    let acme = v["tenant"]["id"].as_str().unwrap().to_string();
    let owner = h.user("olivia");
    h.app
        .auth
        .add_link(
            "grant.host-paths",
            Ent::User(owner.clone()),
            Ent::Cluster,
            "test",
        )
        .unwrap();
    let o = h.token(&owner);
    let ada = h
        .app
        .auth
        .store
        .user_for_identity("pam", "ada", "ada", None, false)
        .unwrap()
        .unwrap()
        .id;
    let (s, _) = h
        .rest(
            "POST",
            &format!("/tenants/{acme}/bindings"),
            Some(
                json!({ "role": "role.tenant-admin", "principal": { "type": "User", "id": ada } }),
            ),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    for name in ["p1", "p2"] {
        let (s, v) = h
            .rest(
                "POST",
                "/projects",
                Some(json!({ "name": name, "tenant": acme, "owners": [owner] })),
                &at,
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
    }
    let p1 = h
        .app
        .manager
        .projects()
        .list()
        .unwrap()
        .into_iter()
        .find(|p| p.name == "p1")
        .unwrap()
        .id;
    let p2 = h
        .app
        .manager
        .projects()
        .list()
        .unwrap()
        .into_iter()
        .find(|p| p.name == "p2")
        .unwrap()
        .id;

    // Not admitted yet.
    let (s, v) = h.rest("POST", "/vms", Some(vm_body("v1", &p1)), &o).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_admitted")),
        "{v}"
    );

    // Admitted with a cap of one VM for the whole tenant.
    let (s, v) = h
        .rest(
            "PUT",
            "/admissions/acme",
            Some(json!({ "cap": { "vms": 1 } })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = h.rest("POST", "/vms", Some(vm_body("v1", &p1)), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let vm = vm_of(&v)["id"].as_str().unwrap().to_string();
    let (s, v) = h.rest("POST", "/vms", Some(vm_body("v2", &p2)), &o).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("tenant_quota_exceeded")),
        "the cap counts p1 too: {v}"
    );

    // Suspended admission: no starts.
    let (s, _) = h
        .rest(
            "PUT",
            "/admissions/acme",
            Some(json!({ "suspended": true })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = h.rest("POST", &format!("/vms/{vm}/start"), None, &o).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_admitted")),
        "{v}"
    );

    // A suspended tenant's members can't act at all.
    let (s, _) = h
        .rest(
            "PUT",
            "/admissions/acme",
            Some(json!({ "suspended": false })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = h
        .rest("POST", &format!("/tenants/{acme}/suspend"), None, &at)
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = h.rest("GET", &format!("/vms/{vm}"), None, &o).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "base.tenant-suspended");
}

#[tokio::test]
async fn tenant_pools_split_a_granted_cluster_pool_among_projects() {
    use glidex_control_plane::config::{PciGrant, PciPool, PoolMatch};
    use glidex_control_plane::topology::{SummaryDevice, TopologySummary};
    let h = harness_with(|c| {
        c.pci.pools = vec![PciPool {
            name: "a100".into(),
            class: Some("gpu".into()),
            matches: PoolMatch {
                vendor_id: Some("0x10de".into()),
                ..Default::default()
            },
            nodes: vec![],
            prepare: false,
            per_device: None,
            bar_mib: None,
            power_save: true,
            switch_p2p: false,
        }];
        c.pci.allow = vec![PciGrant {
            bdf: None,
            pool: Some("a100".into()),
            projects: vec![],
            tenants: vec!["acme".into()],
            node: None,
        }];
    });
    h.app.manager.report_self().unwrap();
    let nodes = h.app.manager.nodes();
    let mut n = nodes.get("local").unwrap().unwrap();
    let gpu = |a: &str| SummaryDevice {
        address: a.into(),
        vendor_id: "0x10de".into(),
        device_id: "0x20b0".into(),
        class_id: "0x030200".into(),
        ready: true,
        ..Default::default()
    };
    n.status.topology = Some(TopologySummary {
        devices: vec![gpu("0000:87:00.0"), gpu("0000:90:00.0")],
        ..n.status.topology.clone().unwrap_or_default()
    });
    nodes.put(&n).unwrap();

    let at = h.session(&h.admin("ada"));
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "acme" })), &at)
        .await;
    let acme = v["tenant"]["id"].as_str().unwrap().to_string();
    let (s, _) = h
        .rest("PUT", "/admissions/acme", Some(json!({})), &at)
        .await;
    assert_eq!(s, StatusCode::OK);
    let (owner, tom) = (h.user("olivia"), h.user("tom"));
    h.app
        .auth
        .add_link(
            "grant.host-paths",
            Ent::User(owner.clone()),
            Ent::Cluster,
            "test",
        )
        .unwrap();
    let (s, _) = h
        .rest(
            "POST",
            &format!("/tenants/{acme}/bindings"),
            Some(
                json!({ "role": "role.tenant-admin", "principal": { "type": "User", "id": tom } }),
            ),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let (o, t) = (h.token(&owner), h.token(&tom));
    let mut ids = std::collections::HashMap::new();
    for name in ["p1", "p2", "p3"] {
        let (s, v) = h
            .rest(
                "POST",
                "/projects",
                Some(json!({ "name": name, "tenant": acme, "owners": [owner] })),
                &t,
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        ids.insert(name, v["project"]["id"].as_str().unwrap().to_string());
    }
    let path = format!("/tenants/{acme}/device-pools");

    // The tenant admin splits its share; bad pools are refused.
    let pool = |name: &str, from: &str| json!({ "pools": [{ "name": name, "from": from, "max": 1, "projects": ["p1", "p2"] }] });
    for (body, why) in [
        (pool("a100", "a100"), "a cluster pool's name"),
        (pool("team-gpus", "nope"), "no such cluster pool"),
        (pool("Team", "a100"), "the name's form"),
    ] {
        let (s, v) = h.rest("PUT", &path, Some(body), &t).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{why}: {v}");
    }
    let (s, _) = h
        .rest("PUT", &path, Some(pool("team-gpus", "a100")), &o)
        .await;
    assert!(
        s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND,
        "{s}"
    );
    let (s, v) = h
        .rest("PUT", &path, Some(pool("team-gpus", "a100")), &t)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let tp = &v["pools"][0];
    assert_eq!(
        (tp["max"].as_u64(), tp["free"].as_u64()),
        (Some(1), Some(2)),
        "{v}"
    );
    assert_eq!(tp["projects"], json!([ids["p1"], ids["p2"]]), "{v}");

    // p1's members see it, with what they may still take.
    let (s, v) = h
        .rest(
            "GET",
            &format!("/pci-pools?project={}", ids["p1"]),
            None,
            &o,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let mine = v["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "team-gpus")
        .unwrap_or_else(|| panic!("{v}"));
    assert_eq!(
        (mine["from"].as_str(), mine["free"].as_u64()),
        (Some("a100"), Some(1))
    );

    let with = |name: &str, project: &str| {
        let mut b = vm_body(name, project);
        b["devices"] = json!([{ "pool": "team-gpus" }]);
        b
    };
    let (s, v) = h
        .rest("POST", "/vms", Some(with("v1", &ids["p1"])), &o)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let d = &vm_of(&v)["devices"][0];
    assert_eq!(
        (d["pool"].as_str(), d["tenant_pool"].as_str()),
        (Some("a100"), Some("team-gpus")),
        "{v}"
    );
    assert!(vm_of(&v)["pool_devices"][0]["address"].is_string(), "{v}");
    // The tenant pool's max is shared by its projects.
    let (s, v) = h
        .rest("POST", "/vms", Some(with("v2", &ids["p2"])), &o)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"], "tenant_quota_exceeded", "{v}");
    assert_eq!(
        v["details"]["quota"][0]["resource"], "tenant_pool.team-gpus",
        "{v}"
    );
    // p3 isn't one of its projects.
    let (s, v) = h
        .rest("POST", "/vms", Some(with("v3", &ids["p3"])), &o)
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("forbidden")),
        "{v}"
    );

    let (s, v) = h.rest("GET", &path, None, &t).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["pools"][0]["used"], 1, "{v}");
}

/// spec/22-host-topology.md H25: once a tenant has tenant pools on a
/// cluster pool, its tenant grant lets its projects use the cluster pool
/// only through them; a grant to the project and a host role still allow
/// it directly, and `gpus` picks the tenant pool.
#[tokio::test]
async fn tenant_pools_are_the_tenants_only_way_to_its_granted_pool() {
    use glidex_control_plane::config::{PciGrant, PciPool, PoolMatch};
    use glidex_control_plane::topology::{SummaryDevice, TopologySummary};
    let h = harness_with(|c| {
        c.pci.pools = vec![PciPool {
            name: "a100".into(),
            class: Some("gpu".into()),
            matches: PoolMatch {
                vendor_id: Some("0x10de".into()),
                ..Default::default()
            },
            nodes: vec![],
            prepare: false,
            per_device: None,
            bar_mib: None,
            power_save: true,
            switch_p2p: false,
        }];
        let grant = |projects: Vec<String>, tenants: Vec<String>| PciGrant {
            bdf: None,
            pool: Some("a100".into()),
            projects,
            tenants,
            node: None,
        };
        c.pci.allow = vec![
            grant(vec![], vec!["acme".into()]),
            grant(vec!["p2".into()], vec![]),
        ];
    });
    h.app.manager.report_self().unwrap();
    let nodes = h.app.manager.nodes();
    let mut n = nodes.get("local").unwrap().unwrap();
    let mut topo = n.status.topology.clone().unwrap_or_default();
    // This host's first NUMA node, for the fake GPUs (`gpus` aligns).
    let k = topo.numa_nodes.first().map(|x| x.id).unwrap_or(0);
    let addresses = [
        "0000:87:00.0",
        "0000:88:00.0",
        "0000:89:00.0",
        "0000:90:00.0",
    ];
    topo.devices = addresses
        .iter()
        .map(|a| SummaryDevice {
            address: a.to_string(),
            vendor_id: "0x10de".into(),
            device_id: "0x20b0".into(),
            class_id: "0x030200".into(),
            numa_node: Some(k),
            ready: true,
            ..Default::default()
        })
        .collect();
    for a in addresses {
        topo.device_numa.insert(a.into(), k);
    }
    n.status.topology = Some(TopologySummary { ..topo });
    nodes.put(&n).unwrap();

    let ada = h.admin("ada");
    let at = h.session(&ada);
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "acme" })), &at)
        .await;
    let acme = v["tenant"]["id"].as_str().unwrap().to_string();
    let (s, _) = h
        .rest("PUT", "/admissions/acme", Some(json!({})), &at)
        .await;
    assert_eq!(s, StatusCode::OK);
    let (owner, tom) = (h.user("olivia"), h.user("tom"));
    h.app
        .auth
        .add_link(
            "grant.host-paths",
            Ent::User(owner.clone()),
            Ent::Cluster,
            "test",
        )
        .unwrap();
    let (s, _) = h
        .rest(
            "POST",
            &format!("/tenants/{acme}/bindings"),
            Some(
                json!({ "role": "role.tenant-admin", "principal": { "type": "User", "id": tom } }),
            ),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let (o, t) = (h.token(&owner), h.token(&tom));
    let mut ids = std::collections::HashMap::new();
    for name in ["p1", "p2", "p3"] {
        let (s, v) = h
            .rest(
                "POST",
                "/projects",
                Some(json!({ "name": name, "tenant": acme, "owners": [owner] })),
                &t,
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        ids.insert(name, v["project"]["id"].as_str().unwrap().to_string());
    }
    let direct = |name: &str, project: &str| {
        let mut b = vm_body(name, project);
        b["devices"] = json!([{ "pool": "a100" }]);
        b
    };
    let pools_of = |v: &Value| -> Vec<String> {
        v["pools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap().to_string())
            .collect()
    };

    // Before the tenant splits it, its grant reaches every project.
    let (s, v) = h
        .rest("POST", "/vms", Some(direct("before", &ids["p1"])), &o)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    let (s, v) = h
        .rest(
            "PUT",
            &format!("/tenants/{acme}/device-pools"),
            Some(json!({ "pools": [{ "name": "team-gpus", "from": "a100", "max": 2, "projects": ["p1", "p2"] }] })),
            &t,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // Now only through the tenant pool.
    let (s, v) = h
        .rest("POST", "/vms", Some(direct("after", &ids["p1"])), &o)
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("forbidden")),
        "{v}"
    );
    assert!(v.to_string().contains("team-gpus"), "{v}");
    let (s, v) = h
        .rest(
            "GET",
            &format!("/pci-pools?project={}", ids["p1"]),
            None,
            &o,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(pools_of(&v), ["team-gpus"], "{v}");
    // `gpus` without a pool picks the tenant pool.
    let mut b = vm_body("gpu", &ids["p1"]);
    b["gpus"] = json!({ "count": 1 });
    let (s, v) = h.rest("POST", "/vms", Some(b), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let d = &vm_of(&v)["devices"][0];
    assert_eq!(
        (d["pool"].as_str(), d["tenant_pool"].as_str()),
        (Some("a100"), Some("team-gpus")),
        "{v}"
    );

    // A grant to the project itself still allows it directly.
    let (s, v) = h
        .rest("POST", "/vms", Some(direct("granted", &ids["p2"])), &o)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (_, v) = h
        .rest(
            "GET",
            &format!("/pci-pools?project={}", ids["p2"]),
            None,
            &o,
        )
        .await;
    assert!(pools_of(&v).contains(&"a100".to_string()), "{v}");
    // So does a host role with usePciPool (host.devices).
    let (s, v) = h
        .rest("POST", "/vms", Some(direct("admin", &ids["p3"])), &at)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
}

/// D24: a project of another tenant answers as a missing one does, by id
/// or by name, on every request that names a project (and before a
/// `gpus` request looks at its pools); a name means the caller's own
/// project of that name.
#[tokio::test]
async fn a_project_of_another_tenant_answers_like_a_missing_one() {
    use glidex_control_plane::config::{PciGrant, PciPool, PoolMatch};
    let h = harness_with(|c| {
        c.pci.pools = vec![PciPool {
            name: "a100".into(),
            class: Some("gpu".into()),
            matches: PoolMatch {
                vendor_id: Some("0x10de".into()),
                ..Default::default()
            },
            nodes: vec![],
            prepare: false,
            per_device: None,
            bar_mib: None,
            power_save: true,
            switch_p2p: false,
        }];
        c.pci.allow = vec![PciGrant {
            bdf: None,
            pool: Some("a100".into()),
            projects: vec![],
            tenants: vec!["lab".into()],
            node: None,
        }];
    });
    let at = h.session(&h.admin("ada"));
    let mut tenants = std::collections::HashMap::new();
    for slug in ["acme", "lab"] {
        let (_, v) = h
            .rest("POST", "/tenants", Some(json!({ "slug": slug })), &at)
            .await;
        tenants.insert(slug, v["tenant"]["id"].as_str().unwrap().to_string());
    }
    let (alice, bob) = (h.user("alice"), h.user("bob"));
    for (slug, who) in [("acme", &alice), ("lab", &bob)] {
        let (s, _) = h
            .rest(
                "POST",
                &format!("/tenants/{}/bindings", tenants[slug]),
                Some(json!({ "role": "role.tenant-admin", "principal": { "type": "User", "id": who } })),
                &at,
            )
            .await;
        assert_eq!(s, StatusCode::CREATED);
    }
    let (a, b) = (h.token(&alice), h.token(&bob));
    let mut ids = Vec::new();
    for (tok, name, tenant) in [
        (&a, "web", "acme"),
        (&b, "web", "lab"),
        (&b, "secret", "lab"),
    ] {
        let (s, v) = h
            .rest(
                "POST",
                "/projects",
                Some(json!({ "name": name, "tenant": tenant })),
                tok,
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        ids.push(v["project"]["id"].as_str().unwrap().to_string());
    }
    let (web, lab_web, secret) = (&ids[0], &ids[1], &ids[2]);

    // Each request, for a key: the other tenant's project (by id and by
    // name) answers exactly as a project that doesn't exist.
    type Req = Box<dyn Fn(&str) -> (String, Option<Value>)>;
    let requests: Vec<(&str, Req)> = vec![
        (
            "list VMs",
            Box::new(|k| (format!("/vms?project={k}"), None)),
        ),
        (
            "list disks",
            Box::new(|k| (format!("/disks?project={k}"), None)),
        ),
        (
            "pools",
            Box::new(|k| (format!("/pci-pools?project={k}"), None)),
        ),
        ("read", Box::new(|k| (format!("/projects/{k}"), None))),
        (
            "create VM",
            Box::new(|k| ("/vms".into(), Some(vm_body("v", k)))),
        ),
        (
            "create a GPU VM",
            Box::new(|k| {
                let mut b = vm_body("v", k);
                b["gpus"] = json!({ "count": 1 });
                ("/vms".into(), Some(b))
            }),
        ),
        (
            "create a GPU VM from a pool",
            Box::new(|k| {
                let mut b = vm_body("v", k);
                b["gpus"] = json!({ "count": 1, "pool": "a100" });
                ("/vms".into(), Some(b))
            }),
        ),
        (
            "preview a GPU VM",
            Box::new(|k| {
                (
                    "/scheduler/preview".into(),
                    Some(
                        json!({ "project": k, "vcpu_count": 1, "mem_size_mib": 128, "gpus": { "count": 1 } }),
                    ),
                )
            }),
        ),
    ];
    let missing = "00000000-0000-0000-0000-000000000000";
    for (what, req) in &requests {
        let method = |b: &Option<Value>| if b.is_some() { "POST" } else { "GET" };
        let (path, body) = req(missing);
        let (s, gone) = h.rest(method(&body), &path, body, &a).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{what}: {gone}");
        let gone = gone.to_string().replace(missing, "KEY");
        for key in [secret.as_str(), "secret"] {
            let (path, body) = req(key);
            let (s, v) = h.rest(method(&body), &path, body, &a).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{what} {key}: {v}");
            assert_eq!(v.to_string().replace(key, "KEY"), gone, "{what} {key}");
        }
        // Its own tenant still sees it.
        let (path, body) = req(secret);
        let (s, v) = h.rest(method(&body), &path, body, &b).await;
        assert_ne!(s, StatusCode::NOT_FOUND, "{what}, bob: {v}");
    }

    // A name means the caller's own project of that name.
    for (tok, id) in [(&a, web), (&b, lab_web)] {
        let (s, v) = h.rest("GET", "/projects/web", None, tok).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["project"]["id"], id.as_str(), "{v}");
    }
    // Who sees both names one by its id.
    let (s, v) = h.rest("GET", "/vms?project=web", None, &at).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("ambiguous")),
        "{v}"
    );
    let (s, v) = h
        .rest("GET", &format!("/vms?project={web}"), None, &at)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn a_device_grant_names_one_project() {
    use glidex_control_plane::config::{PciGrant, PciPool, PoolMatch};
    let a100 = PciPool {
        name: "a100".into(),
        class: Some("gpu".into()),
        matches: PoolMatch {
            vendor_id: Some("0x10de".into()),
            ..Default::default()
        },
        nodes: vec![],
        prepare: false,
        per_device: None,
        bar_mib: None,
        power_save: true,
        switch_p2p: false,
    };
    let h = harness_with(|c| {
        c.pci.pools = vec![a100];
        c.pci.allow = vec![PciGrant {
            bdf: None,
            pool: Some("a100".into()),
            projects: vec!["web".into()],
            tenants: vec![],
            node: None,
        }];
    });
    let ada = h.admin("ada");
    let at = h.session(&ada);
    let mut tenants = std::collections::HashMap::new();
    for slug in ["acme", "lab"] {
        let (_, v) = h
            .rest("POST", "/tenants", Some(json!({ "slug": slug })), &at)
            .await;
        let id = v["tenant"]["id"].as_str().unwrap().to_string();
        let (s, _) = h
            .rest(
                "POST",
                &format!("/tenants/{id}/bindings"),
                Some(json!({ "role": "role.tenant-admin", "principal": { "type": "User", "id": ada } })),
                &at,
            )
            .await;
        assert_eq!(s, StatusCode::CREATED);
        tenants.insert(slug, id);
    }
    let (alice, bob) = (h.user("alice"), h.user("bob"));
    let (a, b) = (h.token(&alice), h.token(&bob));
    let create = |name: &str, tenant: &str| {
        let body = json!({ "name": name, "tenant": tenant, "owners": [alice] });
        let at = at.clone();
        let h = &h;
        async move { h.rest("POST", "/projects", Some(body), &at).await }
    };
    let (s, v) = create("web", "acme").await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let web = v["project"]["id"].as_str().unwrap().to_string();
    // Asked as the project's owner: an administrator may use any pool.
    let granted = |project: String, tok: &String| {
        let tok = tok.clone();
        let h = &h;
        async move {
            let (s, v) = h
                .rest("GET", &format!("/pci-pools?project={project}"), None, &tok)
                .await;
            assert_eq!(s, StatusCode::OK, "{v}");
            // An empty list is left out of the answer.
            v["pools"]
                .as_array()
                .is_some_and(|p| p.iter().any(|p| p["name"] == "a100"))
        }
    };
    // A bare name that one project has names it.
    assert!(granted(web.clone(), &a).await);
    assert_eq!(h.app.manager.check_pci_grant_names(), Ok(()));

    // Another project of that name would make the grant name two.
    let (s, v) = create("web", "lab").await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("name_in_device_grant")),
        "{v}"
    );

    // One made anyway (by an older build) leaves the name naming none,
    // and a server refuses to start on that file.
    let lab_web = h
        .app
        .manager
        .projects()
        .create_in(&tenants["lab"], "web", String::new(), None)
        .unwrap()
        .id;
    h.app
        .auth
        .add_link(
            "role.owner",
            Ent::User(bob.clone()),
            Ent::Project(lab_web.clone()),
            "test",
        )
        .unwrap();
    assert!(!granted(web.clone(), &a).await);
    assert!(!granted(lab_web.clone(), &b).await);
    let e = h.app.manager.check_pci_grant_names().unwrap_err();
    assert!(e.contains("web (2 projects)"), "{e}");

    // The cluster's setting takes `<tenant>/<project>`, not the bare name.
    let pool = json!({ "name": "a100", "class": "gpu", "match": { "vendor_id": "0x10de" } });
    let put = |projects: Value| {
        let body = json!({ "pools": [pool], "allow": [{ "pool": "a100", "projects": projects }] });
        let at = at.clone();
        let h = &h;
        async move {
            h.rest("PUT", "/cluster/settings/pci", Some(body), &at)
                .await
        }
    };
    let (s, v) = put(json!(["web"])).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("web (2 projects)"),
        "{v}"
    );
    let (s, v) = put(json!(["lab/web"])).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(granted(lab_web.clone(), &b).await);
    assert!(!granted(web.clone(), &a).await);
    let (s, v) = put(json!([format!("{}/web", tenants["acme"])])).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(granted(web, &a).await);
    assert!(!granted(lab_web, &b).await);
}

/// H27 (spec/22-host-topology.md): a device grant's tenant slug is the
/// `local` directory's, whoever asks; another directory's tenant of the
/// same slug is named by id.
#[tokio::test]
async fn a_device_grant_slug_is_the_local_directorys() {
    use glidex_control_plane::config::{PciGrant, PciPool, PoolMatch};
    let pool = |name: &str, vendor: &str| PciPool {
        name: name.into(),
        class: Some("gpu".into()),
        matches: PoolMatch {
            vendor_id: Some(vendor.into()),
            ..Default::default()
        },
        nodes: vec![],
        prepare: false,
        per_device: None,
        bar_mib: None,
        power_save: true,
        switch_p2p: false,
    };
    let grant = |pool: &str, projects: &[&str], tenants: &[&str]| PciGrant {
        bdf: None,
        pool: Some(pool.into()),
        projects: projects.iter().map(|p| p.to_string()).collect(),
        tenants: tenants.iter().map(|t| t.to_string()).collect(),
        node: None,
    };
    let h = harness_with(|c| {
        c.pci.pools = vec![pool("a100", "0x10de"), pool("t4", "0x1002")];
        c.pci.allow = vec![
            grant("a100", &[], &["acme"]),
            grant("t4", &["acme/gpu"], &[]),
        ];
    });
    let tenants = &h.app.auth.tenants;
    let local_acme = tenants.create("acme", "Acme".into(), false).unwrap().id;
    tenants
        .create_directory("beta", "Beta", "beta-admin")
        .unwrap();
    let beta_acme = tenants
        .create_in("beta", "acme", "Acme".into(), false)
        .unwrap()
        .id;
    let projects = h.app.manager.projects();
    let local_gpu = projects
        .create_in(&local_acme, "gpu", String::new(), None)
        .unwrap()
        .id;
    let beta_gpu = projects
        .create_in(&beta_acme, "gpu", String::new(), None)
        .unwrap()
        .id;
    // alice owns local acme's project; bob, of directory beta, beta's.
    let (alice, bob) = (h.user("alice"), h.user("bob"));
    let mut u = h.app.auth.store.user(&bob).unwrap().unwrap();
    u.directory_id = "beta".into();
    h.app.auth.store.put_user(&u).unwrap();
    for (user, project) in [(&alice, &local_gpu), (&bob, &beta_gpu)] {
        h.app
            .auth
            .add_link(
                "role.owner",
                Ent::User(user.clone()),
                Ent::Project(project.clone()),
                "test",
            )
            .unwrap();
    }
    let (a, b) = (h.token(&alice), h.token(&bob));
    let pools = |project: String, tok: &String| {
        let tok = tok.clone();
        let h = &h;
        async move {
            let (s, v) = h
                .rest("GET", &format!("/pci-pools?project={project}"), None, &tok)
                .await;
            assert_eq!(s, StatusCode::OK, "{v}");
            let mut names: Vec<String> = v["pools"]
                .as_array()
                .map(|p| {
                    p.iter()
                        .map(|p| p["name"].as_str().unwrap().to_string())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        }
    };
    assert_eq!(pools(local_gpu.clone(), &a).await, ["a100", "t4"]);
    assert!(pools(beta_gpu.clone(), &b).await.is_empty());

    // Beta's tenant is named by id.
    let ada = h.admin("ada");
    let at = h.session(&ada);
    let body = json!({
        "pools": [
            { "name": "a100", "class": "gpu", "match": { "vendor_id": "0x10de" } },
            { "name": "t4", "class": "gpu", "match": { "vendor_id": "0x1002" } },
        ],
        "allow": [
            { "pool": "a100", "tenants": [beta_acme] },
            { "pool": "t4", "projects": [format!("{beta_acme}/gpu")] },
        ],
    });
    let (s, v) = h
        .rest("PUT", "/cluster/settings/pci", Some(body), &at)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(pools(beta_gpu.clone(), &b).await, ["a100", "t4"]);
    assert!(pools(local_gpu, &a).await.is_empty());

    // What a GET returns goes back as it is, updated_by and updated_at too.
    let (s, v) = h.rest("GET", "/cluster/settings/pci", None, &at).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["settings"]["updated_at"].is_string(), "{v}");
    let (s, w) = h
        .rest(
            "PUT",
            "/cluster/settings/pci",
            Some(v["settings"].clone()),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{w}");
    assert_eq!(pools(beta_gpu, &b).await, ["a100", "t4"]);
}

#[tokio::test]
async fn migration_keeps_an_existing_system_admin_whole() {
    let dir = TempDir::new().unwrap();
    // SAFETY: test-only; every test sets it the same way before reading it.
    unsafe { std::env::set_var("GLIDEX_RUN_DIR", dir.path().join("run")) };
    let manager = common::with_db_path(dir.path().join("t.db")).unwrap();
    // A host from before tenants: a user with system-admin on the cluster.
    let uid = {
        let store =
            glidex_control_plane::auth::store::IdentityStore::new(manager.database()).unwrap();
        let u = store
            .user_for_identity("pam", "old", "old", None, true)
            .unwrap()
            .unwrap();
        store
            .put_link(&glidex_control_plane::auth::store::LinkRecord {
                link: glidex_control_plane::authz::Link {
                    id: "link.old".into(),
                    template: "role.system-admin".into(),
                    principal: Ent::User(u.id.clone()),
                    resource: Ent::Cluster,
                },
                created_by: "before".into(),
                created_at: 0,
            })
            .unwrap();
        u.id
    };
    let mut cfg = Config::default();
    cfg.authz.policy_files_dir = dir.path().join("policies");
    let auth = AuthService::new(manager.database(), cfg).unwrap();
    assert!(
        auth.tenants
            .members(ADMIN_TENANT)
            .unwrap()
            .iter()
            .any(|m| m.principal == Ent::User(uid.clone()))
    );
    let links = auth.store.links().unwrap();
    for (role, res) in [
        ("role.directory-admin", Ent::Directory("local".into())),
        ("role.tenant-admin", Ent::Tenant(ADMIN_TENANT.into())),
        ("role.tenant-admin", Ent::Tenant(DEFAULT_TENANT.into())),
    ] {
        assert!(
            links.iter().any(|l| l.link.template == role
                && l.link.resource == res
                && l.link.principal == Ent::User(uid.clone())),
            "{role}"
        );
    }
    // And what they did before still works: users, projects, host reads.
    let app = Arc::new(App { manager, auth });
    let h = H {
        router: api::router(app.clone()),
        app,
        _dir: dir,
    };
    let t = h.token(&uid);
    for (m, p, b) in [
        ("GET", "/users", None),
        ("POST", "/projects", Some(json!({ "name": "p9" }))),
        ("GET", "/nodes", None),
    ] {
        let (s, v) = h.rest(m, p, b, &t).await;
        assert!(s.is_success(), "{m} {p}: {s} {v}");
    }
}

/// A browser's cookies, sent as a browser would: `gx_accounts` only to
/// `/auth/accounts…` (its `Path`), the session's CSRF value on writes.
#[derive(Default)]
struct Browser {
    session: Option<String>,
    accounts: Option<String>,
    csrf: Option<String>,
}

impl Browser {
    async fn call(
        &mut self,
        h: &H,
        method: &str,
        path: &str,
        body: Option<Value>,
        origin: bool,
    ) -> (StatusCode, Value) {
        let mut cookies = Vec::new();
        if let Some(s) = &self.session {
            cookies.push(format!("gx_session={s}"));
        }
        if path.starts_with("/auth/accounts")
            && let Some(a) = &self.accounts
        {
            cookies.push(format!("gx_accounts={a}"));
        }
        let mut b = Request::builder().method(method).uri(path);
        if !cookies.is_empty() {
            b = b.header(header::COOKIE, cookies.join("; "));
        }
        if origin {
            b = b.header(header::ORIGIN, ORIGIN);
        }
        if let Some(c) = &self.csrf {
            b = b.header("x-glidex-csrf", c);
        }
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let resp = h.router.clone().oneshot(req).await.unwrap();
        for c in resp.headers().get_all(header::SET_COOKIE) {
            let c = c.to_str().unwrap();
            let (kv, attrs) = c.split_once(';').unwrap_or((c, ""));
            let (k, v) = kv.split_once('=').unwrap();
            let v = (!attrs.contains("Max-Age=0") && !v.is_empty()).then(|| v.to_string());
            match k {
                "gx_session" => self.session = v,
                "gx_accounts" => {
                    assert!(attrs.contains("Path=/api/auth/accounts"), "{c}");
                    assert!(attrs.contains("HttpOnly"), "{c}");
                    self.accounts = v;
                }
                _ => {}
            }
        }
        let s = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if let Some(c) = v["csrf"].as_str() {
            self.csrf = Some(c.into());
        }
        (s, v)
    }

    /// A login at the user's directory, as any sign-in method ends.
    fn login(&mut self, h: &H, user: &str) {
        let u = h.app.auth.store.user(user).unwrap().unwrap();
        let (cookie, csrf) = h
            .app
            .auth
            .create_session(&u, glidex_control_plane::auth::Method::Pam)
            .unwrap();
        self.session = Some(cookie);
        self.csrf = Some(csrf);
    }

    async fn accounts(&mut self, h: &H) -> Vec<(String, bool, bool)> {
        let (s, v) = self.call(h, "GET", "/auth/accounts", None, false).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["directory"].as_str().unwrap().to_string(),
                    a["signed_in"].as_bool().unwrap(),
                    a["active"].as_bool().unwrap(),
                )
            })
            .collect()
    }
}

/// D71: one browser, accounts in two directories of one host: adding,
/// switching both ways, an ended session staying listed to sign in again,
/// removing, signing out of all; writes need the page's `Origin` and,
/// with an active session, its CSRF value.
#[tokio::test]
async fn a_browser_holds_accounts_in_several_directories() {
    let h = harness();
    h.app
        .auth
        .tenants
        .create_directory("beta", "Beta", "beta-admin")
        .unwrap();
    let alice = h.user("alice");
    let bob = h.user("bob");
    let mut u = h.app.auth.store.user(&bob).unwrap().unwrap();
    u.directory_id = "beta".into();
    h.app.auth.store.put_user(&u).unwrap();

    let mut br = Browser::default();
    br.login(&h, &alice);
    assert_eq!(br.accounts(&h).await, vec![("local".into(), true, true)]);

    // Refused: no Origin; a wrong CSRF value while signed in.
    let (s, _) = br.call(&h, "POST", "/auth/accounts/add", None, false).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let good = br.csrf.replace("nope".into());
    let (s, v) = br.call(&h, "POST", "/auth/accounts/add", None, true).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("csrf_failed"))
    );
    br.csrf = good;

    // Add: alice moves into the list; bob signs in at beta.
    let (s, v) = br.call(&h, "POST", "/auth/accounts/add", None, true).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(br.session.is_none(), "the active session is parked");
    br.login(&h, &bob);
    assert_eq!(
        br.accounts(&h).await,
        vec![("beta".into(), true, true), ("local".into(), true, false)]
    );

    // Switch to alice and back.
    let whoami = |br: &mut Browser| {
        let s = br.session.clone();
        let h = &h;
        async move {
            let mut b = Request::get("/auth/whoami");
            if let Some(s) = s {
                b = b.header(header::COOKIE, format!("gx_session={s}"));
            }
            let resp = h
                .router
                .clone()
                .oneshot(b.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let st = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (st, v["user"]["id"].as_str().map(String::from))
        }
    };
    let (s, v) = br
        .call(
            &h,
            "POST",
            "/auth/accounts/switch",
            Some(json!({"directory": "local"})),
            true,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(whoami(&mut br).await, (StatusCode::OK, Some(alice.clone())));
    let (s, _) = br
        .call(
            &h,
            "POST",
            "/auth/accounts/switch",
            Some(json!({"directory": "beta"})),
            true,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(whoami(&mut br).await, (StatusCode::OK, Some(bob.clone())));
    let (s, _) = br
        .call(
            &h,
            "POST",
            "/auth/accounts/switch",
            Some(json!({"directory": "gamma"})),
            true,
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "not held");

    // Alice's session ends (here, by an administrator ending it): her
    // directory stays listed, signed out, and can't be switched to.
    h.app.auth.store.remove_sessions_of(&alice).unwrap();
    assert_eq!(
        br.accounts(&h).await,
        vec![("beta".into(), true, true), ("local".into(), false, false)]
    );
    let (s, _) = br
        .call(
            &h,
            "POST",
            "/auth/accounts/switch",
            Some(json!({"directory": "local"})),
            true,
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Removed: forgotten.
    let (s, _) = br
        .call(
            &h,
            "POST",
            "/auth/accounts/remove",
            Some(json!({"directory": "local"})),
            true,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(br.accounts(&h).await, vec![("beta".into(), true, true)]);

    // Signed out of all: bob's session ends too, and the list is gone.
    br.call(&h, "POST", "/auth/accounts/add", None, true).await;
    br.login(&h, &alice);
    let bob_session = br.accounts.clone().unwrap();
    assert!(
        bob_session.contains("s:"),
        "the accounts cookie names a session"
    );
    let (s, _) = br
        .call(&h, "POST", "/auth/accounts/logout-all", None, true)
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(br.session.is_none() && br.accounts.is_none());
    assert_eq!(
        h.app.auth.store.remove_sessions_of(&bob).unwrap(),
        0,
        "ended"
    );
}

/// D57: a standalone host's server-info names the `aud` its access tokens
/// carry (its own `standalone-…` id), which gxctl's directory login asks
/// tokens for; it reports no cluster id.
#[tokio::test]
async fn server_info_names_a_standalone_hosts_token_audience() {
    let h = harness();
    let resp = h
        .router
        .clone()
        .oneshot(
            Request::get("/auth/server-info")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let aud = v["token_audience"].as_str().unwrap_or_default();
    assert!(aud.starts_with("standalone-"), "{v}");
    assert_eq!(aud, glidex_control_plane::api::op::cluster_id(&h.app));
    assert!(v["cluster_id"].is_null(), "{v}");
}

/// A tenant admin with no role on the tenant's projects themselves still
/// lists them (tenant-admin includes owner on its projects); another
/// tenant's project stays out of the list.
#[tokio::test]
async fn a_tenant_admin_lists_the_tenants_projects() {
    let h = harness();
    let at = h.session(&h.admin("root"));
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "acme" })), &at)
        .await;
    let acme = v["tenant"]["id"].as_str().unwrap().to_string();
    for (name, tenant) in [("in-acme", acme.as_str()), ("elsewhere", DEFAULT_TENANT)] {
        h.app
            .manager
            .projects()
            .create_in(tenant, name, String::new(), None)
            .unwrap();
    }
    let ada = h.user("ada");
    h.app
        .auth
        .add_link(
            "role.tenant-admin",
            Ent::User(ada.clone()),
            Ent::Tenant(acme),
            "test",
        )
        .unwrap();
    let (s, v) = h.rest("GET", "/projects", None, &h.token(&ada)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let names: Vec<&str> = v["projects"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(names, vec!["in-acme"], "{v}");
}

/// Self-service tenants (spec/19-tenancy.md §11.1, D78): off by default;
/// then within the directory's limits, with the creator as `tenant-admin`;
/// creator teams, approval, deleting one's own, and a site `forbid`.
#[tokio::test]
async fn users_create_tenants_of_their_own_within_the_directorys_limits() {
    let h = harness();
    let at = h.session(&h.admin("ada"));
    let alice = h.user("alice");
    let a = h.session(&alice);
    let create = |slug: &str| json!({ "slug": slug, "display_name": format!("Lab {slug}") });

    // Off by default: only the directory's administrators create tenants.
    let (s, _) = h.rest("POST", "/tenants", Some(create("one")), &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (_, v) = h.rest("GET", "/auth/whoami", None, &a).await;
    assert_eq!(v["self_service"]["allowed"], json!(null), "{v}");

    let settings = |ss: Value| json!({ "settings": { "self_service": ss } });
    let (s, v) = h
        .rest(
            "PUT",
            "/directory/settings",
            Some(settings(json!({
                "enabled": true, "max_per_user": 2, "max_total": 3, "slug_prefix": "lab-"
            }))),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, _) = h
        .rest("PUT", "/directory/settings", Some(settings(json!({}))), &a)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "only its administrators");

    let (_, v) = h.rest("GET", "/auth/whoami", None, &a).await;
    assert_eq!(v["self_service"]["allowed"], true, "{v}");
    assert_eq!(v["self_service"]["remaining"], 2);
    assert_eq!(v["self_service"]["slug_prefix"], "lab-");

    // A user tenant they administer, its slug prefixed.
    let (s, v) = h.rest("POST", "/tenants", Some(create("one")), &a).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let one = v["tenant"]["id"].as_str().unwrap().to_string();
    assert_eq!(v["tenant"]["slug"], "lab-one");
    assert_eq!(v["tenant"]["self_service"], true);
    assert_eq!(v["tenant"]["created_by"], alice.as_str());
    assert_eq!(v["tenant"]["operator"], false);
    assert_eq!(v["tenant"]["pending"], json!(null));
    let (s, v) = h
        .rest(
            "POST",
            "/projects",
            Some(json!({ "name": "web", "tenant": "lab-one" })),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "its admin creates projects: {v}");
    let (s, v) = h
        .rest(
            "POST",
            "/tenants",
            Some(json!({ "slug": "ops", "operator": true })),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "never an operator: {v}");

    // The per-user limit, then the directory's.
    let (s, v) = h
        .rest("POST", "/tenants", Some(create("lab-two")), &a)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["tenant"]["slug"], "lab-two", "the prefix isn't doubled");
    let two = v["tenant"]["id"].as_str().unwrap().to_string();
    let (s, v) = h.rest("POST", "/tenants", Some(create("three")), &a).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("tenant_limit"))
    );
    let (_, v) = h.rest("GET", "/auth/whoami", None, &a).await;
    assert_eq!(
        (
            &v["self_service"]["allowed"],
            &v["self_service"]["remaining"]
        ),
        (&json!(null), &json!(0)),
        "{v}"
    );
    let bob = h.session(&h.user("bob"));
    let (s, _) = h.rest("POST", "/tenants", Some(create("bob")), &bob).await;
    assert_eq!(s, StatusCode::CREATED);
    let carol = h.session(&h.user("carol"));
    let (s, v) = h
        .rest("POST", "/tenants", Some(create("carol")), &carol)
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("tenant_limit")),
        "three in all"
    );

    // Deleting one's own once empty frees a slot; with a project, no.
    let (s, v) = h.rest("DELETE", &format!("/tenants/{one}"), None, &a).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("tenant_in_use"))
    );
    let (s, v) = h.rest("DELETE", &format!("/tenants/{two}"), None, &a).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
    let (s, v) = h.rest("DELETE", "/tenants/lab-bob", None, &a).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "someone else's: {v}");

    // Creator teams: only their members.
    let (_, v) = h
        .rest("POST", "/teams", Some(json!({ "name": "staff" })), &at)
        .await;
    let staff = v["team"]["id"].as_str().unwrap().to_string();
    let dave = h.user("dave");
    h.rest("PUT", &format!("/teams/{staff}/members/{dave}"), None, &at)
        .await;
    let (s, v) = h
        .rest(
            "PUT",
            "/directory/settings",
            Some(settings(json!({
                "enabled": true, "creator_teams": ["staff"], "max_total": 10,
                "approval_required": true, "admins_may_delete": false
            }))),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["settings"]["self_service"]["creator_teams"],
        json!([staff])
    );
    let (s, _) = h
        .rest("POST", "/tenants", Some(create("carol")), &carol)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "not in a creator team");

    // Approval: pending until a directory administrator approves it.
    let d = h.session(&dave);
    let (s, v) = h.rest("POST", "/tenants", Some(create("dave")), &d).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["tenant"]["pending"], true);
    let dl = v["tenant"]["id"].as_str().unwrap().to_string();
    let project = json!({ "name": "web", "tenant": "dave" });
    let (s, v) = h.rest("POST", "/projects", Some(project.clone()), &d).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("tenant_pending"))
    );
    let (s, _) = h
        .rest("POST", &format!("/tenants/{dl}/approve"), None, &d)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "not by its creator");
    let (s, v) = h
        .rest("POST", &format!("/tenants/{dl}/approve"), None, &at)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["tenant"]["pending"], json!(null));
    let (s, v) = h.rest("POST", "/projects", Some(project), &d).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    // admins_may_delete off: only the directory's administrators.
    let (s, _) = h.rest("POST", "/tenants", Some(create("spare")), &d).await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, v) = h.rest("DELETE", "/tenants/spare", None, &d).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // A site policy narrows who may.
    let forbid = format!(
        "@id(\"site.no-dave\")\nforbid (principal == Glidex::User::\"{dave}\", action == Glidex::Action::\"createOwnTenant\", resource);"
    );
    let (s, v) = h
        .rest(
            "PUT",
            "/authz/policies/site.no-dave",
            Some(json!({ "text": forbid, "version": 0 })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, _) = h.rest("POST", "/tenants", Some(create("again")), &d).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "the site forbid wins");
}

/// D83: members and roles given by email: an address an IdP verified,
/// a provisioned or pre-added user's; never an unverified address, another
/// directory's user or a disabled one; two users with it are ambiguous; a
/// caller who may not add learns nothing.
#[tokio::test]
async fn members_and_roles_by_verified_email() {
    use glidex_control_plane::auth::store::{Identity, Managed, PendingLogin};
    let h = harness();
    let at = h.session(&h.admin("ada"));
    let store = &h.app.auth.store;
    let signed_in = |name: &str, email: &str, verified: bool| {
        let id = h.user(name);
        store
            .put_identity(&Identity {
                provider: "oidc:https://idp.example.org".into(),
                subject: name.into(),
                user_id: id.clone(),
                email: Some(email.into()),
                email_verified: verified,
                created_at: 0,
            })
            .unwrap();
        id
    };
    let carol = signed_in("carol", "carol@example.org", true);
    signed_in("dave", "dave@example.org", false);
    let erin = signed_in("erin", "erin@example.org", true);
    let mut u = store.user(&erin).unwrap().unwrap();
    u.directory_id = "other".into();
    store.put_user(&u).unwrap();
    let frank = signed_in("frank", "frank@example.org", true);
    let mut u = store.user(&frank).unwrap().unwrap();
    u.disabled = true;
    store.put_user(&u).unwrap();
    signed_in("gil1", "gil@example.org", true);
    signed_in("gil2", "gil@example.org", true);
    let pat = h.user("pat");
    let mut u = store.user(&pat).unwrap().unwrap();
    u.pending_login = Some(PendingLogin {
        connector: "google".into(),
        email: "pat@example.org".into(),
    });
    store.put_user(&u).unwrap();
    let sam = h.user("sam");
    let mut u = store.user(&sam).unwrap().unwrap();
    u.managed = Some(Managed {
        connector: "scim".into(),
        external_id: None,
        user_name: None,
        given_name: None,
        family_name: None,
        ssh_keys: Vec::new(),
    });
    u.email = Some("sam@example.org".into());
    store.put_user(&u).unwrap();

    let (s, v) = h
        .rest(
            "POST",
            "/tenants",
            Some(json!({ "slug": "lab", "display_name": "Lab" })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let lab = v["tenant"]["id"].as_str().unwrap().to_string();
    let add = |email: &str| json!({ "principal": { "type": "User", "email": email } });
    let members = format!("/tenants/{lab}/members");

    // A caller who may not add is refused before the address is looked at.
    let bob = h.session(&h.user("bob"));
    let (s, v) = h
        .rest("POST", &members, Some(add("carol@example.org")), &bob)
        .await;
    assert!(
        s == StatusCode::NOT_FOUND || s == StatusCode::FORBIDDEN,
        "{s} {v}"
    );

    // A verified address, in any case: that user.
    let (s, v) = h
        .rest("POST", &members, Some(add("Carol@Example.ORG")), &at)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["member"]["principal"]["id"], carol.as_str(), "{v}");
    // Pre-added and provisioned users' addresses.
    for (email, id) in [("pat@example.org", &pat), ("sam@example.org", &sam)] {
        let (s, v) = h.rest("POST", &members, Some(add(email)), &at).await;
        assert_eq!(s, StatusCode::CREATED, "{email}: {v}");
        assert_eq!(v["member"]["principal"]["id"], id.as_str());
    }
    // Unverified, another directory's, disabled, nobody's: as an unknown id.
    for email in [
        "dave@example.org",
        "erin@example.org",
        "frank@example.org",
        "nobody@example.org",
    ] {
        let (s, v) = h.rest("POST", &members, Some(add(email)), &at).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{email}: {v}");
        assert_eq!(v["error"], "invalid", "{email}: {v}");
    }
    let (s, v) = h
        .rest("POST", &members, Some(add("gil@example.org")), &at)
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "ambiguous");

    // A tenant role and a project role by email.
    let (s, v) = h
        .rest(
            "POST",
            &format!("/tenants/{lab}/bindings"),
            Some(json!({ "role": "role.tenant-auditor", "principal": { "type": "User", "email": "carol@example.org" } })),
            &at,
        )
        .await;
    assert!(s.is_success(), "{v}");
    let (s, v) = h
        .rest("POST", "/projects", Some(json!({ "name": "web" })), &at)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let web = v["project"]["id"].as_str().unwrap().to_string();
    let (s, v) = h
        .rest(
            "POST",
            &format!("/projects/{web}/bindings"),
            Some(json!({ "role": "role.viewer", "principal": { "type": "User", "email": "carol@example.org" } })),
            &at,
        )
        .await;
    assert!(s.is_success(), "{v}");
    assert!(v.to_string().contains(carol.as_str()), "{v}");

    // A sign-in records whether the address was verified, in lower case.
    store
        .record_identity_email(
            "oidc:https://idp.example.org",
            "dave",
            Some("Dave@Example.org"),
            true,
        )
        .unwrap();
    let i = store
        .identity("oidc:https://idp.example.org", "dave")
        .unwrap()
        .unwrap();
    assert_eq!(
        (i.email.as_deref(), i.email_verified),
        (Some("dave@example.org"), true)
    );
    let (s, v) = h
        .rest("POST", &members, Some(add("dave@example.org")), &at)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
}

/// D82: a tenant at a user's first sign-in, when the directory makes one:
/// off by default, once per user, not for a member of a tenant (the
/// connector's default tenant aside), a taken slug, the limits.
#[tokio::test]
async fn a_user_in_no_tenant_gets_one_at_first_sign_in() {
    use glidex_control_plane::service::tenancy::tenant_at_sign_in;
    let h = harness_with(|c| c.auth.pam.enabled = true);
    let at = h.session(&h.admin("ada"));
    let c = h.app.auth.pam_connector(None).unwrap();
    let sign_in = |name: &str, email: Option<&str>| {
        let id = h.user(name);
        let u = h.app.auth.store.user(&id).unwrap().unwrap();
        tenant_at_sign_in(&h.app, &c, &u, email, "test");
        id
    };
    let made_by = |id: &str| -> Vec<String> {
        let mut v: Vec<String> = h
            .app
            .auth
            .tenants
            .list()
            .unwrap()
            .into_iter()
            .filter(|t| t.created_by.as_deref() == Some(id))
            .map(|t| t.slug)
            .collect();
        v.sort();
        v
    };
    let set = |ss: Value| {
        let h = &h;
        let at = at.clone();
        async move {
            let (s, v) = h
                .rest(
                    "PUT",
                    "/directory/settings",
                    Some(json!({ "settings": { "self_service": ss } })),
                    &at,
                )
                .await;
            assert_eq!(s, StatusCode::OK, "{v}");
        }
    };

    // Self-service on, but not at sign-in: nothing.
    set(json!({ "enabled": true, "slug_prefix": "lab-" })).await;
    let alice = sign_in("alice", Some("Alice.Smith@example.test"));
    assert!(made_by(&alice).is_empty());

    set(json!({ "enabled": true, "slug_prefix": "lab-", "auto_create": true })).await;
    let (_, v) = h.rest("GET", "/directory/settings", None, &at).await;
    assert_eq!(v["settings"]["self_service"]["auto_create"], true, "{v}");

    // Named from the address, the user its admin; once.
    sign_in("alice", Some("Alice.Smith@example.test"));
    assert_eq!(made_by(&alice), ["lab-alice-smith"]);
    let t = h.app.auth.tenants.resolve("lab-alice-smith").unwrap();
    assert_eq!(t.display_name, "alice's Tenant");
    assert!(t.self_service);
    let (_, v) = h.rest("GET", "/tenants", None, &h.session(&alice)).await;
    assert!(v["tenants"].to_string().contains("lab-alice-smith"), "{v}");
    sign_in("alice", Some("Alice.Smith@example.test"));
    assert_eq!(made_by(&alice).len(), 1);
    // A taken slug.
    let erin = sign_in("erin", Some("alice.smith@other.test"));
    assert_eq!(made_by(&erin), ["lab-alice-smith-2"]);
    let (s, v) = h
        .rest(
            "DELETE",
            &format!("/tenants/{}", t.id),
            None,
            &h.session(&alice),
        )
        .await;
    assert!(s.is_success(), "{v}");
    sign_in("alice", Some("Alice.Smith@example.test"));
    assert!(made_by(&alice).is_empty(), "not again once deleted");

    // No address: the display name.
    let frank = sign_in("Frank Lee", None);
    assert_eq!(made_by(&frank), ["lab-frank-lee"]);

    // A member of a tenant gets none; of the connector's default one alone, does.
    let bob = h.user("bob");
    h.app
        .auth
        .tenants
        .add_member(
            &t_id(&h, "lab-alice-smith-2"),
            Ent::User(bob.clone()),
            "test",
        )
        .unwrap();
    sign_in("bob", None);
    assert!(made_by(&bob).is_empty());
    let dave = h.user("dave");
    h.app
        .auth
        .tenants
        .add_member(DEFAULT_TENANT, Ent::User(dave.clone()), "test")
        .unwrap();
    sign_in("dave", None);
    assert!(made_by(&dave).is_empty(), "default isn't the connector's");
    let mut dc = c.clone();
    dc.default_tenant = Some(DEFAULT_TENANT.into());
    let u = h.app.auth.store.user(&dave).unwrap().unwrap();
    tenant_at_sign_in(&h.app, &dc, &u, None, "test");
    assert_eq!(made_by(&dave), ["lab-dave"]);

    // Over a limit: none, and tried again at the next sign-in.
    set(
        json!({ "enabled": true, "slug_prefix": "lab-", "auto_create": true,
                "max_total": 3 }),
    )
    .await;
    let gil = sign_in("gil", None);
    assert!(made_by(&gil).is_empty());
    set(json!({ "enabled": true, "slug_prefix": "lab-", "auto_create": true })).await;
    sign_in("gil", None);
    assert_eq!(made_by(&gil), ["lab-gil"]);
}

fn t_id(h: &H, slug: &str) -> String {
    h.app.auth.tenants.resolve(slug).unwrap().id
}

/// Automatic admission (spec/19-tenancy.md D79): a hosted directory's
/// self-service (or all new) tenants are admitted as they become active,
/// with a default cap they follow until the operator sets theirs by hand.
#[tokio::test]
async fn new_tenants_are_admitted_with_the_default_cap() {
    let h = harness();
    let at = h.session(&h.admin("ada"));
    let (s, v) = h
        .rest(
            "PUT",
            "/directory/settings",
            Some(json!({ "settings": { "self_service": { "enabled": true, "max_per_user": 5 } } })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let auto = |mode: &str, vms: u32| json!({ "mode": mode, "cap": { "vms": vms, "devices": { "a100": 1 } } });
    let (s, v) = h
        .rest(
            "PUT",
            "/admissions/auto/local",
            Some(auto("AUTO_ADMISSION_MODE_SELF_SERVICE", 2)),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["auto_admission"]["follow_default"], true);
    let (s, _) = h
        .rest(
            "PUT",
            "/admissions/auto/nowhere",
            Some(auto("AUTO_ADMISSION_MODE_ALL", 2)),
            &at,
        )
        .await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "only a directory this cluster hosts"
    );
    let (s, _) = h
        .rest(
            "PUT",
            "/admissions/auto/local",
            Some(json!({ "mode": "AUTO_ADMISSION_MODE_ALL" })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a cap is required");

    let admission = |v: &Value| v["tenant"]["admission"].clone();
    let a = h.session(&h.user("alice"));
    let (s, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "alab" })), &a)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let alab = v["tenant"]["id"].as_str().unwrap().to_string();
    assert_eq!(admission(&v)["cap"]["vms"], 2, "{v}");
    assert_eq!(admission(&v)["cap"]["devices"]["a100"], 1);
    assert_eq!(admission(&v)["follows_default"], true);
    assert_eq!(admission(&v)["status"], "ADMISSION_STATUS_ADMITTED");
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "manual" })), &at)
        .await;
    assert_eq!(
        admission(&v),
        Value::Null,
        "self_service mode: not an administrator's tenant"
    );

    // All new user tenants; the new default reaches those that follow it.
    let (_, v) = h
        .rest(
            "PUT",
            "/admissions/auto/local",
            Some(auto("AUTO_ADMISSION_MODE_ALL", 5)),
            &at,
        )
        .await;
    assert_eq!(v["updated"], 1, "{v}");
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "corp" })), &at)
        .await;
    let corp = v["tenant"]["id"].as_str().unwrap().to_string();
    assert_eq!(admission(&v)["cap"]["vms"], 5, "{v}");
    let (_, v) = h
        .rest(
            "POST",
            "/tenants",
            Some(json!({ "slug": "ops", "operator": true })),
            &at,
        )
        .await;
    assert_eq!(admission(&v), Value::Null, "never an operator tenant");

    // A cap set by hand stops following; a suspension alone doesn't.
    let (s, v) = h
        .rest(
            "PUT",
            &format!("/admissions/{alab}"),
            Some(json!({ "cap": { "vms": 7 } })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["admission"]["follows_default"], Value::Null);
    let (_, v) = h
        .rest(
            "PUT",
            &format!("/admissions/{corp}"),
            Some(json!({ "suspended": true })),
            &at,
        )
        .await;
    assert_eq!(v["admission"]["follows_default"], true, "{v}");
    let (_, v) = h
        .rest(
            "PUT",
            "/admissions/auto/local",
            Some(auto("AUTO_ADMISSION_MODE_ALL", 9)),
            &at,
        )
        .await;
    assert_eq!(v["updated"], 1, "only corp follows: {v}");
    let (_, v) = h.rest("GET", "/admissions", None, &at).await;
    let cap_of = |id: &str| {
        v["admissions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["tenant_id"] == id)
            .map(|a| a["cap"]["vms"].clone())
            .unwrap()
    };
    assert_eq!((cap_of(&alab), cap_of(&corp)), (json!(7), json!(9)));

    // A pending tenant is admitted when approved, not before.
    h.rest(
        "PUT",
        "/directory/settings",
        Some(json!({ "settings": { "self_service": { "enabled": true, "approval_required": true } } })),
        &at,
    )
    .await;
    let b = h.session(&h.user("bob"));
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "blab" })), &b)
        .await;
    assert_eq!(admission(&v), Value::Null, "{v}");
    let blab = v["tenant"]["id"].as_str().unwrap().to_string();
    let (_, v) = h
        .rest("POST", &format!("/tenants/{blab}/approve"), None, &at)
        .await;
    assert_eq!(admission(&v)["cap"]["vms"], 9, "{v}");

    // Off: new tenants wait for the operator; admissions made stay.
    let (s, _) = h.rest("DELETE", "/admissions/auto/local", None, &at).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, v) = h.rest("GET", "/admissions/auto", None, &at).await;
    assert_eq!(v["auto_admissions"], Value::Null, "{v}");
    let (_, v) = h
        .rest("POST", "/tenants", Some(json!({ "slug": "later" })), &at)
        .await;
    assert_eq!(admission(&v), Value::Null);
    let (_, v) = h.rest("GET", &format!("/tenants/{blab}"), None, &at).await;
    assert_eq!(admission(&v)["cap"]["vms"], 9);
}

/// An open pool (spec/19-tenancy.md D80): `"tenants": ["*"]` grants it to
/// every tenant admitted here, for VMs and tenant pools; how much each
/// takes is its cap's `devices.<pool>`.
#[tokio::test]
async fn an_open_pool_is_granted_to_every_admitted_tenant() {
    use glidex_control_plane::config::{PciGrant, PciPool, PoolMatch};
    let h = harness_with(|c| {
        c.pci.pools = vec![PciPool {
            name: "a100".into(),
            class: Some("gpu".into()),
            matches: PoolMatch {
                vendor_id: Some("0x10de".into()),
                ..Default::default()
            },
            nodes: vec![],
            prepare: false,
            per_device: None,
            bar_mib: None,
            power_save: true,
            switch_p2p: false,
        }];
        c.pci.allow = vec![PciGrant {
            bdf: None,
            pool: Some("a100".into()),
            projects: vec![],
            tenants: vec!["*".into()],
            node: None,
        }];
    });
    let at = h.session(&h.admin("ada"));
    let tom = h.user("tom");
    let t = h.token(&tom);
    let tenant = |slug: &'static str| {
        let h = &h;
        let at = at.clone();
        let tom = tom.clone();
        let t = t.clone();
        async move {
            let (_, v) = h
                .rest("POST", "/tenants", Some(json!({ "slug": slug })), &at)
                .await;
            let id = v["tenant"]["id"].as_str().unwrap().to_string();
            let admin =
                json!({ "role": "role.tenant-admin", "principal": { "type": "User", "id": tom } });
            h.rest("POST", &format!("/tenants/{id}/bindings"), Some(admin), &at)
                .await;
            let (s, v) = h
                .rest(
                    "POST",
                    "/projects",
                    Some(json!({ "name": format!("{slug}-p"), "tenant": id })),
                    &t,
                )
                .await;
            assert_eq!(s, StatusCode::CREATED, "{v}");
            (id, v["project"]["id"].as_str().unwrap().to_string())
        }
    };
    let (lab, lab_p) = tenant("lab").await;
    let (other, other_p) = tenant("other").await;
    let (s, _) = h
        .rest(
            "PUT",
            "/admissions/lab",
            Some(json!({ "cap": { "devices": { "a100": 1 } } })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    // The admitted tenant's projects may use it; the other's, not yet.
    let pools = |p: String| {
        let h = &h;
        let t = t.clone();
        async move {
            let (_, v) = h
                .rest("GET", &format!("/pci-pools?project={p}"), None, &t)
                .await;
            v["pools"]
                .as_array()
                .map(|a| a.iter().map(|p| p["name"].clone()).collect::<Vec<_>>())
                .unwrap_or_default()
        }
    };
    assert_eq!(pools(lab_p.clone()).await, vec![json!("a100")]);
    assert!(pools(other_p.clone()).await.is_empty());

    // A tenant pool may draw from it.
    let set = |id: &str, p: &str| {
        (
            format!("/tenants/{id}/device-pools"),
            json!({ "pools": [{ "name": "team-gpus", "from": "a100", "max": 1, "projects": [p] }] }),
        )
    };
    let (path, body) = set(&lab, &lab_p);
    let (s, v) = h.rest("PUT", &path, Some(body), &t).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["pools"][0]["ungranted"], Value::Null, "{v}");
    let (path, body) = set(&other, &other_p);
    let (s, _) = h.rest("PUT", &path, Some(body), &t).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "not admitted: not granted");

    // Admitted, the other may too.
    h.rest("PUT", "/admissions/other", Some(json!({})), &at)
        .await;
    assert_eq!(pools(other_p).await, vec![json!("a100")]);
}

/// A kernel taken from a VM's disk is that VM's (spec/23-kernel-boot.md §3):
/// listed, read and booted only with its project. Shared images name only
/// the VMs a caller can read.
#[tokio::test]
async fn a_vms_own_kernel_stays_with_its_project() {
    let h = harness();
    let at = h.session(&h.admin("ada"));
    let ada = h
        .app
        .auth
        .store
        .user_for_identity("pam", "ada", "ada", None, false)
        .unwrap()
        .unwrap()
        .id;
    let (olivia, bob) = (h.user("olivia"), h.user("bob"));
    for u in [&olivia, &bob] {
        h.app
            .auth
            .add_link(
                "grant.host-paths",
                Ent::User(u.clone()),
                Ent::Cluster,
                "test",
            )
            .unwrap();
    }
    let mut projects = Vec::new();
    for (slug, owner) in [("acme", &olivia), ("lab", &bob)] {
        let (_, v) = h
            .rest("POST", "/tenants", Some(json!({ "slug": slug })), &at)
            .await;
        let t = v["tenant"]["id"].as_str().unwrap().to_string();
        let (s, _) = h
            .rest(
                "POST",
                &format!("/tenants/{t}/bindings"),
                Some(json!({ "role": "role.tenant-admin", "principal": { "type": "User", "id": ada } })),
                &at,
            )
            .await;
        assert_eq!(s, StatusCode::CREATED);
        let (s, v) = h
            .rest("PUT", &format!("/admissions/{slug}"), Some(json!({})), &at)
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let name = format!("{slug}-p");
        let (s, v) = h
            .rest(
                "POST",
                "/projects",
                Some(json!({ "name": name, "tenant": t, "owners": [owner] })),
                &at,
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        projects.push(v["project"]["id"].as_str().unwrap().to_string());
    }
    let (o, b) = (h.token(&olivia), h.token(&bob));
    let (s, v) = h
        .rest("POST", "/vms", Some(vm_body("secret-vm", &projects[0])), &o)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let vm_id = vm_of(&v)["id"].as_str().unwrap().to_string();

    // The kernel extracted from her VM's disk.
    let img = json!({
        "id": "k-own", "name": "secret-vm-kernel", "kind": "kernel",
        "source": { "kind": "host", "path": "/tmp/vmlinux" },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": 1, "file_size_bytes": 1,
        "sha256": "", "arch": "x86_64", "created_at": 1, "owner": vm_id,
    });
    h.app
        .manager
        .database()
        .write(
            glidex_control_plane::store::Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(glidex_control_plane::store::TableId::Images.definition())?
                    .insert("k-own", img.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    // And a shared kernel her other VM boots.
    let shared = json!({
        "id": "k-shared", "name": "shared-kernel", "kind": "kernel",
        "source": { "kind": "host", "path": "/tmp/vmlinux" },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": 1, "file_size_bytes": 1,
        "sha256": "", "arch": "x86_64", "created_at": 1,
    });
    h.app
        .manager
        .database()
        .write(
            glidex_control_plane::store::Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(glidex_control_plane::store::TableId::Images.definition())?
                    .insert("k-shared", shared.to_string().as_bytes())?;
                Ok(())
            },
        )
        .unwrap();
    h.app.manager.images().reload_all();
    let mut body = vm_body("secret-booter", &projects[0]);
    body.as_object_mut().unwrap().remove("kernel_image_path");
    body["kernel"] = json!("k-shared");
    let (s, v) = h.rest("POST", "/vms", Some(body), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let users = |v: &Value| -> Value {
        v["images"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == "shared-kernel")
            .map(|i| i["used_by_vms"].clone())
            .unwrap()
    };
    assert!(h.app.manager.images().get_image("k-own").is_ok());

    // An empty list has no `images` at all.
    let names = |v: &Value| -> Vec<String> {
        v["images"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|i| i["name"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    let (s, v) = h.rest("GET", "/images", None, &o).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(names(&v).contains(&"secret-vm-kernel".to_string()), "{v}");
    assert_eq!(users(&v), json!(["secret-booter"]), "{v}");
    let (s, _) = h.rest("GET", "/images/k-own", None, &o).await;
    assert_eq!(s, StatusCode::OK);

    // Another tenant's user neither sees it nor boots it.
    let (s, v) = h.rest("GET", "/images", None, &b).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!names(&v).contains(&"secret-vm-kernel".to_string()), "{v}");
    // The shared kernel, without the names of VMs it can't read.
    assert!(users(&v).as_array().is_none_or(|a| a.is_empty()), "{v}");
    for path in ["/images/k-own", "/images/k-own/events"] {
        let (s, v) = h.rest("GET", path, None, &b).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{path}: {v}");
    }
    let mut body = vm_body("borrower", &projects[1]);
    body.as_object_mut().unwrap().remove("kernel_image_path");
    body["kernel"] = json!("k-own");
    let (s, v) = h.rest("POST", "/vms", Some(body), &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
}

/// spec/37-metrics.md D4, D5: `/metrics` is read with the token of a
/// service account in the operator tenant that holds `role.monitoring`,
/// and that role reads nothing else.
#[tokio::test]
async fn metrics_are_read_with_the_monitoring_role_and_it_reads_nothing_else() {
    let h = harness();
    let at = h.session(&h.admin("ada"));
    let (s, v) = h
        .rest(
            "POST",
            "/projects",
            Some(json!({ "name": "monitoring", "tenant": ADMIN_TENANT })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, v) = h
        .rest(
            "POST",
            "/tokens",
            Some(json!({ "name": "prometheus", "kind": "TOKEN_KIND_SERVICE_ACCOUNT", "project": "monitoring" })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let secret = v["token"].as_str().unwrap().to_string();
    let id = v["record"]["id"].as_str().unwrap().to_string();
    let scrape = |token: Option<String>| {
        let router = h.router.clone();
        async move {
            let mut b = Request::builder().method("GET").uri("/metrics");
            if let Some(t) = token {
                b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
            }
            let resp = router
                .oneshot(b.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .map(|v| v.to_str().unwrap().to_string());
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (status, ct, String::from_utf8(bytes.to_vec()).unwrap())
        }
    };
    let (s, _, _) = scrape(None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // Not linked yet.
    let (s, _, _) = scrape(Some(secret.clone())).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v) = h
        .rest(
            "POST",
            "/system/bindings",
            Some(json!({ "role": "role.monitoring", "principal": { "type": "Token", "id": id } })),
            &at,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, ct, body) = scrape(Some(secret.clone())).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        ct.as_deref(),
        Some(glidex_control_plane::metrics::CONTENT_TYPE)
    );
    assert!(body.contains("glidex_build_info{version="), "{body}");
    assert!(body.contains("glidex_reconcile_queue_pending "), "{body}");
    assert!(body.ends_with("# EOF\n"), "{body}");
    // A standalone host exports the cluster-wide series itself (D3).
    assert!(body.contains("glidex_vms_pending 0"), "{body}");
    assert!(!body.contains(".."), "help ends once: {body}");
    // The role reads /metrics and nothing else.
    for path in [
        "/system/reconcile",
        "/system/operations",
        "/audit",
        "/usage",
        "/nodes",
        "/cluster/status",
    ] {
        let (s, _) = h.rest("GET", path, None, &secret).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{path}");
    }
    // A system admin, who holds `role.auditor`, reads it too.
    let (s, _, _) = scrape(Some(h.token(&h.admin("root")))).await;
    assert_eq!(s, StatusCode::OK);
}
