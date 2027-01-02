//! End-to-end security tests against the authenticated router
//! (spec/11-security.md §14): authentication, project isolation, quotas,
//! step-up, CSRF/Origin, tokens, site policies, break-glass, audit, PAM
//! login through an in-process glidex-authd, and OIDC against a mock IdP.

mod common;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use glidex_control_plane::api::{self, App, AppState, Listener, PeerUid};
use glidex_control_plane::auth::{self, AuthService, Method, store::TokenKind};
use glidex_control_plane::authz::Ent;
use glidex_control_plane::config::Config;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

const ORIGIN: &str = "https://localhost:5173";

struct H {
    router: Router,
    app: AppState,
    _dir: TempDir,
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
    // The manager reads the same file: pools and grants (main.rs configures it).
    manager.configure(&cfg);
    let auth = AuthService::new(manager.database(), cfg).unwrap();
    let app = Arc::new(App { manager, auth });
    H {
        router: api::router(app.clone()),
        app,
        _dir: dir,
    }
}

fn harness() -> H {
    harness_with(|_| {})
}

#[derive(Clone)]
enum As {
    Nobody,
    Bearer(String),
    /// Session cookie, CSRF value, Origin.
    Cookie(String, Option<String>, Option<&'static str>),
    Peer(u32),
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

    fn session(&self, user: &str) -> As {
        let u = self.app.auth.store.user(user).unwrap().unwrap();
        let (cookie, csrf) = self.app.auth.create_session(&u, Method::Pam).unwrap();
        As::Cookie(cookie, Some(csrf), Some(ORIGIN))
    }

    fn link(&self, role: &str, principal: Ent, resource: Ent) {
        // As the API and the migration do (spec/19-tenancy.md D4, §16): host
        // roles go to members of the operator tenant, and a system admin of
        // a host that is its own directory also administers the directory
        // and both tenants.
        if matches!(resource, Ent::Cluster | Ent::Host | Ent::Node(_)) && role != "grant.host-paths"
        {
            self.app
                .auth
                .tenants
                .add_member(
                    glidex_control_plane::tenants::ADMIN_TENANT,
                    principal.clone(),
                    "test",
                )
                .unwrap();
        }
        if role == "role.system-admin" {
            self.app
                .auth
                .make_administrator(&principal, "test")
                .unwrap();
        }
        self.app
            .auth
            .add_link(role, principal, resource, "test")
            .unwrap();
    }

    fn project(&self, name: &str) -> String {
        self.app
            .manager
            .projects()
            .create(name, String::new(), None)
            .unwrap()
            .id
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        who: &As,
    ) -> (StatusCode, Value, axum::http::HeaderMap) {
        let mut b = Request::builder().method(method).uri(path);
        match who {
            As::Nobody => {}
            As::Bearer(t) => b = b.header(header::AUTHORIZATION, format!("Bearer {}", t)),
            As::Cookie(c, csrf, origin) => {
                b = b.header(header::COOKIE, format!("{}={}", auth::SESSION_COOKIE, c));
                if let Some(x) = csrf {
                    b = b.header(auth::CSRF_HEADER, x);
                }
                if let Some(o) = origin {
                    b = b.header(header::ORIGIN, *o);
                }
            }
            As::Peer(uid) => b = b.extension(Listener::Api).extension(PeerUid(*uid)),
        }
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, v, headers)
    }
}

impl H {
    /// A request with a raw body and extra headers (an upload's range).
    async fn call_raw(
        &self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        headers: &[(&str, String)],
        who: &As,
    ) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(path);
        if let As::Bearer(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {}", t));
        }
        for (k, v) in headers {
            b = b.header(*k, v);
        }
        let resp = self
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
async fn unauthenticated_requests_get_401_and_health_is_public() {
    let h = harness();
    let (s, _, headers) = h.call("GET", "/health", None, &As::Nobody).await;
    assert_eq!(s, StatusCode::OK);
    assert!(headers.contains_key("x-request-id"));
    for path in [
        "/vms",
        "/disks",
        "/credentials",
        "/projects",
        "/auth/whoami",
        "/audit",
    ] {
        let (s, v, _) = h.call("GET", path, None, &As::Nobody).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{path}: {v}");
    }
    let (s, _, _) = h
        .call("GET", "/vms", None, &As::Bearer("gxt_nope".into()))
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn project_isolation_and_not_found() {
    let h = harness();
    let (pa, pb) = (h.project("pa"), h.project("pb"));
    let (alice, bob, carol) = (h.user("alice"), h.user("bob"), h.user("carol"));
    h.link(
        "role.editor",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("grant.host-paths", Ent::User(alice.clone()), Ent::Cluster);
    h.link(
        "role.editor",
        Ent::User(bob.clone()),
        Ent::Project(pb.clone()),
    );
    h.link(
        "role.viewer",
        Ent::User(carol.clone()),
        Ent::Project(pa.clone()),
    );
    let (a, b, c) = (
        As::Bearer(h.token(&alice)),
        As::Bearer(h.token(&bob)),
        As::Bearer(h.token(&carol)),
    );

    let (s, vm, _) = h.call("POST", "/vms", Some(vm_body("v1", "pa")), &a).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let vm = vm_of(&vm);
    assert_eq!(vm["project"], pa);
    let id = vm["id"].as_str().unwrap();

    // The stored record (host paths, PIDs) is for host readers only.
    let (s, _, _) = h
        .call("GET", &format!("/vms/{id}?view=full"), None, &c)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let aud = h.user("aud");
    h.link("role.auditor", Ent::User(aud.clone()), Ent::Cluster);
    let (s, full, _) = h
        .call(
            "GET",
            &format!("/vms/{id}?view=full"),
            None,
            &As::Bearer(h.token(&aud)),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{full}");
    assert_eq!(full["spec"]["power"], "stopped", "{full}");

    // Another project's editor can't see it at all.
    let (s, _, _) = h.call("GET", &format!("/vms/{id}"), None, &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = h.call("POST", &format!("/vms/{id}/start"), None, &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, list, _) = h.call("GET", "/vms", None, &b).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    // `{vms: [...]}`; proto3 JSON leaves an empty list out.
    assert!(list.is_object(), "{list}");
    assert_eq!(list["vms"].as_array().map_or(0, |l| l.len()), 0, "{list}");
    // Nor create in a project it has no role in: a project it can't read
    // answers as a missing one (spec/11-security.md §7.4).
    let (s, _, _) = h.call("POST", "/vms", Some(vm_body("v2", "pa")), &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // A viewer sees it but can't operate it.
    let (s, _, _) = h.call("GET", &format!("/vms/{id}"), None, &c).await;
    assert_eq!(s, StatusCode::OK);
    let (s, v, _) = h.call("POST", &format!("/vms/{id}/start"), None, &c).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, _, _) = h
        .call("POST", &format!("/vms/{id}/console/ticket"), None, &c)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Same VM name is fine in another project.
    h.link("grant.host-paths", Ent::User(bob.clone()), Ent::Cluster);
    let (s, v, _) = h.call("POST", "/vms", Some(vm_body("v1", "pb")), &b).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    // Credentials are per project too.
    let cred = json!({"username": "ops", "project": "pa", "ssh_authorized_keys": ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl ops@host"]});
    let (s, v, _) = h.call("POST", "/credentials", Some(cred), &a).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, _, _) = h.call("GET", "/credentials/ops?project=pa", None, &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, list, _) = h.call("GET", "/credentials", None, &b).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    // `{credentials: [...]}`; proto3 JSON leaves an empty list out.
    assert!(list.is_object(), "{list}");
    assert_eq!(
        list["credentials"].as_array().map_or(0, |l| l.len()),
        0,
        "{list}"
    );
    // A VM can't use another project's credential.
    let mut body = vm_body("v3", "pb");
    body["credential"] = json!("ops");
    let (s, _, _) = h.call("POST", "/vms", Some(body), &b).await;
    assert!(s.is_client_error());
}

/// Members of a project are listed with their names, for callers who may
/// read the project's links but not list users (spec/07-web-ui.md).
#[tokio::test]
async fn project_members_are_listed_with_names() {
    let h = harness();
    let pa = h.project("pa");
    let (alice, bob) = (h.user("alice"), h.user("bob"));
    h.link(
        "role.owner",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    h.link(
        "role.viewer",
        Ent::User(bob.clone()),
        Ent::Project(pa.clone()),
    );
    let v = As::Bearer(h.token(&bob));
    let (s, _, _) = h.call("GET", "/users", None, &v).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a viewer can't list users");
    let (s, body, _) = h
        .call("GET", &format!("/projects/{pa}/bindings"), None, &v)
        .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let mut names: Vec<(String, String)> = body["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["principal"]["id"].as_str().unwrap().to_string(),
                b["principal_name"].as_str().unwrap_or("-").to_string(),
            )
        })
        .collect();
    names.sort();
    let mut want = vec![(alice, "alice".to_string()), (bob, "bob".to_string())];
    want.sort();
    assert_eq!(names, want);
    // Nothing else about the user comes with the link.
    assert!(
        body[0].get("email").is_none() && body[0]["principal"].get("email").is_none(),
        "{body}"
    );
}

/// Who may create a VM may give it a seed of their own, uploaded, without
/// the host paths' grant (spec/39-vm-folders.md D14). On a standalone host
/// with no home for VM folders it is kept next to the database.
#[tokio::test]
async fn a_seed_is_uploaded_without_the_host_paths_grant() {
    use base64::Engine;
    let h = harness();
    let pa = h.project("pa");
    let alice = h.user("alice");
    h.link(
        "role.owner",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    let a = As::Bearer(h.token(&alice));
    // A kernel image and a disk: nothing here names a host path.
    let m = &h.app.manager;
    let kernel = m.images().kernel_path("k0");
    std::fs::create_dir_all(kernel.parent().unwrap()).unwrap();
    std::fs::write(&kernel, "k").unwrap();
    let sha = "0".repeat(64);
    let img = json!({
        "id": "k0", "name": "k0", "kind": "kernel",
        "source": { "kind": "url", "url": "http://example.invalid/k", "expected_sha256": sha },
        "status": { "state": "ready" }, "format": "raw", "virtual_size_bytes": 1,
        "file_size_bytes": 1, "sha256": sha, "arch": std::env::consts::ARCH, "created_at": 1,
    });
    m.__put_image_for_tests(&serde_json::from_value(img).unwrap());
    let disk = json!({"name": "d", "project": "pa", "size_gib": 1});
    let (s, v, _) = h.call("POST", "/disks", Some(disk), &a).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    let body = |seed: &[u8]| {
        json!({ "name": "v", "project": "pa", "vcpu_count": 1, "mem_size_mib": 128,
                "kernel": "k0", "root_disk": "d", "cloud_init_seed": b64(seed) })
    };
    let mut both = body(b"seed");
    both["cloud_init_path"] = json!("/srv/seed.img");
    let (s, v, _) = h.call("POST", "/vms", Some(both), &a).await;
    assert!(s.is_client_error(), "{s} {v}");
    let (s, v, _) = h.call("POST", "/vms", Some(body(b"")), &a).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");

    let (s, v, _) = h.call("POST", "/vms", Some(body(b"my seed")), &a).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["vm"]["own_seed"], true, "{v}");
    let vm = m.get_vm(v["vm"]["id"].as_str().unwrap()).await.unwrap();
    let seed = vm.spec.config.cloud_init_path.clone().unwrap();
    assert_eq!(std::fs::read(&seed).unwrap(), b"my seed");
    assert!(!vm.spec.config.generates_seed());
    assert_eq!(vm.spec.folder.unwrap().datastore, "local");
}

#[tokio::test]
async fn host_paths_need_a_grant() {
    let h = harness();
    let pa = h.project("pa");
    let alice = h.user("alice");
    h.link(
        "role.owner",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    let a = As::Bearer(h.token(&alice));
    let (s, v, _) = h.call("POST", "/vms", Some(vm_body("v", "pa")), &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("useHostPath"),
        "{v}"
    );
    // VFIO paths must be PCI devices, and need a grant.
    let mut body = vm_body("v", "pa");
    body["vfio_devices"] = json!(["/dev/sda"]);
    h.link("grant.host-paths", Ent::User(alice.clone()), Ent::Cluster);
    let (s, _, _) = h.call("POST", "/vms", Some(body.clone()), &a).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    body["vfio_devices"] = json!(["/sys/bus/pci/devices/0000:41:00.0"]);
    let (s, v, _) = h.call("POST", "/vms", Some(body), &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
}

#[tokio::test]
async fn quotas_are_enforced_and_system_admin_may_exceed() {
    let h = harness();
    let pa = h.project("pa");
    let (owner, admin) = (h.user("owner"), h.user("admin"));
    h.link(
        "role.owner",
        Ent::User(owner.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("grant.host-paths", Ent::User(owner.clone()), Ent::Cluster);
    h.link("role.system-admin", Ent::User(admin.clone()), Ent::Cluster);
    let (o, a) = (As::Bearer(h.token(&owner)), As::Bearer(h.token(&admin)));

    let (s, _, _) = h
        .call(
            "PATCH",
            &format!("/projects/{pa}"),
            Some(json!({"quotas": {"vms": 1}})),
            &o,
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "owners don't set quotas");
    let (s, v, _) = h
        .call(
            "PATCH",
            &format!("/projects/{pa}"),
            Some(json!({"quotas": {"vms": 1}})),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    let (s, _, _) = h.call("POST", "/vms", Some(vm_body("v1", "pa")), &o).await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, v, _) = h.call("POST", "/vms", Some(vm_body("v2", "pa")), &o).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"], "quota_exceeded");
    assert_eq!(v["details"]["quota"][0]["resource"], "vms");

    let (s, v, _) = h.call("POST", "/vms", Some(vm_body("v3", "pa")), &a).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (_, project, _) = h.call("GET", &format!("/projects/{pa}"), None, &a).await;
    assert_eq!(project["project"]["usage"]["vms"], 2);
    // The overrun is audited.
    let entries = h
        .app
        .auth
        .store
        .audit(0, 100, |e| e.action == "createVm")
        .unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.details.get("quota_exceeded").is_some()),
        "{entries:#?}"
    );
}

#[tokio::test]
async fn host_network_changes_need_a_recent_login() {
    let h = harness();
    let n = h.user("net");
    h.link("role.net-admin", Ent::User(n.clone()), Ent::Cluster);
    let fresh = h.session(&n);
    let As::Cookie(cookie, csrf, origin) = fresh.clone() else {
        unreachable!()
    };
    let hash = auth::sha256_hex(cookie.as_bytes());
    let mut s = h.app.auth.store.session(&hash).unwrap().unwrap();
    s.authenticated_at -= 700;
    h.app.auth.store.put_session(&hash, &s).unwrap();
    let stale = As::Cookie(cookie, csrf, origin);
    let body = json!({"profile": "OVS_PROFILE_KERNEL"});
    let (st, v, _) = h
        .call("POST", "/ovs/install", Some(body.clone()), &stale)
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "{v}");
    assert_eq!(v["error"], "reauth_required");
    // Non-critical host-network reads don't need it.
    let (st, _, _) = h.call("GET", "/ovs/status", None, &stale).await;
    assert_eq!(st, StatusCode::OK);
    // A fresh login passes authorization (netd itself isn't running here).
    let fresh = h.session(&n);
    let (st, v, _) = h.call("POST", "/ovs/install", Some(body), &fresh).await;
    assert!(
        st != StatusCode::UNAUTHORIZED && st != StatusCode::FORBIDDEN,
        "{st} {v}"
    );
}

/// From glidex-ui on ui.sock, an Origin equal to `https://` +
/// `X-Forwarded-Host` passes without being listed: the UI already checked
/// that Host (spec/21-tailscale-tls.md T7). Over TCP, from another peer, over
/// plain HTTP or for a different host it doesn't.
#[tokio::test]
async fn ui_peer_same_origin_from_forwarded_host() {
    let me = nix::unistd::getuid().as_raw();
    let h = harness_with(|c| {
        c.ui_user = nix::unistd::User::from_uid(nix::unistd::getuid())
            .unwrap()
            .unwrap()
            .name;
    });
    h.project("pa");
    let u = h.user("u");
    h.link(
        "role.editor",
        Ent::User(u.clone()),
        Ent::Project(h.project("pb")),
    );
    let As::Cookie(cookie, Some(csrf), _) = h.session(&u) else {
        unreachable!()
    };
    let n = std::sync::atomic::AtomicUsize::new(0);
    let post = |ui: Option<u32>, origin: &str, host: &str, proto: &str| {
        let i = n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut b = Request::builder()
            .method("POST")
            .uri("/credentials")
            .header(
                header::COOKIE,
                format!("{}={}", auth::SESSION_COOKIE, cookie),
            )
            .header(auth::CSRF_HEADER, &csrf)
            .header(header::ORIGIN, origin)
            .header("x-forwarded-host", host)
            .header("x-forwarded-proto", proto)
            .header("x-forwarded-for", "100.64.0.7")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(uid) = ui {
            b = b.extension(Listener::Ui).extension(PeerUid(uid));
        }
        let req = b
            .body(Body::from(
                json!({"username": format!("c{i}"), "project": "pb", "password": "long-enough-password"})
                    .to_string(),
            ))
            .unwrap();
        let router = h.router.clone();
        async move {
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, v["error"].as_str().map(String::from))
        }
    };
    const TS: &str = "https://node.tail.ts.net:5173";
    let (s, e) = post(Some(me), TS, "node.tail.ts.net:5173", "https").await;
    assert_eq!(s, StatusCode::CREATED, "{e:?}");
    let (s, e) = post(
        Some(me),
        "https://NODE.tail.ts.net:5173",
        "node.tail.ts.net:5173",
        "https",
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{e:?}");

    let refused = Some("origin_not_allowed".to_string());
    // A different host than the one the UI checked.
    assert_eq!(
        post(
            Some(me),
            "https://evil.example:5173",
            "node.tail.ts.net:5173",
            "https"
        )
        .await,
        (StatusCode::FORBIDDEN, refused.clone())
    );
    // Another port.
    assert_eq!(
        post(
            Some(me),
            "https://node.tail.ts.net:5174",
            "node.tail.ts.net:5173",
            "https"
        )
        .await,
        (StatusCode::FORBIDDEN, refused.clone())
    );
    // Plain HTTP at the UI.
    assert_eq!(
        post(
            Some(me),
            "http://node.tail.ts.net:5173",
            "node.tail.ts.net:5173",
            "http"
        )
        .await,
        (StatusCode::FORBIDDEN, refused.clone())
    );
    // Over TCP the forwarded headers mean nothing.
    assert_eq!(
        post(None, TS, "node.tail.ts.net:5173", "https").await,
        (StatusCode::FORBIDDEN, refused.clone())
    );
    // ui.sock, but not the UI's user.
    assert_eq!(
        post(
            Some(me.wrapping_add(1)),
            TS,
            "node.tail.ts.net:5173",
            "https"
        )
        .await,
        (StatusCode::FORBIDDEN, refused)
    );
}

#[tokio::test]
async fn cookie_writes_need_csrf_and_origin() {
    let h = harness();
    let pa = h.project("pa");
    let u = h.user("u");
    h.link(
        "role.editor",
        Ent::User(u.clone()),
        Ent::Project(pa.clone()),
    );
    let As::Cookie(cookie, csrf, _) = h.session(&u) else {
        unreachable!()
    };
    let cred =
        |n: &str| json!({"username": n, "project": "pa", "password": "long-enough-password"});

    let (s, v, _) = h
        .call(
            "POST",
            "/credentials",
            Some(cred("a")),
            &As::Cookie(cookie.clone(), None, Some(ORIGIN)),
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("csrf_failed"))
    );
    let (s, _, _) = h
        .call(
            "POST",
            "/credentials",
            Some(cred("a")),
            &As::Cookie(cookie.clone(), csrf.clone(), None),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a cookie write needs an Origin");
    let (s, v, _) = h
        .call(
            "POST",
            "/credentials",
            Some(cred("a")),
            &As::Cookie(cookie.clone(), Some("wrong".into()), Some(ORIGIN)),
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("csrf_failed"))
    );
    let (s, v, _) = h
        .call(
            "POST",
            "/credentials",
            Some(cred("a")),
            &As::Cookie(cookie.clone(), csrf.clone(), Some("https://evil.example")),
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("origin_not_allowed"))
    );
    let (s, v, _) = h
        .call(
            "POST",
            "/credentials",
            Some(cred("a")),
            &As::Cookie(cookie.clone(), csrf.clone(), Some(ORIGIN)),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    // Reads need neither.
    let (s, _, _) = h
        .call("GET", "/credentials", None, &As::Cookie(cookie, None, None))
        .await;
    assert_eq!(s, StatusCode::OK);
    // A foreign Origin is refused for bearer writes too; no Origin is fine.
    let t = h.token(&u);
    let (s, _, _) = h
        .call(
            "POST",
            "/credentials",
            Some(cred("b")),
            &As::Bearer(t.clone()),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
}

#[tokio::test]
async fn tokens_are_capped_by_their_links_and_owner() {
    let h = harness();
    let pa = h.project("pa");
    let u = h.user("u");
    h.link(
        "role.editor",
        Ent::User(u.clone()),
        Ent::Project(pa.clone()),
    );
    let session = h.session(&u);
    let (s, v, _) = h
        .call(
            "POST",
            "/tokens",
            Some(json!({"name": "ro", "roles": [{"role": "role.viewer", "project": "pa"}]})),
            &session,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let secret = v["token"].as_str().unwrap().to_string();
    assert!(secret.starts_with("gxt_"));
    let ro = As::Bearer(secret.clone());
    let (s, _, _) = h.call("GET", "/credentials?project=pa", None, &ro).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, _) = h
        .call(
            "POST",
            "/credentials",
            Some(json!({"username": "x", "project": "pa", "password": "long-enough-password"})),
            &ro,
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Tokens don't mint tokens.
    let (s, _, _) = h
        .call("POST", "/tokens", Some(json!({"name": "x"})), &ro)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Listed (without the secret), then revoked.
    let (_, list, _) = h.call("GET", "/tokens", None, &session).await;
    assert_eq!(list["tokens"].as_array().unwrap().len(), 1);
    assert!(!list.to_string().contains(&secret));
    let id = list["tokens"][0]["id"].as_str().unwrap();
    let (s, _, _) = h
        .call("DELETE", &format!("/tokens/{id}"), None, &session)
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _, _) = h.call("GET", "/credentials?project=pa", None, &ro).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // Service accounts need project.members.
    let (s, _, _) = h
        .call(
            "POST",
            "/tokens",
            Some(json!({"name": "ci", "kind": "TOKEN_KIND_SERVICE_ACCOUNT", "project": "pa"})),
            &session,
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    h.link("role.owner", Ent::User(u.clone()), Ent::Project(pa.clone()));
    let (s, v, _) = h
        .call("POST", "/tokens", Some(json!({"name": "ci", "kind": "TOKEN_KIND_SERVICE_ACCOUNT", "project": "pa", "roles": [{"role": "role.operator"}]})), &session)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let sa = As::Bearer(v["token"].as_str().unwrap().into());
    let (s, _, _) = h.call("GET", "/vms", None, &sa).await;
    assert_eq!(s, StatusCode::OK);
}

fn my_group() -> String {
    nix::unistd::Group::from_gid(nix::unistd::getgid())
        .unwrap()
        .unwrap()
        .name
}

#[tokio::test]
async fn site_policies_api_and_break_glass() {
    let g = my_group();
    let h = harness_with(|c| {
        c.admin_group = g.clone();
        c.users_group = g.clone();
    });
    let pa = h.project("pa");
    let (admin, alice) = (h.user("admin"), h.user("alice"));
    h.link("role.system-admin", Ent::User(admin.clone()), Ent::Cluster);
    h.link(
        "role.viewer",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    let a = h.session(&admin);
    let al = As::Bearer(h.token(&alice));

    let forbid_read = "@id(\"site.no-read\")\nforbid (principal, action == Glidex::Action::\"readProject\", resource);";
    let (s, v, _) = h
        .call(
            "PUT",
            "/authz/policies/site.no-read",
            Some(json!({"text": forbid_read, "version": 1})),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "creating needs version 0: {v}");
    let (s, v, _) = h.call("PUT", "/authz/policies/site.no-read", Some(json!({"text": "@id(\"site.no-read\") permit(principal, action == Glidex::Action::\"nope\", resource);", "version": 0})), &a).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_policy")),
        "{v}"
    );
    let (s, _, _) = h.call("PUT", "/authz/policies/base.mine", Some(json!({"text": "@id(\"base.mine\") permit(principal, action, resource);", "version": 0})), &a).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // Simulate before saving: the candidate denies, the current set allows.
    let sim = json!({
        "changes": [{"id": "site.no-read", "text": forbid_read}],
        "requests": [{"principal": {"type": "User", "id": alice}, "action": "readProject", "resource": {"type": "Project", "id": pa}}],
    });
    let (s, v, _) = h.call("POST", "/authz/simulate", Some(sim), &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["results"][0]["current"]["allowed"], true);
    assert_eq!(v["results"][0]["candidate"]["allowed"], false);
    assert!(
        v["results"][0]["candidate"]["policies"]
            .to_string()
            .contains("site.no-read")
    );

    let (s, v, _) = h
        .call(
            "PUT",
            "/authz/policies/site.no-read",
            Some(json!({"text": forbid_read, "version": 0})),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["policy"]["version"], "1", "64-bit: a string");
    let (s, _, _) = h.call("GET", &format!("/projects/{pa}"), None, &al).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "the site forbid applies");
    let (s, _, _) = h
        .call(
            "PUT",
            "/authz/policies/site.no-read",
            Some(json!({"text": forbid_read, "version": 0})),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "stale version");

    // A policy that would stop the admin from managing policies is refused.
    let lockout = "@id(\"site.lockout\")\nforbid (principal, action == Glidex::Action::\"writePolicy\", resource);";
    let (s, v, _) = h
        .call(
            "PUT",
            "/authz/policies/site.lockout",
            Some(json!({"text": lockout, "version": 0})),
            &a,
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::CONFLICT, Some("would_lock_out")),
        "{v}"
    );

    // Break-glass on api.sock ignores site policies, so it can recover.
    let me = nix::unistd::getuid().as_raw();
    let (s, v, _) = h.call("GET", "/auth/whoami", None, &As::Peer(me)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["break_glass"], true);
    assert_eq!(v["method"], "peer");
    let (s, _, _) = h
        .call("GET", &format!("/projects/{pa}"), None, &As::Peer(me))
        .await;
    assert_eq!(s, StatusCode::OK);
    let (_, hist, _) = h
        .call(
            "GET",
            "/authz/policies/site.no-read/versions",
            None,
            &As::Peer(me),
        )
        .await;
    assert_eq!(hist["versions"].as_array().unwrap().len(), 1);
    let (s, _, _) = h
        .call(
            "DELETE",
            "/authz/policies/site.no-read?version=1",
            None,
            &As::Peer(me),
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _, _) = h.call("GET", &format!("/projects/{pa}"), None, &al).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn peer_identity_requires_the_glidex_groups() {
    let h = harness_with(|c| {
        c.users_group = "no-such-group-xyz".into();
        c.admin_group = "no-such-group-abc".into();
    });
    let me = nix::unistd::getuid().as_raw();
    let (s, v, _) = h.call("GET", "/auth/whoami", None, &As::Peer(me)).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let g = my_group();
    // Independent of whether this host's user is in glidex-admin.
    let h = harness_with(|c| {
        c.users_group = g.clone();
        c.admin_group = "no-such-group-abc".into();
    });
    let (s, v, _) = h.call("GET", "/auth/whoami", None, &As::Peer(me)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["break_glass"], false);
    assert!(v["teams"].to_string().contains(&format!("unix:{}", g)));
    // A local user can open a browser session for themselves.
    let (s, v, _) = h.call("POST", "/auth/session", None, &As::Peer(me)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let cookie = As::Cookie(v["cookie"].as_str().unwrap().into(), None, None);
    let (s, v, _) = h.call("GET", "/auth/whoami", None, &cookie).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["method"], "pam");
}

#[tokio::test]
async fn audit_records_decisions_without_secrets() {
    let h = harness();
    let pa = h.project("pa");
    let (u, aud) = (h.user("u"), h.user("aud"));
    h.link(
        "role.editor",
        Ent::User(u.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("role.auditor", Ent::User(aud.clone()), Ent::Cluster);
    let t = h.token(&u);
    let ut = As::Bearer(t.clone());
    let pw = "super-secret-password-123";
    h.call(
        "POST",
        "/credentials",
        Some(json!({"username": "x", "project": "pa", "password": pw})),
        &ut,
    )
    .await;
    h.call("DELETE", &format!("/projects/{pa}"), None, &ut)
        .await;
    let (s, v, _) = h
        .call("GET", "/audit", None, &As::Bearer(h.token(&aud)))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let text = v.to_string();
    assert!(
        !text.contains(pw) && !text.contains(&t),
        "no secrets in the audit log"
    );
    let created = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "createCredential")
        .unwrap();
    assert_eq!(created["result"], "ok");
    assert_eq!(created["project"], pa);
    assert!(
        created["policies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().unwrap().starts_with("link."))
    );
    let denied = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "deleteProject")
        .unwrap();
    assert_eq!(denied["result"], "denied");
    // An editor can't read the audit log.
    let (s, _, _) = h.call("GET", "/audit", None, &ut).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

/// Usage is tenant data (spec/13-metering.md §10): a viewer reads their own
/// project's usage, another project's is not found, host auditors read
/// everything, and a CSV export is audited although it is a read.
#[tokio::test]
async fn usage_is_project_scoped_and_exports_are_audited() {
    use glidex_control_plane::metering::{Origin, Subject, SubjectKind};
    let h = harness();
    h.app
        .manager
        .start_metering(&Config::default().metering)
        .unwrap();
    let (pa, pb) = (h.project("pa"), h.project("pb"));
    let meter = h.app.manager.meter().unwrap();
    // The samples below, from a minute ago, must fall in one UTC day:
    // `GET /usage` is per day by default, and samples either side of
    // midnight would give the project two rows (#813).
    let mut now = glidex_control_plane::metering::now_ms();
    let into_day = now % 86_400_000;
    if into_day < 90_000 {
        tokio::time::sleep(std::time::Duration::from_millis(90_000 - into_day)).await;
        now = glidex_control_plane::metering::now_ms();
    }
    let mut r = meter.ledger().begin_round(now).unwrap();
    for (p, id) in [(&pa, "vm-a"), (&pb, "vm-b")] {
        let s = Subject::new(SubjectKind::Vm, id, id, Some(p.clone()));
        r.counter(&s, "cpu.used", "i1", 0, now - 60_000, Origin::Unknown)
            .unwrap();
        r.counter(
            &s,
            "cpu.used",
            "i1",
            3_600_000_000,
            now - 30_000,
            Origin::Unknown,
        )
        .unwrap();
    }
    meter.ledger().commit(r).unwrap();

    let (viewer, aud, nobody) = (h.user("viewer"), h.user("aud"), h.user("nobody"));
    h.link(
        "role.viewer",
        Ent::User(viewer.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("role.auditor", Ent::User(aud.clone()), Ent::Cluster);
    let (v, a, n) = (
        As::Bearer(h.token(&viewer)),
        As::Bearer(h.token(&aud)),
        As::Bearer(h.token(&nobody)),
    );

    let ids = |body: &Value| -> Vec<String> {
        body["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["project"]["id"].as_str().unwrap().to_string())
            .collect()
    };
    let (s, body, _) = h
        .call("GET", "/usage?project=pa&granularity=month", None, &v)
        .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(ids(&body), vec![pa.clone()]);
    assert_eq!(body["rows"][0]["project"]["name"], "pa");
    // The proto shape (spec/18-grpc.md §9.1): enums by name, uint64 as strings.
    assert_eq!(body["granularity"], "GRANULARITY_MONTH", "{body}");
    assert_eq!(body["group_by"], json!(["GROUP_KEY_PROJECT"]), "{body}");
    assert_eq!(body["rows"][0]["meters"]["cpu.used"]["raw"], "3600000000");
    assert_eq!(body["rows"][0]["meters"]["cpu.used"]["value"], 1.0);
    assert_eq!(body["rows"][0]["meters"]["cpu.used"]["unit"], "core-hours");
    // The proto enum names are accepted in the query too.
    let (s, body, _) = h
        .call(
            "GET",
            "/usage?project=pa&granularity=GRANULARITY_MONTH&group_by=GROUP_KEY_VM",
            None,
            &v,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["rows"][0]["vm"]["id"], "vm-a", "{body}");
    // Without ?project: only the caller's own.
    let (_, body, _) = h.call("GET", "/usage", None, &v).await;
    assert_eq!(ids(&body), vec![pa.clone()]);
    // Another project: not found, by both routes.
    let (s, _, _) = h.call("GET", "/usage?project=pb", None, &v).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = h
        .call("GET", &format!("/projects/{pb}/usage"), None, &v)
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // No links at all: forbidden.
    let (s, _, _) = h.call("GET", "/usage", None, &n).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Host auditor: every project.
    let (s, body, _) = h.call("GET", "/usage", None, &a).await;
    assert_eq!(s, StatusCode::OK);
    let mut all = ids(&body);
    all.sort();
    let mut want = vec![pa.clone(), pb.clone()];
    want.sort();
    assert_eq!(all, want);
    // CSV: raw values, and an audit entry for the export.
    let (s, _, headers) = h
        .call("GET", "/usage?project=pa&format=csv", None, &v)
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/csv")
    );
    let (_, log, _) = h.call("GET", "/audit", None, &a).await;
    // `{entries}` once the access family is ported, a bare list before.
    let log = if log["entries"].is_array() {
        log["entries"].clone()
    } else {
        log
    };
    let export = log
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "readUsage" && e["details"]["export"] == "csv")
        .expect("export audited");
    assert_eq!(
        (export["result"].as_str(), export["project"].as_str()),
        (Some("ok"), Some(pa.as_str()))
    );
    // The denied request of the user without links is audited too.
    assert!(
        log.as_array()
            .unwrap()
            .iter()
            .any(|e| e["action"] == "readUsage" && e["result"] == "denied")
    );
    // Bad ranges.
    let (s, body, _) = h
        .call(
            "GET",
            "/usage?from=2020-01-01T00:00:00Z&to=2026-01-01T00:00:00Z",
            None,
            &a,
        )
        .await;
    assert_eq!(
        (s, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("range_too_large"))
    );

    // Bandwidth (§9.3): 10 Mbps for 10 minutes on a NIC in each project.
    let t0 = now / 300_000 * 300_000 - 900_000;
    let mut r = meter.ledger().begin_round(t0 + 600_000).unwrap();
    for (p, id) in [(&pa, "vm-a"), (&pb, "vm-b")] {
        let mut nic = Subject::new(
            SubjectKind::Nic,
            format!("{id}.0"),
            format!("{id}/nic0"),
            Some(p.clone()),
        );
        nic.vm_id = Some(id.to_string());
        r.counter(&nic, "net.rx_bytes", "port", 0, t0, Origin::Unknown)
            .unwrap();
        for i in 1..=20u64 {
            r.counter(
                &nic,
                "net.rx_bytes",
                "port",
                i * 37_500_000,
                t0 + i * 30_000,
                Origin::Unknown,
            )
            .unwrap();
        }
    }
    meter.ledger().commit(r).unwrap();
    let (s, body, _) = h
        .call("GET", "/usage/bandwidth?project=pa&group_by=vm", None, &v)
        .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let rows = body["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["vm"]["id"], "vm-a");
    assert_eq!(rows[0]["p95"]["rx_mbps"], 10.0);
    assert_eq!(rows[0]["slots"]["counted"], 2);
    let (s, _, _) = h.call("GET", "/usage/bandwidth?project=pb", None, &v).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (_, body, _) = h
        .call("GET", "/usage/bandwidth?group_by=project", None, &a)
        .await;
    assert_eq!(
        body["rows"].as_array().unwrap().len(),
        2,
        "auditor sees both projects"
    );
    let (s, _, headers) = h
        .call("GET", "/usage/bandwidth?project=pa&format=csv", None, &v)
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/csv")
    );
    let (s, body, _) = h.call("GET", "/usage/disk-io?group_by=nic", None, &a).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
    // Months in another whole-hour zone (`tz=`, §15.6); half-hour zones are refused.
    let (s, body, _) = h
        .call("GET", "/usage/bandwidth?project=pa&tz=%2B07:00", None, &v)
        .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let (s, body, _) = h
        .call("GET", "/usage/disk-io?project=pa&tz=%2B05:30", None, &v)
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");

    // CPU and memory (§8.7), from the VMs' cpu.used slots above.
    let (s, body, _) = h
        .call("GET", "/usage/compute?project=pa&group_by=vm", None, &v)
        .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let rows = body["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["vm"]["id"], "vm-a");
    assert!(
        rows[0]["p95"]["cpu_cores"].as_f64().unwrap() > 0.0,
        "{body}"
    );
    assert!(
        rows[0]["p95"]["cpu_percent"].is_null(),
        "no allocation recorded: no utilization"
    );
    let (s, _, _) = h.call("GET", "/usage/compute?project=pb", None, &v).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (_, body, _) = h
        .call("GET", "/usage/compute?group_by=project", None, &a)
        .await;
    assert_eq!(
        body["rows"].as_array().unwrap().len(),
        2,
        "auditor sees both projects"
    );
    let (s, _, _) = h.call("GET", "/usage/compute", None, &n).await;
    assert_ne!(s, StatusCode::OK, "no role, no usage");
    let (s, body, _) = h
        .call("GET", "/usage/compute?group_by=disk", None, &a)
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
}

// ---- PAM through an in-process glidex-authd -------------------------------

mod pam {
    use glidex_authd::authenticator::{Account, Accounts, AuthFailure, Authenticator};
    use std::collections::HashMap;

    pub struct FakePam;
    impl Authenticator for FakePam {
        fn authenticate(
            &self,
            _service: &str,
            user: &str,
            password: &str,
        ) -> Result<(), AuthFailure> {
            if password == format!("{}-password", user) {
                Ok(())
            } else {
                Err(AuthFailure::Denied("bad".into()))
            }
        }
    }

    pub struct FakeKeys;
    impl glidex_authd::keys::KeyReader for FakeKeys {
        fn public_keys(&self, user: &str) -> Result<Vec<String>, String> {
            Ok(vec![format!(
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoq {}@laptop",
                user
            )])
        }
    }

    pub struct FakeAccounts(pub HashMap<String, Account>);
    impl Accounts for FakeAccounts {
        fn lookup(&self, user: &str) -> Option<Account> {
            self.0.get(user).cloned()
        }
    }
}

#[tokio::test]
async fn pam_login_provisions_on_first_login() {
    use glidex_authd::authenticator::Account;
    let dir = TempDir::new().unwrap();
    let sock = dir.path().join("auth.sock");
    let accounts = [
        ("alice", vec!["alice", "glidex-users", "lab-unix"]),
        ("mallory", vec!["mallory", "staff"]),
    ]
    .into_iter()
    .map(|(n, g)| {
        (
            n.to_string(),
            Account {
                uid: 1000,
                groups: g.into_iter().map(String::from).collect(),
            },
        )
    })
    .collect();
    let cfg = glidex_authd::config::Config {
        failure_delay: std::time::Duration::from_millis(1),
        ..Default::default()
    };
    let authd = Arc::new(
        glidex_authd::server::Authd::new(
            cfg,
            Some(nix::unistd::getuid().as_raw()),
            Arc::new(pam::FakePam),
            Arc::new(pam::FakeAccounts(accounts)),
        )
        .with_key_reader(Arc::new(pam::FakeKeys)),
    );
    let l = glidex_authd::server::bind(&sock, 0o600, None).unwrap();
    std::thread::spawn(move || authd.serve(l));

    let h = harness_with(|c| {
        c.auth.pam.authd_socket = sock.clone();
        c.auth
            .pam
            .group_teams
            .insert("lab-unix".into(), "lab".into());
    });
    h.app
        .auth
        .store
        .put_team(&auth::store::Team {
            id: "team-lab".into(),
            directory_id: "local".into(),
            name: "lab".into(),
            members: vec![],
            created_at: 0,
            managed: None,
        })
        .unwrap();
    let login = |u: &str, p: &str| json!({"method": "pam", "username": u, "password": p});
    let (s, v, _) = h
        .call(
            "POST",
            "/auth/login",
            Some(login("alice", "wrong")),
            &As::Nobody,
        )
        .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("login_failed"))
    );
    let (s, _, _) = h
        .call(
            "POST",
            "/auth/login",
            Some(login("mallory", "mallory-password")),
            &As::Nobody,
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "not in glidex-users");
    let (s, v, headers) = h
        .call(
            "POST",
            "/auth/login",
            Some(login("alice", "alice-password")),
            &As::Nobody,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let set_cookie = headers
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"),
        "{set_cookie}"
    );
    let cookie = set_cookie
        .split(';')
        .next()
        .unwrap()
        .split_once('=')
        .unwrap()
        .1
        .to_string();
    let csrf = v["csrf"].as_str().unwrap().to_string();
    let me = As::Cookie(cookie.clone(), Some(csrf.clone()), Some(ORIGIN));
    let (_, who, _) = h.call("GET", "/auth/whoami", None, &me).await;
    assert_eq!(who["user"]["display_name"], "alice");
    assert_eq!(who["teams"], json!(["team-lab"]), "group_teams synced");
    // Their own public keys, for prefilling a guest credential.
    let (s, keys, _) = h.call("GET", "/users/me/ssh-keys", None, &me).await;
    assert_eq!(s, StatusCode::OK, "{keys}");
    assert_eq!(keys["available"], true);
    assert_eq!(keys["username"], "alice");
    assert_eq!(
        keys["keys"],
        json!(["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoq alice@laptop"])
    );
    // A user without a local account (e.g. SSO only) gets a reason instead.
    let sso = h
        .app
        .auth
        .store
        .user_for_identity("oidc:https://idp", "s1", "Sam", None, true)
        .unwrap()
        .unwrap();
    let (_, keys, _) = h
        .call(
            "GET",
            "/users/me/ssh-keys",
            None,
            &As::Bearer(h.token(&sso.id)),
        )
        .await;
    assert_eq!(keys["available"], false);
    assert!(keys["reason"].as_str().unwrap().contains("paste"));
    // New users have no rights yet.
    let (_, projects, _) = h.call("GET", "/projects", None, &me).await;
    assert!(projects.get("projects").is_none(), "{projects}");
    // Logout ends the session.
    let (s, _, _) = h.call("POST", "/auth/logout", None, &me).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _, _) = h.call("GET", "/auth/whoami", None, &me).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // Login events are audited, never with the password.
    let entries = h
        .app
        .auth
        .store
        .audit(0, 100, |e| e.action == "login")
        .unwrap();
    assert!(
        entries.iter().any(|e| e.result == "ok") && entries.iter().any(|e| e.result == "denied")
    );
    assert!(
        !serde_json::to_string(&entries)
            .unwrap()
            .contains("alice-password")
    );
}

#[tokio::test]
async fn pam_login_without_jit_needs_a_provisioned_user() {
    use glidex_authd::authenticator::Account;
    let dir = TempDir::new().unwrap();
    let sock = dir.path().join("auth.sock");
    let accounts = [(
        "bob".to_string(),
        Account {
            uid: 1,
            groups: vec!["glidex-users".into()],
        },
    )]
    .into_iter()
    .collect();
    let cfg = glidex_authd::config::Config {
        failure_delay: std::time::Duration::from_millis(1),
        ..Default::default()
    };
    let authd = Arc::new(glidex_authd::server::Authd::new(
        cfg,
        Some(nix::unistd::getuid().as_raw()),
        Arc::new(pam::FakePam),
        Arc::new(pam::FakeAccounts(accounts)),
    ));
    let l = glidex_authd::server::bind(&sock, 0o600, None).unwrap();
    std::thread::spawn(move || authd.serve(l));
    let h = harness_with(|c| {
        c.auth.pam.authd_socket = sock.clone();
        c.auth.pam.jit = false;
    });
    let body = json!({"username": "bob", "password": "bob-password"});
    let (s, _, _) = h
        .call("POST", "/auth/login", Some(body.clone()), &As::Nobody)
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    h.user("bob");
    let (s, _, _) = h.call("POST", "/auth/login", Some(body), &As::Nobody).await;
    assert_eq!(s, StatusCode::OK);
}

fn fake_authd(dir: &TempDir) -> std::path::PathBuf {
    use glidex_authd::authenticator::Account;
    let sock = dir.path().join("auth.sock");
    let accounts = [(
        "bob".to_string(),
        Account {
            uid: 1,
            groups: vec!["glidex-users".into()],
        },
    )]
    .into_iter()
    .collect();
    let cfg = glidex_authd::config::Config {
        failure_delay: std::time::Duration::from_millis(1),
        ..Default::default()
    };
    let authd = Arc::new(glidex_authd::server::Authd::new(
        cfg,
        Some(nix::unistd::getuid().as_raw()),
        Arc::new(pam::FakePam),
        Arc::new(pam::FakeAccounts(accounts)),
    ));
    let l = glidex_authd::server::bind(&sock, 0o600, None).unwrap();
    std::thread::spawn(move || authd.serve(l));
    sock
}

#[tokio::test]
async fn pam_token_exchanges_credentials_for_a_personal_token() {
    // spec/17-gxctl-auth.md §7.3: the CLI/CI login path.
    let dir = TempDir::new().unwrap();
    let sock = fake_authd(&dir);
    let h = harness_with(|c| {
        c.auth.pam.authd_socket = sock.clone();
    });
    let body = json!({"username": "bob", "password": "wrong"});
    let (s, _, _) = h.call("POST", "/auth/token", Some(body), &As::Nobody).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "wrong password");
    let body = json!({"username": "bob", "password": "bob-password", "token_name": "gxctl@lab", "device": "laptop-7", "client": "gxctl/1.0"});
    let (s, v, _) = h.call("POST", "/auth/token", Some(body), &As::Nobody).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let secret = v["issued"]["token"].as_str().unwrap().to_string();
    assert!(secret.starts_with("gxt_"), "a gxt_ token");
    // The token acts as bob and carries the claimed device strings (display only).
    let (_, who, _) = h
        .call("GET", "/auth/whoami", None, &As::Bearer(secret.clone()))
        .await;
    assert_eq!(who["user"]["display_name"], "bob");
    assert_eq!(who["token"]["name"], "gxctl@lab");
    assert_eq!(who["token"]["device"], "laptop-7");
    // Revocation takes it down.
    let id = v["issued"]["token_id"].as_str().unwrap().to_string();
    h.app.auth.revoke_token(&id).unwrap();
    let (s, _, _) = h
        .call("GET", "/auth/whoami", None, &As::Bearer(secret))
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // The login is audited without the secret.
    let entries = h
        .app
        .auth
        .store
        .audit(0, 100, |e| e.action == "login")
        .unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.result == "ok" && e.details["method"] == "pam-token"),
        "{entries:?}"
    );
    assert!(
        !serde_json::to_string(&entries)
            .unwrap()
            .contains("bob-password")
    );
}

#[tokio::test]
async fn pam_token_needs_pam_enabled() {
    let h = harness_with(|c| {
        c.auth.pam.enabled = false;
    });
    let (s, v, _) = h
        .call(
            "POST",
            "/auth/token",
            Some(json!({"username": "bob", "password": "x"})),
            &As::Nobody,
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(
        v["message"].as_str().unwrap().contains("auth.pam.enabled"),
        "{v}"
    );
}

#[tokio::test]
async fn server_info_is_public_and_describes_the_host() {
    // spec/17-gxctl-auth.md §7.1.
    let h = harness_with(|c| {
        c.server_name = Some("lab-cp".into());
        c.auth.pam.enabled = false;
    });
    let (s, v, _) = h.call("GET", "/auth/server-info", None, &As::Nobody).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["cluster_name"], "lab-cp");
    assert!(v["version"].as_str().is_some_and(|v| !v.is_empty()));
    assert_eq!(v["methods"]["pam"], false);
    assert_eq!(v["methods"]["oidc"], false);
    // No cluster formed and tls auto without a certificate on disk yet:
    // the fields are absent rather than invented.
    assert!(v["cluster_id"].is_null(), "{v}");
}

// ---- OIDC against a mock IdP ---------------------------------------------

mod idp {
    use axum::{Json, Router, extract::State, routing::get, routing::post};
    use base64::Engine as _;
    use jsonwebtoken::{EncodingKey, Header};
    use std::sync::{Arc, Mutex, OnceLock};

    pub struct Key {
        pub pem: String,
        pub n: String,
        pub e: String,
    }

    pub fn key() -> &'static Key {
        static K: OnceLock<Key> = OnceLock::new();
        K.get_or_init(|| {
            use aws_lc_rs::encoding::{AsDer as _, Pkcs8V1Der};
            use aws_lc_rs::signature::KeyPair as _;
            let k = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
            let der: Pkcs8V1Der = k.as_der().unwrap();
            // PKCS#8 PEM, as in a Google service account's key file.
            let body = base64::engine::general_purpose::STANDARD.encode(der.as_ref());
            let lines: Vec<&str> = body
                .as_bytes()
                .chunks(64)
                .map(|c| std::str::from_utf8(c).unwrap())
                .collect();
            let b = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
            let p = k.public_key();
            Key {
                pem: format!(
                    "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
                    lines.join("\n")
                ),
                n: b(p.modulus().big_endian_without_leading_zero()),
                e: b(p.exponent().big_endian_without_leading_zero()),
            }
        })
    }

    #[derive(Default)]
    pub struct Mock {
        pub base: String,
        pub id_token: Mutex<Option<String>>,
        pub device_polls: Mutex<u32>,
        pub token_requests: Mutex<Vec<String>>,
    }

    pub fn sign(claims: serde_json::Value, kid: &str) -> String {
        let mut h = Header::new(jsonwebtoken::Algorithm::RS256);
        h.kid = Some(kid.into());
        jsonwebtoken::encode(
            &h,
            &claims,
            &EncodingKey::from_rsa_pem(key().pem.as_bytes()).unwrap(),
        )
        .unwrap()
    }

    pub async fn start() -> Arc<Mock> {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let mock = Arc::new(Mock {
            base: base.clone(),
            ..Default::default()
        });
        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(|State(m): State<Arc<Mock>>| async move {
                    Json(serde_json::json!({
                        "issuer": m.base, "authorization_endpoint": format!("{}/auth", m.base),
                        "token_endpoint": format!("{}/token", m.base), "jwks_uri": format!("{}/jwks", m.base),
                        "device_authorization_endpoint": format!("{}/device", m.base),
                    }))
                }),
            )
            .route(
                "/jwks",
                get(|| async {
                    let k = key();
                    Json(serde_json::json!({"keys": [{"kty": "RSA", "kid": "k1", "alg": "RS256", "use": "sig", "n": k.n, "e": k.e}]}))
                }),
            )
            .route(
                "/token",
                post(|State(m): State<Arc<Mock>>, headers: axum::http::HeaderMap, body: String| async move {
                    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                    m.token_requests.lock().unwrap().push(format!("{} {}", auth, body));
                    if body.contains("device_code") {
                        let mut n = m.device_polls.lock().unwrap();
                        *n += 1;
                        if *n == 1 {
                            return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "authorization_pending"})));
                        }
                    }
                    let t = m.id_token.lock().unwrap().clone().unwrap_or_default();
                    (axum::http::StatusCode::OK, Json(serde_json::json!({"id_token": t, "access_token": "x", "token_type": "Bearer"})))
                }),
            )
            .route(
                "/device",
                post(|State(m): State<Arc<Mock>>| async move {
                    Json(serde_json::json!({"device_code": "dev-1", "user_code": "ABCD-EFGH", "verification_uri": format!("{}/activate", m.base), "interval": 1, "expires_in": 600}))
                }),
            )
            .with_state(mock.clone());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        mock
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The client secret file, one for the whole run: the variable naming it is
/// process-wide, and a test's own file would vanish under the others.
fn oidc_secret_file() -> &'static std::path::Path {
    static DIR: std::sync::OnceLock<TempDir> = std::sync::OnceLock::new();
    let dir = DIR.get_or_init(|| {
        let d = TempDir::new().unwrap();
        std::fs::write(d.path().join("secret"), "test-client-secret\n").unwrap();
        // SAFETY: test-only; set once, to the same value for every test.
        unsafe { std::env::set_var("GLIDEX_OIDC_CLIENT_SECRET_FILE", d.path().join("secret")) };
        d
    });
    dir.path()
}

async fn oidc_harness(mock: &idp::Mock, f: impl FnOnce(&mut Config)) -> H {
    oidc_secret_file();
    let base = mock.base.clone();
    harness_with(move |c| {
        c.auth.oidc.enabled = true;
        c.auth.oidc.issuer = base;
        c.auth.oidc.client_id = "glidex".into();
        c.auth
            .oidc
            .group_teams
            .insert("lab-staff".into(), "lab".into());
        f(c);
    })
}

/// Start a browser login; returns (state, nonce, code_challenge, browser cookie).
async fn oidc_begin(h: &H) -> (String, String, String, String) {
    let (s, _, headers) = h
        .call("GET", "/auth/oidc/start?return_to=/vms", None, &As::Nobody)
        .await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    let loc =
        reqwest::Url::parse(headers.get(header::LOCATION).unwrap().to_str().unwrap()).unwrap();
    let q: std::collections::HashMap<_, _> = loc.query_pairs().into_owned().collect();
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["response_type"], "code");
    let browser = headers
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    (
        q["state"].clone(),
        q["nonce"].clone(),
        q["code_challenge"].clone(),
        browser,
    )
}

async fn oidc_finish(
    h: &H,
    state: &str,
    browser: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap) {
    let mut b = Request::builder().uri(format!("/auth/oidc/callback?code=c1&state={state}"));
    if let Some(c) = browser {
        b = b.header(header::COOKIE, c);
    }
    let resp = h
        .router
        .clone()
        .oneshot(b.body(Body::empty()).unwrap())
        .await
        .unwrap();
    (resp.status(), resp.headers().clone())
}

fn claims(mock: &idp::Mock, nonce: &str) -> Value {
    json!({
        "iss": mock.base, "aud": "glidex", "sub": "user-123", "exp": now() + 300, "iat": now(),
        "nonce": nonce, "email": "alice@example.org", "name": "Alice", "groups": ["lab-staff"],
    })
}

#[tokio::test]
async fn oidc_code_flow_with_pkce() {
    let mock = idp::start().await;
    let h = oidc_harness(&mock, |_| {}).await;
    h.app
        .auth
        .store
        .put_team(&auth::store::Team {
            id: "team-lab".into(),
            directory_id: "local".into(),
            name: "lab".into(),
            members: vec![],
            created_at: 0,
            managed: None,
        })
        .unwrap();
    let (s, v, _) = h.call("GET", "/auth/methods", None, &As::Nobody).await;
    assert_eq!((s, v["oidc"].as_bool()), (StatusCode::OK, Some(true)));

    let (state, nonce, challenge, browser) = oidc_begin(&h).await;
    *mock.id_token.lock().unwrap() = Some(idp::sign(claims(&mock, &nonce), "k1"));
    let (s, headers) = oidc_finish(&h, &state, Some(&browser)).await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/vms");
    // The token request carried the client secret and a verifier for the challenge.
    let req = mock.token_requests.lock().unwrap().last().cloned().unwrap();
    assert!(req.starts_with("Basic "), "{req}");
    let verifier = req
        .split("code_verifier=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    use base64::Engine as _;
    use sha2::Digest;
    let expect = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()));
    assert_eq!(expect, challenge);
    let session = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .find(|c| c.starts_with("gx_session="))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .split_once('=')
        .unwrap()
        .1
        .to_string();
    let (_, who, _) = h
        .call(
            "GET",
            "/auth/whoami",
            None,
            &As::Cookie(session, None, None),
        )
        .await;
    assert_eq!(who["user"]["display_name"], "Alice");
    assert_eq!(who["method"], "oidc");
    assert_eq!(who["teams"], json!(["team-lab"]));

    // The state is single-use.
    let (s, _) = oidc_finish(&h, &state, Some(&browser)).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn oidc_rejects_bad_tokens() {
    let mock = idp::start().await;
    let h = oidc_harness(&mock, |_| {}).await;
    type MakeToken<'a> = Box<dyn Fn(&str) -> String + 'a>;
    let cases: Vec<(&str, MakeToken)> = vec![
        (
            "wrong nonce",
            Box::new(|_n| idp::sign(claims(&mock, "other"), "k1")),
        ),
        (
            "wrong audience",
            Box::new(|n| {
                let mut c = claims(&mock, n);
                c["aud"] = json!("someone-else");
                idp::sign(c, "k1")
            }),
        ),
        (
            "wrong issuer",
            Box::new(|n| {
                let mut c = claims(&mock, n);
                c["iss"] = json!("https://evil.example");
                idp::sign(c, "k1")
            }),
        ),
        (
            "expired",
            Box::new(|n| {
                let mut c = claims(&mock, n);
                c["exp"] = json!(now() - 600);
                idp::sign(c, "k1")
            }),
        ),
        (
            "issued in the future",
            Box::new(|n| {
                let mut c = claims(&mock, n);
                c["iat"] = json!(now() + 3600);
                idp::sign(c, "k1")
            }),
        ),
        (
            "unknown key",
            Box::new(|n| idp::sign(claims(&mock, n), "k2")),
        ),
        (
            "HS256",
            Box::new(|n| {
                jsonwebtoken::encode(
                    &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
                    &claims(&mock, n),
                    &jsonwebtoken::EncodingKey::from_secret(b"test-client-secret").unwrap(),
                )
                .unwrap()
            }),
        ),
        (
            "alg none",
            Box::new(|n| {
                use base64::Engine as _;
                let b = |v: &Value| {
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
                };
                format!(
                    "{}.{}.",
                    b(&json!({"alg": "none", "typ": "JWT"})),
                    b(&claims(&mock, n))
                )
            }),
        ),
    ];
    for (name, make) in cases {
        let (state, nonce, _, browser) = oidc_begin(&h).await;
        *mock.id_token.lock().unwrap() = Some(make(&nonce));
        let (s, _) = oidc_finish(&h, &state, Some(&browser)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{name}");
    }
    // The state belongs to the browser that started the login.
    let (state, nonce, _, _) = oidc_begin(&h).await;
    *mock.id_token.lock().unwrap() = Some(idp::sign(claims(&mock, &nonce), "k1"));
    let (s, _) = oidc_finish(&h, &state, Some("gx_oidc=someone-else")).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn oidc_login_rules_and_device_grant() {
    let mock = idp::start().await;
    let h = oidc_harness(&mock, |c| {
        c.auth.oidc.required_groups = vec!["glidex".into()];
    })
    .await;
    let (state, nonce, _, browser) = oidc_begin(&h).await;
    *mock.id_token.lock().unwrap() = Some(idp::sign(claims(&mock, &nonce), "k1"));
    let (s, _) = oidc_finish(&h, &state, Some(&browser)).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "not in a required group");

    let h = oidc_harness(&mock, |_| {}).await;
    let (s, v, _) = h.call("POST", "/auth/oidc/device", None, &As::Nobody).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["user_code"], "ABCD-EFGH");
    let mut c = claims(&mock, "");
    c.as_object_mut().unwrap().remove("nonce");
    *mock.id_token.lock().unwrap() = Some(idp::sign(c, "k1"));
    let poll = json!({"device_code": "dev-1"});
    let (s, v, _) = h
        .call(
            "POST",
            "/auth/oidc/device/poll",
            Some(poll.clone()),
            &As::Nobody,
        )
        .await;
    assert_eq!(
        (s, v["pending"].as_bool()),
        (StatusCode::ACCEPTED, Some(true))
    );
    let (s, v, _) = h
        .call("POST", "/auth/oidc/device/poll", Some(poll), &As::Nobody)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let token = v["issued"]["token"].as_str().unwrap().to_string();
    let (_, who, _) = h
        .call("GET", "/auth/whoami", None, &As::Bearer(token))
        .await;
    assert_eq!(who["user"]["display_name"], "Alice");
}

/// An operator runs a project's VMs (power, console) but doesn't change
/// them: vCPUs, memory and the like are an editor's (`updateVm` in
/// `vm.write`, spec/11-security.md §7.2).
#[tokio::test]
async fn operators_run_vms_and_editors_change_them() {
    let h = harness();
    let pa = h.project("pa");
    let (op, ed) = (h.user("op"), h.user("ed"));
    h.link(
        "role.operator",
        Ent::User(op.clone()),
        Ent::Project(pa.clone()),
    );
    h.link(
        "role.editor",
        Ent::User(ed.clone()),
        Ent::Project(pa.clone()),
    );
    let vm = h
        .app
        .manager
        .create_vm_in(
            &pa,
            "v".into(),
            serde_json::from_value(json!({"vcpu_count": 1, "mem_size_mib": 64, "kernel_image_path": "/tmp/k", "rootfs_path": "/tmp/r", "kernel_args": ""})).unwrap(),
            Default::default(),
            glidex_control_plane::tenancy::QuotaMode::MayExceed,
        )
        .await
        .unwrap()
        .0;
    let path = format!("/vms/{}", vm.id);
    let (s, v, _) = h
        .call(
            "PATCH",
            &path,
            Some(json!({"change": {"vcpu_count": 2}})),
            &h.session(&op),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "an operator changes no VM: {v}");
    let (s, v, _) = h
        .call(
            "PATCH",
            &path,
            Some(json!({"change": {"vcpu_count": 2}})),
            &h.session(&ed),
        )
        .await;
    assert!(s.is_success(), "an editor does: {v}");
    let (s, v, _) = h
        .call(
            "POST",
            &format!("/vms/{}/console/ticket", vm.id),
            None,
            &h.session(&op),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "an operator still opens the console: {v}"
    );
}

/// Renaming a VM is `updateVm` (an editor's), and the name must be free
/// in the VM's project only (spec/12-reconciliation.md §7.7).
#[tokio::test]
async fn renaming_a_vm_needs_update_vm_and_a_name_free_in_its_project() {
    let h = harness();
    let (pa, pb) = (h.project("pa"), h.project("pb"));
    let (op, ed) = (h.user("op"), h.user("ed"));
    h.link(
        "role.operator",
        Ent::User(op.clone()),
        Ent::Project(pa.clone()),
    );
    h.link(
        "role.editor",
        Ent::User(ed.clone()),
        Ent::Project(pa.clone()),
    );
    let mut ids = Vec::new();
    for (project, name) in [(&pa, "v"), (&pa, "w"), (&pb, "x")] {
        let vm = h
            .app
            .manager
            .create_vm_in(
                project,
                name.into(),
                serde_json::from_value(json!({"vcpu_count": 1, "mem_size_mib": 64, "kernel_image_path": "/tmp/k", "rootfs_path": "/tmp/r", "kernel_args": ""})).unwrap(),
                Default::default(),
                glidex_control_plane::tenancy::QuotaMode::MayExceed,
            )
            .await
            .unwrap()
            .0;
        ids.push(vm.id);
    }
    let path = format!("/vms/{}", ids[0]);
    let rename = |to: &str| Some(json!({"change": {"name": to}}));
    let (s, v, _) = h.call("PATCH", &path, rename("y"), &h.session(&op)).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "an operator renames no VM: {v}");
    let (s, v, _) = h.call("PATCH", &path, rename("w"), &h.session(&ed)).await;
    assert_eq!(s, StatusCode::CONFLICT, "w is taken in pa: {v}");
    let (s, v, _) = h.call("PATCH", &path, rename("x"), &h.session(&ed)).await;
    assert!(s.is_success(), "x is only taken in pb: {v}");
    assert_eq!(h.app.manager.get_vm(&ids[0]).await.unwrap().name, "x");
}

/// A rename's audit entry gives the old and new names, of the VM and of
/// the root disk it owns (spec/12-reconciliation.md §7.7).
#[tokio::test]
async fn a_rename_is_audited_with_the_old_and_new_names() {
    use glidex_control_plane::images::{Disk, DiskOrigin, qemu_img::DiskFormat};
    let h = harness();
    let pa = h.project("pa");
    let ed = h.user("ed");
    h.link(
        "role.editor",
        Ent::User(ed.clone()),
        Ent::Project(pa.clone()),
    );
    // As create leaves a VM it made a root disk for.
    let disk = Disk::new(
        "d-root".into(),
        "v-root".into(),
        pa.clone(),
        DiskFormat::Qcow2,
        1 << 20,
        DiskOrigin::Blank,
    );
    h.app.manager.images().put_disk(&disk).unwrap();
    let vm = h
        .app
        .manager
        .create_vm_in(
            &pa,
            "v".into(),
            serde_json::from_value(json!({"vcpu_count": 1, "mem_size_mib": 64, "kernel_image_path": "/tmp/k", "rootfs_path": "/tmp/r", "kernel_args": "", "root_disk": "d-root", "owns_root_disk": true})).unwrap(),
            Default::default(),
            glidex_control_plane::tenancy::QuotaMode::MayExceed,
        )
        .await
        .unwrap()
        .0;

    let path = format!("/vms/{}", vm.id);
    let (s, v, _) = h
        .call(
            "PATCH",
            &path,
            Some(json!({"change": {"name": "x"}})),
            &h.session(&ed),
        )
        .await;
    assert!(s.is_success(), "{v}");
    let entries = h
        .app
        .auth
        .store
        .audit(0, 100, |e| e.action == "updateVm")
        .unwrap();
    let [entry] = entries.as_slice() else {
        panic!("one updateVm entry: {entries:#?}");
    };
    assert_eq!(entry.details["name"], json!({"from": "v", "to": "x"}));
    assert_eq!(
        entry.details["root_disk"],
        json!({"from": "v-root", "to": "x-root"})
    );

    // A spec change alone names no rename.
    let (s, v, _) = h
        .call(
            "PATCH",
            &path,
            Some(json!({"change": {"stop_grace_secs": 9}})),
            &h.session(&ed),
        )
        .await;
    assert!(s.is_success(), "{v}");
    let entries = h
        .app
        .auth
        .store
        .audit(0, 100, |e| e.action == "updateVm")
        .unwrap();
    assert_eq!(entries.len(), 2, "{entries:#?}");
    assert!(
        entries
            .iter()
            .filter(|e| e.details.get("name").is_some())
            .count()
            == 1,
        "{entries:#?}"
    );
}

#[tokio::test]
async fn console_tickets_need_vm_console() {
    let h = harness();
    let pa = h.project("pa");
    let (op, viewer) = (h.user("op"), h.user("viewer"));
    h.link(
        "role.operator",
        Ent::User(op.clone()),
        Ent::Project(pa.clone()),
    );
    h.link(
        "role.viewer",
        Ent::User(viewer.clone()),
        Ent::Project(pa.clone()),
    );
    let vm = h
        .app
        .manager
        .create_vm_in(
            &pa,
            "v".into(),
            serde_json::from_value(json!({"vcpu_count": 1, "mem_size_mib": 64, "kernel_image_path": "/tmp/k", "rootfs_path": "/tmp/r", "kernel_args": ""})).unwrap(),
            Default::default(),
            glidex_control_plane::tenancy::QuotaMode::MayExceed,
        )
        .await
        .unwrap()
        .0;
    let (s, v, _) = h
        .call(
            "POST",
            &format!("/vms/{}/console/ticket", vm.id),
            None,
            &h.session(&op),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["ticket"].as_str().unwrap().len() > 20);
    let (s, _, _) = h
        .call(
            "POST",
            &format!("/vms/{}/console/ticket", vm.id),
            None,
            &h.session(&viewer),
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = h
        .call(
            "GET",
            &format!("/vms/{}/console/log", vm.id),
            None,
            &As::Bearer(h.token(&viewer)),
        )
        .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "the console log is console output"
    );
    let (s, _, _) = h
        .call(
            "GET",
            &format!("/vms/{}/console/log", vm.id),
            None,
            &As::Bearer(h.token(&op)),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
}

// ---- control-plane.json: site quota defaults (spec §6.3, §13) ------------

#[tokio::test]
async fn site_default_quotas_apply_to_new_projects() {
    use glidex_control_plane::tenancy::Quotas;
    let h = harness_with(|c| {
        c.quotas.default = Quotas {
            vms: Some(1),
            networks: Some(2),
            ..Default::default()
        }
    });
    let admin = h.user("admin");
    h.link("role.system-admin", Ent::User(admin.clone()), Ent::Cluster);
    let a = As::Bearer(h.token(&admin));

    // No quotas in the request: the site default.
    let (s, p, _) = h
        .call("POST", "/projects", Some(json!({"name": "lab"})), &a)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{p}");
    // Unlimited (absent) limits are left out.
    assert_eq!(p["project"]["quotas"], json!({"vms": 1, "networks": 2}));
    // Explicit quotas win.
    let (s, q, _) = h
        .call(
            "POST",
            "/projects",
            Some(json!({"name": "big", "quotas": {"vms": 10}})),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{q}");
    assert_eq!(
        (
            q["project"]["quotas"]["vms"].as_u64(),
            q["project"]["quotas"]["networks"].as_u64()
        ),
        (Some(10), Some(2))
    );
    // A typo in a quota name is refused, not ignored.
    let (s, _, _) = h
        .call(
            "POST",
            "/projects",
            Some(json!({"name": "typo", "quotas": {"vm": 10}})),
            &a,
        )
        .await;
    assert!(s.is_client_error());

    // The default is enforced for the project's members.
    let lab = p["project"]["id"].as_str().unwrap().to_string();
    let owner = h.user("owner");
    h.link(
        "role.owner",
        Ent::User(owner.clone()),
        Ent::Project(lab.clone()),
    );
    h.link("grant.host-paths", Ent::User(owner.clone()), Ent::Cluster);
    let o = As::Bearer(h.token(&owner));
    let (s, v, _) = h.call("POST", "/vms", Some(vm_body("v1", "lab")), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, v, _) = h.call("POST", "/vms", Some(vm_body("v2", "lab")), &o).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("quota_exceeded")),
        "{v}"
    );
}

#[tokio::test]
async fn control_plane_json_drives_the_service() {
    let dir = TempDir::new().unwrap();
    let cfg_path = dir.path().join("control-plane.json");
    std::fs::write(
        &cfg_path,
        json!({
            "listen": ["127.0.0.1:0"],
            "authz": { "policy_files_dir": dir.path().join("policies"), "policy_history": 3 },
            "quotas": { "default": { "vms": 4, "networks": null } },
            "auth": { "session": { "idle_minutes": 5, "absolute_hours": 1 } },
        })
        .to_string(),
    )
    .unwrap();
    // SAFETY: test-only; every test sets it the same way before reading it.
    unsafe { std::env::set_var("GLIDEX_CONFIG", &cfg_path) };
    let cfg = Config::load().unwrap();
    // SAFETY: test-only; every test sets it the same way before reading it.
    unsafe { std::env::remove_var("GLIDEX_CONFIG") };
    assert_eq!(cfg.quotas.default.vms, Some(4));
    assert_eq!(cfg.quotas.default.networks, None, "null means unlimited");

    let manager = common::with_db_path(dir.path().join("t.db")).unwrap();
    // The default project takes the site default once (main.rs does this
    // at startup).
    assert!(
        manager
            .projects()
            .adopt_default_quotas(&cfg.quotas.default)
            .unwrap()
    );
    assert_eq!(
        manager.projects().resolve("default").unwrap().quotas,
        cfg.quotas.default
    );
    let auth = AuthService::new(manager.database(), cfg.clone()).unwrap();
    // policy_history reaches the store.
    for v in 0..5 {
        auth.store
            .write_site_policy("site.x", v, Some(("t", "", true)), "u")
            .unwrap();
    }
    assert_eq!(auth.store.site_policy_versions("site.x").unwrap().len(), 3);

    // A config that parses but is out of range is refused at startup.
    let mut bad = cfg;
    bad.authz.policy_history = 0;
    assert!(AuthService::new(manager.database(), bad).is_err());
    std::fs::write(&cfg_path, r#"{"quotas": {"default": {"network": 4}}}"#).unwrap();
    assert!(
        Config::load_from(&cfg_path).is_err(),
        "typos stop the control plane"
    );
}

#[tokio::test]
async fn allowed_lists_the_actions_per_resource_and_agrees_with_check() {
    let h = harness();
    let admin = h.user("ada");
    h.link("role.system-admin", Ent::User(admin.clone()), Ent::Cluster);
    let plain = h.user("pat");
    let p = h.project("p1");
    let actions = json!(["createProject", "drainNode", "createVm", "listNodes"]);
    let resources = json!([{ "type": "Cluster" }, { "type": "Host" }, { "type": "Node", "id": "other-node" }, { "type": "Project", "id": p }, { "type": "Tenant", "id": "default" }]);
    let body = json!({ "actions": actions, "resources": resources });

    let a = h.session(&admin);
    let (s, v, _) = h
        .call("POST", "/authz/allowed", Some(body.clone()), &a)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let allowed = v["allowed"].as_array().unwrap();
    // Each resource's `{actions}`; an empty list is left out.
    let names = |i: usize| -> Vec<String> {
        allowed[i]["actions"]
            .as_array()
            .map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect())
            .unwrap_or_default()
    };
    assert_eq!(
        names(0),
        ["listNodes"],
        "only actions that apply to Cluster"
    );
    assert_eq!(names(1), ["drainNode"], "this host");
    // Another node's host sits under the cluster too, so a cluster-wide
    // grant covers it.
    assert_eq!(names(2), ["drainNode"], "another node");
    assert_eq!(names(3), ["createVm"]);
    // Projects are created in a tenant (spec/19-tenancy.md D1).
    assert_eq!(names(4), ["createProject"]);

    // Item by item, the same answers as /authz/check.
    for (ri, r) in resources.as_array().unwrap().iter().enumerate() {
        for act in actions.as_array().unwrap() {
            let (_, c, _) = h
                .call(
                    "POST",
                    "/authz/check",
                    Some(json!({ "checks": [{ "action": act, "resource": r }] })),
                    &a,
                )
                .await;
            let one = c["results"][0]["allowed"].as_bool().unwrap();
            assert_eq!(
                one,
                names(ri).iter().any(|n| n == act.as_str().unwrap()),
                "{act} on {r}"
            );
        }
    }

    let (s, v, _) = h
        .call("POST", "/authz/allowed", Some(body), &h.session(&plain))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        v["allowed"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x.get("actions").is_none()),
        "{v}"
    );

    let (s, v, _) = h
        .call(
            "POST",
            "/authz/allowed",
            Some(json!({ "actions": ["noSuchAction"], "resources": [] })),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let many: Vec<Value> = (0..501)
        .map(|i| json!({ "type": "Vm", "id": i.to_string() }))
        .collect();
    let (s, _, _) = h
        .call(
            "POST",
            "/authz/allowed",
            Some(json!({ "actions": ["readVm"], "resources": many })),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// spec/22-host-topology.md §8.5: a `pci.allow` grant names the device on one
/// node (by id or name), or the address on every node; the device is
/// `PciDevice::"<node>/<address>"` in that node's host.
#[tokio::test]
async fn pci_grants_name_the_node() {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap()
        .trim()
        .to_string();
    let grant = |bdf: &str, node: Option<&str>| glidex_control_plane::config::PciGrant {
        bdf: Some(bdf.into()),
        pool: None,
        projects: vec!["pa".into()],
        tenants: vec![],
        node: node.map(Into::into),
    };
    let h = harness_with(|c| {
        c.pci.allow = vec![
            grant("0000:41:00.0", Some("local")),
            grant("0000:42:00.0", Some(&host)),
            grant("0000:43:00.0", Some("elsewhere")),
            grant("0000:44:00.0", None),
        ];
    });
    h.app.manager.report_self().unwrap();
    let pa = h.project("pa");
    let alice = h.user("alice");
    h.link("role.owner", Ent::User(alice.clone()), Ent::Project(pa));
    h.link("grant.host-paths", Ent::User(alice.clone()), Ent::Cluster);
    let a = As::Bearer(h.token(&alice));
    for (i, (bdf, want)) in [
        ("0000:41:00.0", StatusCode::CREATED),
        ("0000:42:00.0", StatusCode::CREATED),
        ("0000:43:00.0", StatusCode::FORBIDDEN),
        ("0000:44:00.0", StatusCode::CREATED),
    ]
    .into_iter()
    .enumerate()
    {
        let mut body = vm_body(&format!("v{i}"), "pa");
        body["vfio_devices"] = json!([format!("/sys/bus/pci/devices/{bdf}")]);
        let (s, v, _) = h.call("POST", "/vms", Some(body), &a).await;
        assert_eq!(s, want, "{bdf}: {v}");
    }
}

/// spec/22-host-topology.md H13: a host's topology takes a host role.
#[tokio::test]
async fn host_topology_needs_a_host_role() {
    let h = harness();
    h.app.manager.report_self().unwrap();
    let (alice, aud) = (h.user("alice"), h.user("aud"));
    h.link("role.auditor", Ent::User(aud.clone()), Ent::Cluster);
    let (a, u) = (As::Bearer(h.token(&alice)), As::Bearer(h.token(&aud)));
    let (s, _, _) = h.call("GET", "/host/topology", None, &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v, _) = h.call("GET", "/host/topology", None, &u).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        !v["topology"]["summary"]["numa_nodes"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{v}"
    );
    let (s, v, _) = h.call("GET", "/nodes/local/topology", None, &u).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, _, _) = h.call("GET", "/nodes/local/topology", None, &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

/// spec/22-host-topology.md §5.3–5.4: preparing, releasing and cordoning a
/// device take a host role (net-admin); a cordoned device is refused to a
/// new VM until it is uncordoned.
#[tokio::test]
async fn devices_are_cordoned_and_prepared_by_net_admins() {
    let h = harness();
    h.app.manager.report_self().unwrap();
    let pa = h.project("pa");
    let (owner, net) = (h.user("owner"), h.user("net"));
    h.link("role.owner", Ent::User(owner.clone()), Ent::Project(pa));
    h.link("grant.host-paths", Ent::User(owner.clone()), Ent::Cluster);
    h.link("role.net-admin", Ent::User(net.clone()), Ent::Cluster);
    let (o, n) = (As::Bearer(h.token(&owner)), As::Bearer(h.token(&net)));
    let dev = "0000:41:00.0";
    for op in ["prepare", "release", "cordon", "uncordon"] {
        let (s, v, _) = h
            .call(
                "POST",
                &format!("/nodes/local/devices/{dev}/{op}"),
                None,
                &o,
            )
            .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{op}: {v}");
    }
    let (s, v, _) = h
        .call(
            "POST",
            &format!("/nodes/local/devices/{dev}/cordon"),
            None,
            &n,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["cordoned"], json!([dev]), "{v}");
    let mut body = vm_body("v", "pa");
    body["vfio_devices"] = json!([format!("/sys/bus/pci/devices/{dev}")]);
    h.link("role.net-admin", Ent::User(owner.clone()), Ent::Cluster);
    let (s, v, _) = h.call("POST", "/vms", Some(body.clone()), &o).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v.to_string().contains("is cordoned"), "{v}");
    let (s, v, _) = h
        .call(
            "POST",
            &format!("/nodes/local/devices/{dev}/uncordon"),
            None,
            &n,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v.get("cordoned").is_none(),
        "nothing cordoned (an empty list is left out): {v}"
    );
    let (s, v, _) = h.call("POST", "/vms", Some(body), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    // A bad address is refused before netd is asked.
    let (s, _, _) = h
        .call("POST", "/nodes/local/devices/not-a-bdf/prepare", None, &n)
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// spec/22-host-topology.md §9: a pool granted to a project gives its VMs
/// devices by count; other projects are refused; the listing shows who
/// holds what.
#[tokio::test]
async fn pools_are_granted_and_hand_out_devices() {
    use glidex_control_plane::config::{PciGrant, PciPool, PoolMatch};
    use glidex_control_plane::topology::{SummaryDevice, TopologySummary};
    let pools = vec![PciPool {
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
    let h = harness_with(|c| {
        c.pci.pools = pools.clone();
        c.pci.allow = vec![PciGrant {
            bdf: None,
            pool: Some("a100".into()),
            projects: vec!["pa".into()],
            tenants: vec![],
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
    let (pa, pb) = (h.project("pa"), h.project("pb"));
    let (alice, bob, aud) = (h.user("alice"), h.user("bob"), h.user("aud"));
    for (u, p) in [(&alice, &pa), (&bob, &pb)] {
        h.link("role.owner", Ent::User(u.clone()), Ent::Project(p.clone()));
        h.link("grant.host-paths", Ent::User(u.clone()), Ent::Cluster);
    }
    h.link("role.auditor", Ent::User(aud.clone()), Ent::Cluster);
    let (a, b, u) = (
        As::Bearer(h.token(&alice)),
        As::Bearer(h.token(&bob)),
        As::Bearer(h.token(&aud)),
    );
    let with = |name: &str, project: &str, pool: &str| {
        let mut body = vm_body(name, project);
        body["devices"] = json!([{ "pool": pool, "count": 1 }]);
        body
    };
    let (s, v, _) = h
        .call("POST", "/vms", Some(with("v1", "pa", "a100")), &a)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["vm"]["pool_devices"][0]["address"], "0000:87:00.0", "{v}");
    assert_eq!(v["vm"]["devices"][0]["pool"], "a100", "{v}");
    let (s, v, _) = h
        .call("POST", "/vms", Some(with("v2", "pb", "a100")), &b)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v, _) = h
        .call("POST", "/vms", Some(with("v3", "pa", "nope")), &a)
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    // The next VM of pa gets the other GPU.
    let (s, v, _) = h
        .call("POST", "/vms", Some(with("v4", "pa", "a100")), &a)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["vm"]["pool_devices"][0]["address"], "0000:90:00.0", "{v}");
    // Listing: a host role sees holders and what is free.
    let (s, _, _) = h.call("GET", "/pci-pools", None, &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v, _) = h.call("GET", "/pci-pools", None, &u).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let pool = &v["pools"][0];
    assert_eq!(
        (&pool["name"], pool.get("free")),
        (&json!("a100"), None),
        "none free: {v}"
    );
    let devs = pool["nodes"][0]["devices"].as_array().unwrap();
    assert_eq!(devs[0]["holder"], "v1", "{v}");
    assert_eq!(devs[1]["holder"], "v4", "{v}");
    // A project's members see the pools it may use and what is free,
    // without devices; no project, or another's, is refused.
    let (s, v, _) = h.call("GET", "/pci-pools?project=pa", None, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["pools"][0]["name"], "a100", "{v}");
    assert_eq!(v["pools"][0]["nodes"][0].get("devices"), None, "{v}");
    let (s, v, _) = h.call("GET", "/pci-pools?project=pb", None, &b).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v, json!({}), "pb may use no pool: {v}");
    let (s, _, _) = h.call("GET", "/pci-pools?project=pa", None, &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // A third finds none left.
    let (s, v, _) = h
        .call("POST", "/vms", Some(with("v5", "pa", "a100")), &a)
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v.to_string().contains("pool a100: 0 of 1 free"), "{v}");
    // `devices.<pool>` quotas: pa holds 2 and may have 2.
    let admin = h.user("admin");
    h.link("role.system-admin", Ent::User(admin.clone()), Ent::Cluster);
    let ad = As::Bearer(h.token(&admin));
    let (s, v, _) = h
        .call(
            "PATCH",
            &format!("/projects/{pa}"),
            Some(json!({"quotas": {"devices": {"a100": 2}}})),
            &ad,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["project"]["quotas"]["devices"]["a100"], 2, "{v}");
    let (s, v, _) = h
        .call("POST", "/vms", Some(with("v6", "pa", "a100")), &a)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["details"]["quota"][0]["resource"], "devices.a100", "{v}");
    let (_, v, _) = h.call("GET", &format!("/projects/{pa}"), None, &a).await;
    assert_eq!(v["project"]["usage"]["devices"]["a100"], 2, "{v}");

    // spec/22-host-topology.md H20: the pools and grants as a cluster
    // setting. Read with `readCluster`, written by a system admin only.
    let (s, v, _) = h.call("GET", "/cluster/settings/pci", None, &u).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["source"], "PCI_SETTINGS_SOURCE_FILE", "{v}");
    assert_eq!(v["settings"]["pools"][0]["name"], "a100", "{v}");
    let (s, _, _) = h.call("GET", "/cluster/settings/pci", None, &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let admin = h.user("admin");
    h.link("role.system-admin", Ent::User(admin.clone()), Ent::Cluster);
    // Writing needs a recent login (step-up), so sessions here.
    let adm = h.session(&admin);
    let aud_session = h.session(&aud);
    let a100 = json!({ "name": "a100", "class": "gpu", "match": { "vendor_id": "0x10de" } });
    let (s, _, _) = h
        .call(
            "PUT",
            "/cluster/settings/pci",
            Some(json!({ "pools": [a100] })),
            &aud_session,
        )
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "an auditor can't write it");
    let (s, v, _) = h
        .call("PUT", "/cluster/settings/pci", Some(json!({})), &adm)
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("VM v1 (a100)"),
        "{v}"
    );
    let mut odd = a100.clone();
    odd["bar_mib"] = json!(3000);
    let (s, v, _) = h
        .call(
            "PUT",
            "/cluster/settings/pci",
            Some(json!({ "pools": [odd] })),
            &adm,
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    // Granting the pool to pb too: bob is now refused for want of a free
    // device, not of a grant.
    let (s, v, _) = h
        .call(
            "PUT",
            "/cluster/settings/pci",
            Some(
                json!({ "pools": [a100], "allow": [{ "pool": "a100", "projects": ["pa", "pb"] }] }),
            ),
            &adm,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["source"], "PCI_SETTINGS_SOURCE_CLUSTER", "{v}");
    assert!(v["settings"]["updated_at"].is_string(), "{v}");
    let (s, v, _) = h
        .call("POST", "/vms", Some(with("v7", "pb", "a100")), &b)
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
}

/// spec/22-host-topology.md H21, H22: GPUs no pool covers form a pool per
/// model that only host roles may use until it is adopted; adopting it under
/// another name waits for the VMs that ask for the discovered name.
#[tokio::test]
async fn discovered_pools_are_for_host_roles_until_adopted() {
    use glidex_control_plane::topology::{SummaryDevice, TopologySummary};
    let h = harness();
    h.app.manager.report_self().unwrap();
    let nodes = h.app.manager.nodes();
    let mut n = nodes.get("local").unwrap().unwrap();
    let gpu = |a: &str| SummaryDevice {
        address: a.into(),
        vendor_id: "0x1002".into(),
        device_id: "0x7551".into(),
        class_id: "0x030000".into(),
        ready: true,
        ..Default::default()
    };
    n.status.topology = Some(TopologySummary {
        devices: vec![gpu("0000:03:00.0"), gpu("0000:43:00.0")],
        ..n.status.topology.clone().unwrap_or_default()
    });
    nodes.put(&n).unwrap();
    h.app.manager.refresh_pools();
    let pa = h.project("pa");
    let (alice, ops, aud) = (h.user("alice"), h.user("ops"), h.user("aud"));
    h.link(
        "role.owner",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("grant.host-paths", Ent::User(alice.clone()), Ent::Cluster);
    h.link(
        "role.owner",
        Ent::User(ops.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("role.net-admin", Ent::User(ops.clone()), Ent::Cluster);
    h.link("grant.host-paths", Ent::User(ops.clone()), Ent::Cluster);
    h.link("role.auditor", Ent::User(aud.clone()), Ent::Cluster);
    let (a, o, u) = (
        As::Bearer(h.token(&alice)),
        As::Bearer(h.token(&ops)),
        As::Bearer(h.token(&aud)),
    );
    let with = |name: &str| {
        let mut body = vm_body(name, "pa");
        body["devices"] = json!([{ "pool": "amd-7551", "count": 1 }]);
        body
    };
    let (s, v, _) = h.call("POST", "/vms", Some(with("v1")), &a).await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "a project owner can't use it: {v}"
    );
    let (s, v, _) = h.call("GET", "/pci-pools?project=pa", None, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v, json!({}), "nor see it: {v}");
    let (s, v, _) = h.call("POST", "/vms", Some(with("v2")), &o).await;
    assert_eq!(s, StatusCode::CREATED, "a host role can: {v}");
    assert_eq!(v["vm"]["pool_devices"][0]["address"], "0000:03:00.0", "{v}");
    let (_, v, _) = h.call("GET", "/pci-pools", None, &u).await;
    assert_eq!(v["pools"][0]["name"], "amd-7551", "{v}");
    assert_eq!(v["pools"][0]["discovered"], true, "{v}");
    assert_eq!(v["pools"][0]["free"], 1, "{v}");

    let admin = h.user("admin");
    h.link("role.system-admin", Ent::User(admin.clone()), Ent::Cluster);
    let adm = h.session(&admin);
    let adopt = |name: &str| {
        json!({ "pools": [{ "name": name, "class": "gpu",
            "match": { "vendor_id": "0x1002", "device_id": "0x7551" } }] })
    };
    let (s, v, _) = h
        .call("PUT", "/cluster/settings/pci", Some(adopt("r9700")), &adm)
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "v2 asks for amd-7551: {v}");
    assert!(
        v["message"].as_str().unwrap().contains("VM v2 (amd-7551)"),
        "{v}"
    );
    // Setting an unrelated pool leaves the discovered one in force.
    let other = json!({ "pools": [{ "name": "t4", "match": { "vendor_id": "0x10de" } }] });
    let (s, v, _) = h
        .call("PUT", "/cluster/settings/pci", Some(other), &adm)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v, _) = h
        .call(
            "PUT",
            "/cluster/settings/pci",
            Some(adopt("amd-7551")),
            &adm,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, v, _) = h.call("GET", "/pci-pools", None, &u).await;
    assert_eq!(v["pools"][0]["name"], "amd-7551", "{v}");
    assert_eq!(v["pools"][0].get("discovered"), None, "adopted: {v}");
}

/// spec/22-host-topology.md §10.1: a pool of a PF's VFs hands out ready VFs,
/// and the PF's VF count can't change while a VM holds one of them; only
/// net-admins may change it.
#[tokio::test]
async fn vf_pools_hand_out_vfs_and_held_vfs_pin_their_pf() {
    use glidex_control_plane::config::{PciGrant, PciPool, PoolMatch};
    use glidex_control_plane::topology::{PhysFn, Sriov, SummaryDevice, TopologySummary};
    let pools = vec![PciPool {
        name: "cx7-vfs".into(),
        class: Some("nic".into()),
        matches: PoolMatch {
            vf_of: Some(Box::new(PoolMatch {
                vendor_id: Some("0x15b3".into()),
                device_id: Some("0x1021".into()),
                ..Default::default()
            })),
            ..Default::default()
        },
        nodes: vec![],
        prepare: false,
        per_device: None,
        bar_mib: None,
        power_save: true,
        switch_p2p: false,
    }];
    let h = harness_with(|c| {
        c.pci.pools = pools.clone();
        c.pci.allow = vec![PciGrant {
            bdf: None,
            pool: Some("cx7-vfs".into()),
            projects: vec!["pa".into()],
            tenants: vec![],
            node: None,
        }];
    });
    h.app.manager.report_self().unwrap();
    let nodes = h.app.manager.nodes();
    let mut n = nodes.get("local").unwrap().unwrap();
    let pf = SummaryDevice {
        address: "0000:61:00.0".into(),
        vendor_id: "0x15b3".into(),
        device_id: "0x1021".into(),
        class_id: "0x020000".into(),
        sriov: Some(Sriov {
            total_vfs: 16,
            enabled_vfs: 1,
            ready_vfs: 1,
            ..Default::default()
        }),
        ..Default::default()
    };
    let vf = SummaryDevice {
        address: "0000:61:00.2".into(),
        vendor_id: "0x15b3".into(),
        device_id: "0x101e".into(),
        class_id: "0x020000".into(),
        ready: true,
        physfn: Some(PhysFn {
            address: pf.address.clone(),
            vendor_id: pf.vendor_id.clone(),
            device_id: pf.device_id.clone(),
            class_id: pf.class_id.clone(),
        }),
        ..Default::default()
    };
    n.status.topology = Some(TopologySummary {
        devices: vec![pf, vf],
        ..n.status.topology.clone().unwrap_or_default()
    });
    nodes.put(&n).unwrap();
    let pa = h.project("pa");
    let (alice, net) = (h.user("alice"), h.user("net"));
    h.link(
        "role.owner",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("grant.host-paths", Ent::User(alice.clone()), Ent::Cluster);
    h.link("role.net-admin", Ent::User(net.clone()), Ent::Cluster);
    let (a, na) = (As::Bearer(h.token(&alice)), As::Bearer(h.token(&net)));
    let mut body = vm_body("v1", "pa");
    body["devices"] = json!([{ "pool": "cx7-vfs" }]);
    let (s, v, _) = h.call("POST", "/vms", Some(body), &a).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(
        v["vm"]["pool_devices"][0]["address"], "0000:61:00.2",
        "the VF, not the PF: {v}"
    );
    let path = "/nodes/local/devices/0000:61:00.0/sriov";
    let (s, _, _) = h.call("POST", path, Some(json!({ "vfs": 0 })), &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "owners don't change VFs");
    let (s, v, _) = h.call("POST", path, Some(json!({ "vfs": 0 })), &na).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v.to_string().contains("0000:61:00.2 is held by VM v1"),
        "{v}"
    );
}

/// spec/27-gpu-vms.md §3: `gpus` expands to a pool request, `aligned` and the
/// pool's per-device sizing; what the VM gives itself wins; a missing pool
/// name with several GPU pools, NVLink without a fabric, and no sizing at
/// all are refused.
#[tokio::test]
async fn gpu_requests_expand_from_the_pool() {
    use glidex_control_plane::config::{PciGrant, PciPool, PerDevice, PoolMatch};
    use glidex_control_plane::topology::{SummaryDevice, TopologySummary};
    let pool = |name: &str, device: &str, per: Option<PerDevice>| PciPool {
        name: name.into(),
        class: Some("gpu".into()),
        matches: PoolMatch {
            vendor_id: Some("0x10de".into()),
            device_id: Some(device.into()),
            ..Default::default()
        },
        nodes: vec![],
        prepare: false,
        per_device: per,
        bar_mib: None,
        power_save: true,
        switch_p2p: false,
    };
    let pools = vec![
        pool(
            "a100",
            "0x20b0",
            Some(PerDevice {
                vcpus: 2,
                memory_mib: 256,
                hugepages: None,
                cpu_policy: None,
            }),
        ),
        pool("t4", "0x1eb8", None),
    ];
    let grant = |p: &str| PciGrant {
        bdf: None,
        pool: Some(p.into()),
        projects: vec!["pa".into()],
        tenants: vec![],
        node: None,
    };
    let h = harness_with(|c| {
        c.pci.pools = pools.clone();
        c.pci.allow = vec![grant("a100"), grant("t4")];
    });
    h.app.manager.report_self().unwrap();
    let nodes = h.app.manager.nodes();
    let mut n = nodes.get("local").unwrap().unwrap();
    let mut t = n.status.topology.clone().unwrap_or_default();
    // This host's first NUMA node, for the fake GPUs.
    let k = t.numa_nodes.first().map(|x| x.id).unwrap_or(0);
    let gpu = |a: &str, device: &str| SummaryDevice {
        address: a.into(),
        vendor_id: "0x10de".into(),
        device_id: device.into(),
        class_id: "0x030200".into(),
        numa_node: Some(k),
        ready: true,
        ..Default::default()
    };
    t.devices = vec![gpu("0000:87:00.0", "0x20b0"), gpu("0000:90:00.0", "0x1eb8")];
    for d in ["0000:87:00.0", "0000:90:00.0"] {
        t.device_numa.insert(d.into(), k);
    }
    n.status.topology = Some(TopologySummary { ..t });
    nodes.put(&n).unwrap();
    let pa = h.project("pa");
    let alice = h.user("alice");
    h.link("role.owner", Ent::User(alice.clone()), Ent::Project(pa));
    h.link("grant.host-paths", Ent::User(alice.clone()), Ent::Cluster);
    let a = As::Bearer(h.token(&alice));
    let body = |name: &str, gpus: Value| {
        let mut b = vm_body(name, "pa");
        let o = b.as_object_mut().unwrap();
        o.remove("vcpu_count");
        o.remove("mem_size_mib");
        o.insert("gpus".into(), gpus);
        b
    };
    let (s, v, _) = h
        .call(
            "POST",
            "/vms",
            Some(body("g1", json!({"count": 1, "pool": "a100"}))),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let vm = &v["vm"];
    assert_eq!(
        (vm["vcpu_count"].as_u64(), vm["mem_size_mib"].as_u64()),
        (Some(2), Some(256)),
        "{v}"
    );
    assert_eq!(vm["numa_policy"], "NUMA_POLICY_ALIGNED", "{v}");
    assert_eq!(vm["devices"], json!([{"pool": "a100", "count": 1}]), "{v}");
    // No fabric: an absent `nvlink` is false (spec/27-gpu-vms.md G11).
    assert_eq!(
        vm["gpus"],
        json!({"count": 1, "pool": "a100", "nvlink": false}),
        "{v}"
    );
    assert_eq!(vm["pool_devices"][0]["address"], "0000:87:00.0", "{v}");
    // Its own sizing wins.
    let mut b = body("g2", json!({"count": 1, "pool": "t4"}));
    b["vcpu_count"] = json!(4);
    b["mem_size_mib"] = json!(512);
    let (s, v, _) = h.call("POST", "/vms", Some(b), &a).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["vm"]["vcpu_count"], 4, "{v}");
    for (gpus, why) in [
        (json!({"count": 1}), "name the pool, one of a100, t4"),
        (
            json!({"count": 1, "pool": "t4"}),
            "set per_device on pool t4",
        ),
        (
            json!({"count": 1, "pool": "a100", "nvlink": true}),
            "NVLink needs a fabric (Fabric Manager, spec/27-gpu-vms.md §7), and pool a100 has none",
        ),
        (json!({"count": 0, "pool": "a100"}), "at least 1"),
        (json!({"count": 1, "pool": "h100"}), "no device pool h100"),
    ] {
        let (s, v, _) = h
            .call("POST", "/vms", Some(body("bad", gpus.clone())), &a)
            .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{gpus}: {v}");
        assert!(v.to_string().contains(why), "{gpus}: {v}");
    }
}

/// spec/32-live-migration.md LM0: starting a VM on a named node is
/// `placeVm`'s, as placing it is. A project owner, who may start the VM,
/// is refused, and the VM stays stopped; the plain start still works.
#[tokio::test]
async fn starting_on_a_node_takes_place_vm() {
    let h = harness();
    let pa = h.project("pa");
    let owner = h.user("owner");
    h.link("role.owner", Ent::User(owner.clone()), Ent::Project(pa));
    h.link("grant.host-paths", Ent::User(owner.clone()), Ent::Cluster);
    let o = As::Bearer(h.token(&owner));
    let (s, vm, _) = h.call("POST", "/vms", Some(vm_body("v1", "pa")), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    for node in ["local", "elsewhere"] {
        let (s, v, _) = h
            .call(
                "POST",
                &format!("/vms/{id}/start?node={node}&wait=0"),
                None,
                &o,
            )
            .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{node}: {v}");
    }
    let (_, v, _) = h.call("GET", &format!("/vms/{id}"), None, &o).await;
    let desired = vm_of(&v)["desired_state"].as_str().unwrap_or_default();
    assert!(desired.to_ascii_lowercase().ends_with("stopped"), "{v}");
}

/// spec/32-live-migration.md decision 2: migrating, and checking whether
/// a VM could, is `migrateVm`'s, a cluster operator's. A project owner is
/// refused both, and learns nothing about the nodes.
#[tokio::test]
async fn migrating_takes_migrate_vm() {
    let h = harness();
    let pa = h.project("pa");
    let owner = h.user("owner");
    h.link("role.owner", Ent::User(owner.clone()), Ent::Project(pa));
    h.link("grant.host-paths", Ent::User(owner.clone()), Ent::Cluster);
    let o = As::Bearer(h.token(&owner));
    let (s, vm, _) = h.call("POST", "/vms", Some(vm_body("v1", "pa")), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    for body in [json!({ "check": true }), json!({ "node": "elsewhere" })] {
        let (s, v, _) = h
            .call(
                "POST",
                &format!("/vms/{id}/migrate"),
                Some(body.clone()),
                &o,
            )
            .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{body}: {v}");
        assert!(v.get("check").is_none(), "{v}");
    }
}

/// A Ready qcow2 image record, of `project` or the cluster's.
fn image_record(
    id: &str,
    name: &str,
    project: Option<&str>,
) -> glidex_control_plane::images::Image {
    serde_json::from_value(json!({
        "id": id, "name": name, "project": project,
        "source": {"kind": "url", "url": "https://example.com/x.qcow2", "expected_sha256": null},
        "status": {"state": "ready"}, "format": "qcow2",
        "virtual_size_bytes": 1u64 << 30, "file_size_bytes": 1u64 << 20,
        "sha256": "0".repeat(64), "arch": "x86_64", "created_at": 1,
    }))
    .unwrap()
}

/// Project images (spec/36-image-service.md I2, I3, §9): read only in
/// their project, used by another project only once shared with it, shared
/// within a tenant only, and deleted by the project's editors.
#[tokio::test]
async fn project_images_stay_in_their_project_until_shared() {
    let h = harness();
    let (pa, pb) = (h.project("pa"), h.project("pb"));
    let acme = h
        .app
        .auth
        .tenants
        .create("acme", "Acme".into(), false)
        .unwrap()
        .id;
    let pc = h
        .app
        .manager
        .projects()
        .create_in(&acme, "pc", String::new(), None)
        .unwrap()
        .id;
    let (alice, bob) = (h.user("alice"), h.user("bob"));
    h.link(
        "role.editor",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    h.link(
        "role.editor",
        Ent::User(bob.clone()),
        Ent::Project(pb.clone()),
    );
    let (a, b) = (As::Bearer(h.token(&alice)), As::Bearer(h.token(&bob)));
    let m = &h.app.manager;
    m.__put_image_for_tests(&image_record("img-base", "base", None));
    m.__put_image_for_tests(&image_record("img-pa", "mine", Some(&pa)));

    let names = |v: &Value| -> Vec<String> {
        v["images"]
            .as_array()
            .map_or(&[][..], |a| &a[..])
            .iter()
            .map(|i| i["name"].as_str().unwrap().to_string())
            .collect()
    };
    // Each sees the cluster's image; only alice sees pa's.
    let (s, v, _) = h.call("GET", "/images", None, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(names(&v), ["base", "mine"], "{v}");
    let (_, v, _) = h.call("GET", "/images", None, &b).await;
    assert_eq!(names(&v), ["base"], "{v}");
    let (s, _, _) = h.call("GET", "/images/img-pa", None, &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, v, _) = h.call("GET", "/images/img-pa", None, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["project"], pa.as_str(), "{v}");

    // pb can't make a disk from pa's image, by id or by project/name.
    let disk = |image: &str| json!({"name": "d1", "project": pb, "image": image, "size_gib": 2});
    for key in ["img-pa", "pa/mine"] {
        let (s, v, _) = h.call("POST", "/disks", Some(disk(key)), &b).await;
        assert!(
            s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND,
            "{key}: {s} {v}"
        );
    }
    // A bare name is pb's own or a cluster image's, never pa's.
    let (s, _, _) = h.call("POST", "/disks", Some(disk("mine")), &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // bob can't share pa's image; alice shares it with pb.
    let share = |to: &str| json!({"shared_with": [to]});
    let (s, _, _) = h
        .call("PATCH", "/images/img-pa", Some(share(&pb)), &b)
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, v, _) = h
        .call("PATCH", "/images/img-pa", Some(share("pb")), &a)
        .await;
    // alice can't see pb by name: sharing names projects the caller sees.
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    h.link(
        "role.viewer",
        Ent::User(alice.clone()),
        Ent::Project(pb.clone()),
    );
    let (s, v, _) = h
        .call("PATCH", "/images/img-pa", Some(share("pb")), &a)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["shared_with"], json!([pb]), "{v}");
    // Never with another tenant's project.
    h.link(
        "role.viewer",
        Ent::User(alice.clone()),
        Ent::Project(pc.clone()),
    );
    let (s, v, _) = h
        .call("PATCH", "/images/img-pa", Some(share(&pc)), &a)
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    // A cluster image isn't shared: it is everyone's.
    let (s, _, _) = h
        .call("PATCH", "/images/img-base", Some(share(&pb)), &a)
        .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Shared: pb lists it with ?project= and makes a disk from it.
    let (_, v, _) = h
        .call("GET", &format!("/images?project={pb}"), None, &b)
        .await;
    assert_eq!(names(&v), ["base", "mine"], "{v}");
    let (s, v, _) = h.call("POST", "/disks", Some(disk("pa/mine")), &b).await;
    assert!(s.is_success(), "{s} {v}");

    // bob can't delete either image; alice deletes pa's (no disk of pa's
    // own links it).
    let (s, _, _) = h.call("DELETE", "/images/img-base", None, &b).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = h.call("DELETE", "/images/img-pa", None, &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// A bare name with `?project=` (spec/36-image-service.md I2, #859): that
/// project's own image, else a cluster image's; another project's image
/// only through a project the caller can see.
#[tokio::test]
async fn a_project_image_is_found_by_its_name_in_its_project() {
    let h = harness();
    let (pa, pb) = (h.project("pa"), h.project("pb"));
    let (alice, bob) = (h.user("alice"), h.user("bob"));
    h.link(
        "role.editor",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    h.link(
        "role.editor",
        Ent::User(bob.clone()),
        Ent::Project(pb.clone()),
    );
    let (a, b) = (As::Bearer(h.token(&alice)), As::Bearer(h.token(&bob)));
    let m = &h.app.manager;
    m.__put_image_for_tests(&image_record("img-base", "base", None));
    m.__put_image_for_tests(&image_record("img-pa", "mine", Some(&pa)));

    // Without a project a bare name is a cluster image's only.
    let (s, _, _) = h.call("GET", "/images/mine", None, &a).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // In pa (by id or by name) it is pa's; a cluster image's name still
    // works there.
    for p in [pa.as_str(), "pa"] {
        let (s, v, _) = h
            .call("GET", &format!("/images/mine?project={p}"), None, &a)
            .await;
        assert_eq!(s, StatusCode::OK, "{p}: {v}");
        assert_eq!(v["image"]["id"], "img-pa", "{v}");
    }
    let (s, v, _) = h.call("GET", "/images/base?project=pa", None, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["id"], "img-base", "{v}");
    // bob finds nothing of pa's, naming pa or his own project.
    for p in ["pa", pb.as_str()] {
        let (s, v, _) = h
            .call("GET", &format!("/images/mine?project={p}"), None, &b)
            .await;
        assert!(
            s == StatusCode::NOT_FOUND || s == StatusCode::FORBIDDEN,
            "{p}: {s} {v}"
        );
        let (s, v, _) = h
            .call("DELETE", &format!("/images/mine?project={p}"), None, &b)
            .await;
        assert!(
            s == StatusCode::NOT_FOUND || s == StatusCode::FORBIDDEN,
            "{p}: {s} {v}"
        );
    }
    // Sharing and deleting by name in pa.
    let (s, v, _) = h
        .call(
            "PATCH",
            "/images/mine",
            Some(json!({"shared_with": [], "project": "pa"})),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v, _) = h
        .call("DELETE", "/images/mine?project=pa&wait=5", None, &a)
        .await;
    assert!(s.is_success(), "{s} {v}");
    if s == StatusCode::NO_CONTENT {
        let (s, _, _) = h.call("GET", "/images/img-pa", None, &a).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    } else {
        assert_eq!(v["image"]["id"], "img-pa", "{v}");
    }
}

/// Uploads (spec/36-image-service.md §4, §5, IM1 task 3) on a host without
/// a cluster: a project's editor starts one, sends its ranges in any order,
/// reads what came, and finishes it into a checked project image; missing
/// bytes, a wrong digest, a cluster image's name and the quota are refused.
#[tokio::test]
async fn an_upload_becomes_a_checked_project_image() {
    if !glidex_control_plane::images::qemu_img::QEMU_IMG.available() {
        eprintln!("qemu-img not available: skipped");
        return;
    }
    // SAFETY: test-only; the check runs in this process (no unit here).
    unsafe { std::env::set_var("GLIDEX_IMAGE_CHECK", "in-process") };
    let h = harness();
    let pa = h.project("pa");
    let (alice, bob) = (h.user("alice"), h.user("bob"));
    h.link(
        "role.editor",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    let (a, b) = (As::Bearer(h.token(&alice)), As::Bearer(h.token(&bob)));
    h.app
        .manager
        .__put_image_for_tests(&image_record("img-base", "base", None));

    // A raw disk image of 3 MiB, sent as three ranges, last first.
    let data: Vec<u8> = (0..3u32 << 20).map(|i| (i % 251) as u8).collect();
    let sha = {
        use sha2::Digest;
        sha2::Sha256::digest(&data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let start = |name: &str, sha: Option<&str>| json!({"name": name, "size_bytes": data.len(), "sha256": sha});
    let path = format!("/projects/{pa}/images/uploads");
    // A cluster image's name, another project's editor: refused.
    let (s, _, _) = h.call("POST", &path, Some(start("base", None)), &a).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _, _) = h.call("POST", &path, Some(start("up", None)), &b).await;
    assert!(
        s == StatusCode::FORBIDDEN || s == StatusCode::NOT_FOUND,
        "{s}"
    );
    let (s, v, _) = h
        .call("POST", &path, Some(start("up", Some(&sha))), &a)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["image"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        v["image"]["status"]["state"], "IMAGE_STATE_UPLOADING",
        "{v}"
    );
    assert_eq!(
        v["max_range_bytes"],
        json!((16u64 << 20).to_string()),
        "{v}"
    );

    let mib = 1usize << 20;
    let put = |from: usize, to: usize| {
        (
            data[from..to].to_vec(),
            vec![(
                "content-range",
                format!("bytes {}-{}/{}", from, to - 1, data.len()),
            )],
        )
    };
    let uri = format!("/images/uploads/{id}");
    for (from, to) in [(2 * mib, 3 * mib), (0, mib)] {
        let (body, hd) = put(from, to);
        let (s, v) = h.call_raw("PUT", &uri, body, &hd, &a).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    // Others can't send bytes into it.
    let (body, hd) = put(mib, 2 * mib);
    let (s, _) = h.call_raw("PUT", &uri, body, &hd, &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // A gap: finishing waits for the bytes and ends nothing.
    let (s, v, _) = h.call("GET", &uri, None, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["received_bytes"], json!((2 * mib).to_string()), "{v}");
    let (s, v, _) = h.call("POST", &format!("{uri}/finish"), None, &a).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    // A range past the end, or one whose length isn't what it says.
    let (s, _) = h
        .call_raw(
            "PUT",
            &uri,
            vec![0; 10],
            &[(
                "content-range",
                format!("bytes {}-{}/*", data.len(), data.len() + 9),
            )],
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = h
        .call_raw(
            "PUT",
            &uri,
            vec![0; 9],
            &[("content-range", "bytes 0-9/*".to_string())],
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (body, hd) = put(mib, 2 * mib);
    let (s, v) = h.call_raw("PUT", &uri, body, &hd, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v, _) = h.call("POST", &format!("{uri}/finish"), None, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["status"]["state"], "IMAGE_STATE_READY", "{v}");
    assert_eq!(v["image"]["format"], "DISK_FORMAT_QCOW2", "{v}");
    assert_eq!(
        v["image"]["virtual_size_bytes"],
        json!((3 * mib).to_string()),
        "{v}"
    );
    assert_eq!(
        v["image"]["verified"], true,
        "the declared digest matched: {v}"
    );
    assert!(v["image"]["upload"].is_null(), "the session ended: {v}");
    // It is pa's image now: alice makes a disk from it by name.
    let disk = json!({"name": "d", "project": pa, "image": "up", "size_gib": 1});
    let (s, v, _) = h.call("POST", "/disks", Some(disk), &a).await;
    assert!(s.is_success(), "{s} {v}");

    // A wrong digest fails the image.
    let (s, v, _) = h
        .call("POST", &path, Some(start("bad", Some(&"0".repeat(64)))), &a)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let bad = v["image"]["id"].as_str().unwrap().to_string();
    let buri = format!("/images/uploads/{bad}");
    let (body, hd) = put(0, data.len());
    let (s, v) = h.call_raw("PUT", &buri, body, &hd, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v, _) = h.call("POST", &format!("{buri}/finish"), None, &a).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (_, v, _) = h.call("GET", &format!("/images/{bad}"), None, &a).await;
    assert_eq!(v["image"]["status"]["state"], "IMAGE_STATE_FAILED", "{v}");

    // The quota: 50 GiB by default counts a new upload's size.
    let huge = json!({"name": "huge", "size_bytes": 60u64 << 30});
    let (s, v, _) = h.call("POST", &path, Some(huge), &a).await;
    assert!(
        s == StatusCode::FORBIDDEN || s == StatusCode::BAD_REQUEST,
        "over the quota or the size limit: {s} {v}"
    );
}

/// A kernel upload (spec/36-image-service.md §4, IM1 task 4): the kernel
/// and its initramfs in one upload, split and checked as a pulled kernel
/// image is; a wrong initramfs digest fails it; firmware isn't uploaded.
#[tokio::test]
async fn a_kernel_upload_carries_its_initramfs() {
    let h = harness();
    let pa = h.project("pa");
    let alice = h.user("alice");
    h.link(
        "role.editor",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    let a = As::Bearer(h.token(&alice));
    let hex = |d: &[u8]| -> String {
        use sha2::Digest;
        sha2::Sha256::digest(d)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    // A stand-in x86_64 bzImage header (never booted).
    let mut kernel = vec![0u8; 32 * 1024];
    kernel[0x202..0x206].copy_from_slice(b"HdrS");
    kernel[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes());
    kernel[0x236..0x238].copy_from_slice(&0x7fu16.to_le_bytes());
    kernel[0x20e..0x210].copy_from_slice(&0x200u16.to_le_bytes());
    let v = b"6.8.0-90-generic (buildd@test) #1 SMP";
    kernel[0x400..0x400 + v.len()].copy_from_slice(v);
    let initrd: Vec<u8> = (0..5000u32).map(|i| (i % 7) as u8).collect();
    let both: Vec<u8> = kernel.iter().chain(&initrd).copied().collect();
    let path = format!("/projects/{pa}/images/uploads");
    let start = |name: &str, initrd_sha: String| {
        json!({
            "name": name, "kind": "IMAGE_KIND_KERNEL", "arch": "ARCH_X86_64",
            "size_bytes": kernel.len(), "sha256": hex(&kernel),
            "initrd_size_bytes": initrd.len(), "initrd_sha256": initrd_sha,
            "cmdline": "console=ttyS0",
        })
    };
    let send = |id: &str| {
        let id = id.to_string();
        let body = both.clone();
        let hd = vec![(
            "content-range",
            format!("bytes 0-{}/{}", body.len() - 1, body.len()),
        )];
        (format!("/images/uploads/{id}"), body, hd)
    };

    let (s, v, _) = h
        .call("POST", &path, Some(start("vmlinuz", hex(&initrd))), &a)
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["image"]["id"].as_str().unwrap().to_string();
    assert_eq!(v["image"]["kind"], "IMAGE_KIND_KERNEL", "{v}");
    let (uri, body, hd) = send(&id);
    let (s, v) = h.call_raw("PUT", &uri, body, &hd, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v, _) = h.call("POST", &format!("{uri}/finish"), None, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let img = &v["image"];
    assert_eq!(img["status"]["state"], "IMAGE_STATE_READY", "{v}");
    assert_eq!(img["kernel"]["release"], "6.8.0-90-generic", "{v}");
    assert_eq!(img["kernel"]["cmdline"], "console=ttyS0", "{v}");
    assert_eq!(img["kernel"]["initrd"]["sha256"], hex(&initrd), "{v}");
    assert_eq!(img["sha256"], hex(&kernel), "the kernel's own digest: {v}");

    // A wrong initramfs digest fails the image.
    let (s, v, _) = h
        .call(
            "POST",
            &path,
            Some(start("vmlinuz-bad", "0".repeat(64))),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let bad = v["image"]["id"].as_str().unwrap().to_string();
    let (uri, body, hd) = send(&bad);
    let (s, _) = h.call_raw("PUT", &uri, body, &hd, &a).await;
    assert_eq!(s, StatusCode::OK);
    let (s, v, _) = h.call("POST", &format!("{uri}/finish"), None, &a).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["message"].as_str().unwrap().contains("initramfs"), "{v}");

    // Firmware is pulled by an operator, never uploaded; an initramfs goes
    // only with a kernel.
    for body in [
        json!({"name": "fw", "kind": "IMAGE_KIND_FIRMWARE", "size_bytes": 4096}),
        json!({"name": "d", "size_bytes": 4096, "initrd_size_bytes": 10}),
    ] {
        let (s, v, _) = h.call("POST", &path, Some(body), &a).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    }
}

/// Publishing (spec/36-image-service.md §4, IM1 task 7): an image admin
/// who can read a project image publishes it as a cluster image, under a
/// name no image has; a project's editor can't, nor an image admin who
/// can't read it. Everyone then reads it; the project image stays.
#[tokio::test]
async fn a_project_image_is_published_as_a_cluster_image() {
    let h = harness();
    let (pa, pb) = (h.project("pa"), h.project("pb"));
    let (alice, bob, carol, dave) = (
        h.user("alice"),
        h.user("bob"),
        h.user("carol"),
        h.user("dave"),
    );
    h.link(
        "role.editor",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    h.link(
        "role.editor",
        Ent::User(bob.clone()),
        Ent::Project(pb.clone()),
    );
    h.link("role.image-admin", Ent::User(carol.clone()), Ent::Cluster);
    h.link(
        "role.viewer",
        Ent::User(carol.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("role.image-admin", Ent::User(dave.clone()), Ent::Cluster);
    let [a, b, c, d] = [&alice, &bob, &carol, &dave].map(|u| As::Bearer(h.token(u)));
    h.app
        .manager
        .__put_image_for_tests(&image_record("img-base", "base", None));

    // A kernel uploaded into pa (no qemu-img needed).
    let hex = |d: &[u8]| -> String {
        use sha2::Digest;
        sha2::Sha256::digest(d)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let mut kernel = vec![0u8; 32 * 1024];
    kernel[0x202..0x206].copy_from_slice(b"HdrS");
    kernel[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes());
    kernel[0x236..0x238].copy_from_slice(&0x7fu16.to_le_bytes());
    let start = json!({"name": "vmlinuz", "kind": "IMAGE_KIND_KERNEL", "arch": "ARCH_X86_64",
        "size_bytes": kernel.len(), "sha256": hex(&kernel)});
    let (s, v, _) = h
        .call(
            "POST",
            &format!("/projects/{pa}/images/uploads"),
            Some(start),
            &a,
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["image"]["id"].as_str().unwrap().to_string();
    let hd = [(
        "content-range",
        format!("bytes 0-{}/{}", kernel.len() - 1, kernel.len()),
    )];
    let uri = format!("/images/uploads/{id}");
    let (s, v) = h.call_raw("PUT", &uri, kernel.clone(), &hd, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v, _) = h.call("POST", &format!("{uri}/finish"), None, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    let publish = format!("/images/{id}/publish");
    let named = |n: &str| Some(json!({"name": n}));
    // Its project's editor isn't an image admin; an image admin who can't
    // read it doesn't find it; another project can't see it yet.
    let (s, _, _) = h.call("POST", &publish, named("vmlinuz-shared"), &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = h.call("POST", &publish, named("vmlinuz-shared"), &d).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = h.call("GET", &format!("/images/{id}"), None, &b).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // A name an image has, the project image's own included (I2).
    for taken in ["vmlinuz", "base"] {
        let (s, v, _) = h.call("POST", &publish, named(taken), &c).await;
        assert_eq!(s, StatusCode::CONFLICT, "{taken}: {v}");
    }

    let (s, v, _) = h.call("POST", &publish, named("vmlinuz-shared"), &c).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let img = &v["image"];
    let pid = img["id"].as_str().unwrap().to_string();
    assert_ne!(pid, id);
    assert!(img["project"].is_null(), "a cluster image: {v}");
    assert_eq!(img["status"]["state"], "IMAGE_STATE_READY", "{v}");
    assert_eq!(img["sha256"], hex(&kernel), "the same bytes: {v}");
    assert_eq!(img["source"]["published"]["image_id"], id.as_str(), "{v}");
    assert_eq!(img["source"]["published"]["project"], pa.as_str(), "{v}");
    // Another project reads it, by id and by name; pa's image stays its own.
    let (s, v, _) = h.call("GET", "/images/vmlinuz-shared", None, &b).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v, _) = h.call("GET", &format!("/images/{id}"), None, &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["project"], pa.as_str(), "{v}");
    // A cluster image isn't published again.
    let (s, _, _) = h
        .call(
            "POST",
            &format!("/images/{pid}/publish"),
            named("again"),
            &c,
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // A published image whose link this node hasn't made yet (as on a node
    // of a cluster) keeps the bytes when its project image is deleted: the
    // link is made before the project image's files go.
    let (s, v, _) = h.call("GET", &format!("/images/{pid}"), None, &c).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let linked = std::path::PathBuf::from(v["image"]["path"].as_str().expect("a path"));
    std::fs::remove_file(&linked).unwrap();
    let (s, v, _) = h.call("DELETE", &format!("/images/{id}"), None, &a).await;
    assert!(s.is_success(), "{s} {v}");
    let (s, _, _) = h.call("GET", &format!("/images/{id}"), None, &a).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "the project image is gone");
    assert_eq!(
        std::fs::read(&linked).unwrap(),
        kernel,
        "linked before it went"
    );
    let (s, v, _) = h.call("GET", &format!("/images/{pid}"), None, &b).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["image"]["status"]["state"], "IMAGE_STATE_READY", "{v}");
}

/// Checkpoints (spec/33-agent-sandboxes.md SB1) are authorized on their
/// VM (D20): its operators take and delete them (`checkpointVm`, D19), its
/// readers see them, anyone else doesn't learn they exist. A VM must be
/// running to be checkpointed, and can't be deleted while it has
/// checkpoints (D21).
#[tokio::test(flavor = "multi_thread")]
async fn checkpoints_are_their_vms_operators() {
    use glidex_control_plane::sandbox::checkpoint::{self, Checkpoint};
    let h = harness();
    let pa = h.project("pa");
    let owner = h.user("owner");
    let viewer = h.user("viewer");
    let stranger = h.user("stranger");
    h.link(
        "role.owner",
        Ent::User(owner.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("grant.host-paths", Ent::User(owner.clone()), Ent::Cluster);
    h.link(
        "role.viewer",
        Ent::User(viewer.clone()),
        Ent::Project(pa.clone()),
    );
    let (o, v, x) = (
        As::Bearer(h.token(&owner)),
        As::Bearer(h.token(&viewer)),
        As::Bearer(h.token(&stranger)),
    );
    let (s, vm, _) = h.call("POST", "/vms", Some(vm_body("v1", "pa")), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    let take = format!("/vms/{id}/checkpoints");

    // A stopped VM can't be checkpointed; a viewer may not try.
    let (s, e, _) = h.call("POST", &take, None, &o).await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(
        e["message"].as_str().unwrap().contains("not running"),
        "{e}"
    );
    let (s, _, _) = h.call("POST", &take, None, &v).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = h.call("POST", &take, None, &x).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // Forks' token lifetime is 5 min to 1 h (D30).
    for t in [299, 3_601] {
        let (s, e, _) = h
            .call("POST", &take, Some(json!({ "token_ttl": t })), &o)
            .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{t}: {e}");
    }
    let (s, _, _) = h
        .call("POST", &take, Some(json!({ "token_ttl": 300 })), &o)
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "in range: on to the VM's state");

    // One its node took (the store as the controller leaves it).
    let mut c = Checkpoint::new("c1".into(), id.clone(), pa.clone(), "local".into(), 1);
    c.token_ttl = Some(300);
    checkpoint::create(&h.app.manager.database(), &c).unwrap();
    let (s, l, _) = h.call("GET", &take, None, &v).await;
    assert_eq!(s, StatusCode::OK, "{l}");
    assert_eq!(l["checkpoints"][0]["id"], "c1", "{l}");
    assert_eq!(
        l["checkpoints"][0]["phase"], "CHECKPOINT_PHASE_PENDING",
        "{l}"
    );
    let (s, g, _) = h.call("GET", "/checkpoints/c1", None, &v).await;
    assert_eq!(s, StatusCode::OK, "{g}");
    assert_eq!(g["checkpoint"]["vm_name"], "v1", "{g}");
    assert_eq!(g["checkpoint"]["token_ttl"], "300", "{g}");
    let (s, _, _) = h.call("GET", "/checkpoints/c1", None, &x).await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "a stranger doesn't learn it exists"
    );
    let (s, _, _) = h.call("GET", "/checkpoints/nope", None, &o).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Its VM stays while it does.
    let (s, e, _) = h.call("DELETE", &format!("/vms/{id}"), None, &o).await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(
        e["message"].as_str().unwrap().contains("checkpoints: c1"),
        "{e}"
    );

    // Deleting is its operators': asked, its node removes it.
    let (s, _, _) = h.call("DELETE", "/checkpoints/c1", None, &v).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, d, _) = h.call("DELETE", "/checkpoints/c1", None, &o).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{d}");
    assert_eq!(d["checkpoint"]["deleting"], true, "{d}");
    assert!(
        checkpoint::find(&h.app.manager.database(), "c1")
            .unwrap()
            .unwrap()
            .deletion_requested_at
            .is_some()
    );
}

/// Forking a checkpoint (spec/33-agent-sandboxes.md §5.4) is its VM's
/// operators' (`forkCheckpoint`, D11, D19, D20); a checkpoint not ready is
/// refused, a count out of range is invalid; a checkpoint with forks can't
/// be deleted, and says which they are (D21).
#[tokio::test(flavor = "multi_thread")]
async fn forking_takes_fork_checkpoint_and_holds_the_checkpoint() {
    use glidex_control_plane::images::qemu_img::DiskFormat;
    use glidex_control_plane::images::{Disk, DiskOrigin};
    use glidex_control_plane::sandbox::checkpoint::{
        self, Checkpoint, CheckpointDisk, CheckpointPhase,
    };
    use glidex_control_plane::store::{Origin, TableId};
    let h = harness();
    let pa = h.project("pa");
    let owner = h.user("owner");
    let viewer = h.user("viewer");
    let stranger = h.user("stranger");
    h.link(
        "role.owner",
        Ent::User(owner.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("grant.host-paths", Ent::User(owner.clone()), Ent::Cluster);
    h.link(
        "role.viewer",
        Ent::User(viewer.clone()),
        Ent::Project(pa.clone()),
    );
    let (o, v, x) = (
        As::Bearer(h.token(&owner)),
        As::Bearer(h.token(&viewer)),
        As::Bearer(h.token(&stranger)),
    );
    let m = &h.app.manager;
    let disk = Disk::new(
        "d-root".into(),
        "labkit-root".into(),
        pa.clone(),
        DiskFormat::Raw,
        1 << 30,
        DiskOrigin::Blank,
    );
    m.database()
        .write(
            Origin::Api,
            |tx| -> Result<(), glidex_control_plane::store::StoreError> {
                tx.open_table(TableId::Disks.definition())?
                    .insert("d-root", serde_json::to_vec(&disk).unwrap().as_slice())?;
                Ok(())
            },
        )
        .unwrap();
    m.images()
        .sync_keys(TableId::Disks, &["d-root".to_string()]);
    let body = json!({
        "name": "labkit", "project": "pa", "vcpu_count": 1, "mem_size_mib": 128,
        "kernel_image_path": "/tmp/vmlinux", "kernel_args": "root=/dev/vda1",
        "root_disk": "d-root",
    });
    let (s, vm, _) = h.call("POST", "/vms", Some(body), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    let mut c = Checkpoint::new("c1".into(), id.clone(), pa.clone(), m.local_node_id(), 1);
    c.disks = vec![CheckpointDisk {
        disk: "d-root".into(),
        volume: "vol-root".into(),
        epoch: 1,
    }];
    checkpoint::create(&m.database(), &c).unwrap();

    let fork = "/checkpoints/c1/forks";
    let one = || Some(json!({"count": 1}));
    let (s, e, _) = h.call("POST", fork, one(), &o).await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(
        e["message"].as_str().unwrap().contains("isn't ready"),
        "{e}"
    );
    c.phase = CheckpointPhase::Ready;
    checkpoint::put_status(&m.database(), &c).unwrap();
    let (s, _, _) = h.call("POST", fork, one(), &v).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = h.call("POST", fork, one(), &x).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    for n in [0, 17] {
        let (s, e, _) = h.call("POST", fork, Some(json!({"count": n})), &o).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{e}");
    }
    let (s, f, _) = h.call("POST", fork, one(), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{f}");
    let f = &f["vms"][0];
    assert_eq!(f["name"], "labkit-fork-1", "{f}");
    assert_eq!(f["fork_of"]["checkpoint"], "c1", "{f}");
    assert_eq!(f["fork_of"]["root"], id.as_str(), "{f}");
    assert_eq!(f["restore_pending"], true, "{f}");

    let (s, e, _) = h.call("DELETE", "/checkpoints/c1", None, &o).await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert!(
        e["message"].as_str().unwrap().contains("labkit-fork-1"),
        "{e}"
    );
}

/// Bringing a fork's NIC up (spec/33-agent-sandboxes.md D14) changes the
/// VM: an editor's (`updateVm`), not a viewer's; a NIC the VM doesn't have
/// is refused.
#[tokio::test(flavor = "multi_thread")]
async fn bringing_a_nic_up_takes_update_vm() {
    let h = harness();
    let pa = h.project("pa");
    let owner = h.user("owner");
    let viewer = h.user("viewer");
    h.link(
        "role.owner",
        Ent::User(owner.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("grant.host-paths", Ent::User(owner.clone()), Ent::Cluster);
    h.link("role.viewer", Ent::User(viewer.clone()), Ent::Project(pa));
    let (o, v) = (As::Bearer(h.token(&owner)), As::Bearer(h.token(&viewer)));
    let (s, vm, _) = h.call("POST", "/vms", Some(vm_body("v1", "pa")), &o).await;
    assert_eq!(s, StatusCode::CREATED, "{vm}");
    let id = vm_of(&vm)["id"].as_str().unwrap().to_string();
    let up = format!("/vms/{id}/nics/0/up");
    let (s, _, _) = h.call("POST", &up, None, &v).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, e, _) = h.call("POST", &up, None, &o).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
    assert!(
        e["message"].as_str().unwrap().contains("has no NIC 0"),
        "{e}"
    );
}

/// The images' home (spec/36-image-service.md I6) is set with
/// `configureImages` (an image admin's), and only in a cluster.
#[tokio::test]
async fn the_images_home_is_an_image_admins_setting_for_a_cluster() {
    let h = harness();
    let pa = h.project("pa");
    let (alice, dave) = (h.user("alice"), h.user("dave"));
    h.link(
        "role.editor",
        Ent::User(alice.clone()),
        Ent::Project(pa.clone()),
    );
    h.link("role.image-admin", Ent::User(dave.clone()), Ent::Cluster);
    let (a, d) = (As::Bearer(h.token(&alice)), As::Bearer(h.token(&dave)));
    let uri = "/cluster/settings/images";
    let home = |h: &str| Some(json!({ "home": h }));

    let (s, _, _) = h.call("PUT", uri, home("local"), &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = h.call("GET", uri, None, &a).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // An image admin, on a host without a cluster: no home to set.
    let (s, v, _) = h.call("PUT", uri, home("local"), &d).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("for a cluster"),
        "{v}"
    );
    let (s, v, _) = h.call("PUT", uri, home(""), &d).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["settings"]["updated_by"].as_str().is_some(), "{v}");
}
