//! An OpenBao server that logs VMs in by their identity tokens
//! (spec/29-workload-identity.md W23–W26, §13 WI2-vault task 3: B1–B4), on
//! this host's glidex. OpenBao runs in a VM; two guests log in to it:
//!
//! 1. An OpenBao VM: a dev server (in memory, its root token made in that
//!    VM and never shown), a JWT auth mount and a project's role from
//!    `GET /directory/vault-authentication` (what `gxctl directory
//!    vault-auth` prints), with a policy templated on the alias metadata.
//! 2. **B1**: a guest of the test's project logs in with `bao write
//!    auth/jwt/login role=… jwt=-`; its entity alias is its `sub`, with
//!    `tenant`, `project` and `vm_name` as metadata.
//! 3. **B2**: it reads the secret under its project's path, and is refused
//!    under another project's.
//! 4. **B3**: a token for another audience, and an expired one (past the
//!    role's leeway), are refused.
//! 5. **B4**: a guest of another project (made for the test, on the same
//!    network by a share) can't log in with the first project's role.
//!
//! The identity and Vault tokens stay in files in the guests, passed on
//! standard input, and nothing prints them. The guests talk to the dev
//! server over plain HTTP on the test network, which is fine for a
//! server that lives only for this test.
//!
//! Ignored by default: it needs a glidex on this host whose API socket the
//! user can use, with an issuer URL the VMs reach over HTTPS, KVM, the
//! image, a network with a way out (OpenBao is downloaded), and about 20
//! minutes, most of it waiting for a token to expire:
//!
//! ```text
//! GLIDEX_E2E_NETWORK=<net> cargo test -p glidex-e2e --test vault_auth -- --ignored --nocapture
//! ```
//!
//! `GLIDEX_E2E_NETWORK` names the VMs' network; this host must reach the
//! guests on it. `GLIDEX_E2E_PROJECT`, `GLIDEX_E2E_IMAGE`,
//! `GLIDEX_E2E_FIRMWARE` and `GLIDEX_E2E_KEEP=1` as in `metadata.rs`;
//! `GLIDEX_E2E_OPENBAO` picks OpenBao's release (default `2.7.4`);
//! `GLIDEX_E2E_ISSUER_CA` is a PEM file of the issuer's CA when it isn't
//! publicly trusted.
//!
//! A glidex without the generator's route answers it `404`. For one, give
//! the two bodies, for the test's project with the policy
//! `glidex-project`, in `GLIDEX_E2E_VAULT_CONFIG` and
//! `GLIDEX_E2E_VAULT_ROLE`, and the audience the role names in
//! `GLIDEX_E2E_VAULT_AUDIENCE` (default `gx-e2e-openbao`).

use glidex_e2e::*;
use serde_json::{Value, json};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn step(what: &str) {
    eprintln!("\n==> {what}");
}

/// What this test made, removed at the end unless kept.
struct Made {
    api: Api<'static>,
    vms: Vec<String>,
    /// `(project, credential)`
    credentials: Vec<(String, String)>,
    /// The network shared with the other project, and that project's id.
    share: Option<(String, String)>,
    other_project: Option<String>,
    keydir: std::path::PathBuf,
    keep: bool,
}

impl Drop for Made {
    fn drop(&mut self) {
        if self.keep {
            eprintln!("GLIDEX_E2E_KEEP set: leaving VMs {:?}", self.vms);
            return;
        }
        let api = &self.api;
        for id in &self.vms {
            let _ = api.call("POST", &format!("/vms/{id}/stop?wait=60"), Some(&json!({})));
            let _ = api.delete_vm_purging(id, 120);
        }
        for (project, c) in &self.credentials {
            let _ = api.call(
                "DELETE",
                &format!("/credentials/{c}?project={project}"),
                None,
            );
        }
        if let Some((net, project)) = &self.share {
            let _ = api.call("DELETE", &format!("/networks/{net}/shares/{project}"), None);
        }
        if let Some(p) = &self.other_project {
            // At once, since its VM's disks were purged (spec/24-storage.md
            // S46); said either way, as it is left behind if not.
            let (st, v) = api.call("DELETE", &format!("/projects/{p}"), None);
            eprintln!("deleting project {p}: {st} {v}");
        }
        let _ = std::fs::remove_dir_all(&self.keydir);
    }
}

/// The claims of a JWT, unverified.
fn claims(jwt: &str) -> Value {
    use base64::Engine as _;
    let payload = jwt.trim().split('.').nth(1).expect("a JWT");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .expect("base64url");
    serde_json::from_slice(&bytes).expect("JWT claims are JSON")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// OpenBao's `.deb` for the VM's architecture, installed.
fn install_openbao(ssh: &Ssh, version: &str) {
    ssh.check(&format!(
        "arch=$(dpkg --print-architecture); \
         curl -sfLo /tmp/openbao.deb https://github.com/openbao/openbao/releases/download/v{version}/openbao_{version}_linux_$arch.deb \
         && sudo apt-get install -y -q /tmp/openbao.deb >/tmp/openbao-install.log 2>&1 \
         || {{ tail -20 /tmp/openbao-install.log; false; }}"
    ));
}

/// The OpenBao VM, where its root token lives.
struct Server {
    ssh: Ssh,
}

impl Server {
    /// `bao <args>` as root, with the root token from its file; `input` on
    /// standard input. Its output, stderr included, and whether it worked.
    fn bao(&self, args: &str, input: &[u8]) -> (bool, String) {
        let out = self.ssh.run_with_input(
            &format!(
                "sudo sh -c 'BAO_ADDR=http://127.0.0.1:8200 BAO_TOKEN=$(cat /root/bao-root) bao {args} 2>&1'"
            ),
            input,
        );
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    fn check(&self, args: &str, input: &[u8]) -> String {
        let (ok, out) = self.bao(args, input);
        assert!(ok, "bao {args}: {out}");
        out
    }
}

/// A guest that logs in with its identity tokens.
struct Caller {
    ssh: Ssh,
    addr: String,
}

impl Caller {
    /// Ask the metadata endpoint for an identity token into `/tmp/<file>`,
    /// and return its claims.
    fn token(&self, file: &str, audience: &str, ttl: Option<u32>) -> Value {
        let ttl = ttl
            .map(|t| format!(" --data-urlencode ttl={t}"))
            .unwrap_or_default();
        self.ssh.check(&format!(
            "umask 077; curl -sfG -H 'Metadata-Flavor: Glidex' --data-urlencode audience={}{ttl} \
             http://169.254.169.254/v1/identity > /tmp/{file}",
            shell_quote(audience)
        ));
        claims(&self.ssh.check(&format!("cat /tmp/{file}")))
    }

    /// `bao <args>` as the guest, with the Vault token from `/tmp/vt` if
    /// there is one: its output, stderr included, and whether it worked.
    fn bao(&self, args: &str) -> (bool, String) {
        let out = self.ssh.run(&format!(
            "export BAO_ADDR={}; test -s /tmp/vt && BAO_TOKEN=$(cat /tmp/vt) && export BAO_TOKEN; bao {args} 2>&1",
            self.addr
        ));
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    /// Log in with the identity token in `/tmp/<file>`, on standard input,
    /// keeping the Vault token in `/tmp/vt`: the login's `auth` without its
    /// token, or the error.
    fn login(&self, role: &str, file: &str) -> Result<Value, String> {
        let out = self.ssh.run(&format!(
            "umask 077; rm -f /tmp/vt; BAO_ADDR={} bao write -format=json auth/jwt/login role={} jwt=- \
             < /tmp/{file} > /tmp/login.json 2>/tmp/login.err \
             && python3 -c 'import json,sys; a=json.load(open(\"/tmp/login.json\"))[\"auth\"]; \
             open(\"/tmp/vt\",\"w\").write(a.pop(\"client_token\")); a.pop(\"accessor\",None); print(json.dumps(a))'; \
             s=$?; rm -f /tmp/login.json; cat /tmp/login.err >&2; exit $s",
            self.addr,
            shell_quote(role)
        ));
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if out.status.success() {
            Ok(serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("login: {stdout}")))
        } else {
            Err(format!("{stdout}{stderr}"))
        }
    }
}

#[test]
#[ignore = "needs this host's glidex with an issuer URL, KVM, and a way out for the VMs"]
fn an_openbao_server_logs_vms_in_by_their_identity_tokens() {
    let api = Api::Local(API_SOCKET.into());
    let project = env("GLIDEX_E2E_PROJECT", "default");
    let network =
        std::env::var("GLIDEX_E2E_NETWORK").expect("GLIDEX_E2E_NETWORK: the VMs' network");
    let net_id = api.ok("GET", &format!("/networks/{network}"), None)["network"]["id"]
        .as_str()
        .expect("the network's id")
        .to_string();
    let tag = uuid::Uuid::new_v4().simple().to_string()[..6].to_string();
    let keydir = std::env::temp_dir().join(format!("gxe2e-bao-{tag}"));
    std::fs::create_dir_all(&keydir).unwrap();
    let (key, public) = ssh_keypair(&keydir);
    let mut made = Made {
        api: Api::Local(API_SOCKET.into()),
        vms: Vec::new(),
        credentials: Vec::new(),
        share: None,
        other_project: None,
        keydir,
        keep: std::env::var("GLIDEX_E2E_KEEP").is_ok(),
    };
    let credential = |made: &mut Made, project: &str, name: String| {
        api.ok(
            "POST",
            "/credentials",
            Some(&json!({ "username": name, "ssh_authorized_keys": [public], "project": project })),
        );
        made.credentials.push((project.to_string(), name.clone()));
        name
    };
    let version = env("GLIDEX_E2E_OPENBAO", "2.7.4");
    let audience = env("GLIDEX_E2E_VAULT_AUDIENCE", "gx-e2e-openbao");

    step("a credential, and another project on the same network by a share");
    let cred = credential(&mut made, &project, format!("gxbao{tag}"));
    let other = api.ok(
        "POST",
        "/projects",
        Some(&json!({ "name": format!("gxbao-{tag}"), "description": "glidex-e2e vault_auth; deleted at its end" })),
    );
    let other_id = other["project"]["id"]
        .as_str()
        .expect("a project")
        .to_string();
    made.other_project = Some(other_id.clone());
    let other_cred = credential(&mut made, &other_id, format!("gxbaob{tag}"));
    api.ok(
        "POST",
        &format!("/networks/{net_id}/shares"),
        Some(&json!({ "project": other_id })),
    );
    made.share = Some((net_id.clone(), other_id.clone()));
    api.ok(
        "POST",
        &format!("/projects/{other_id}/network-shares/{net_id}/accept"),
        Some(&json!({})),
    );

    let make = |made: &mut Made, name: String, project: &str, cred: &str| {
        let body = json!({
            "name": name, "vcpu_count": 1, "mem_size_mib": 1024,
            "image": env("GLIDEX_E2E_IMAGE", "ubuntu-26.04"),
            "firmware": env("GLIDEX_E2E_FIRMWARE", "cloudhv-edk2"),
            "root_disk_size_gib": 10,
            "credential": cred, "project": project,
            "networks": [{ "network": net_id }],
            "kernel_image_path": "", "rootfs_path": "",
        });
        let vm = api.ok("POST", "/vms", Some(&body));
        let id = vm["vm"]["id"].as_str().unwrap().to_string();
        made.vms.push(id.clone());
        api.ok(
            "POST",
            &format!("/vms/{id}/start?wait=120"),
            Some(&json!({})),
        );
        let ip = wait_for("the VM's address", Duration::from_secs(120), || {
            let v = api.ok("GET", &format!("/vms/{id}"), None);
            v["vm"]["nics"][0]["ipv4"].as_str().map(String::from)
        });
        let ssh = Ssh {
            host: ip,
            user: cred.to_string(),
            key: key.clone(),
            jump: None,
        };
        wait_for("SSH to the VM", Duration::from_secs(300), || {
            ssh.reachable().then_some(())
        });
        wait_for("cloud-init done", Duration::from_secs(300), || {
            ssh.run("cloud-init status --wait >/dev/null 2>&1; test -e /var/lib/cloud/instance/boot-finished")
                .status
                .success()
                .then_some(())
        });
        install_openbao(&ssh, &version);
        ssh
    };

    step("the OpenBao VM, and a guest of this project");
    let bao_vm = make(&mut made, format!("gxbao-{tag}-bao"), &project, &cred);
    let addr = format!("http://{}:8200", bao_vm.host);
    let a = Caller {
        ssh: make(&mut made, format!("gxbao-{tag}-a"), &project, &cred),
        addr: addr.clone(),
    };
    // A token that will expire, asked for first.
    let old = a.token("tok-old", &audience, Some(600));
    let old_exp = old["exp"].as_u64().expect("exp");
    let me = a.token("tok", &audience, None);
    let tenant = me["glidex"]["tenant"]
        .as_str()
        .expect("a tenant")
        .to_string();
    let proj = me["glidex"]["project"]
        .as_str()
        .expect("a project")
        .to_string();

    step("the OpenBao dev server, its JWT mount and the project's role");
    let server = Server { ssh: bao_vm };
    // The root token goes to the server in an environment file, and its
    // banner (which repeats it) to nowhere: never on a command line or in
    // the journal.
    server.ssh.check(
        "sudo sh -c 'umask 077; t=$(openssl rand -hex 24); echo \"$t\" > /root/bao-root; \\
         printf \"BAO_DEV_ROOT_TOKEN_ID=%s\\nVAULT_DEV_ROOT_TOKEN_ID=%s\\n\" \"$t\" \"$t\" > /root/bao-env' && \
         sudo systemd-run --unit gx-bao -p EnvironmentFile=/root/bao-env -p StandardOutput=null \
         bao server -dev -dev-listen-address=0.0.0.0:8200 >/dev/null",
    );
    wait_for("OpenBao up", Duration::from_secs(60), || {
        server.bao("status", b"").0.then_some(())
    });
    eprintln!("{}", server.check("version", b"").trim());
    // The root token from the file works: the server took it.
    server.check("token lookup -format=json", b"");

    let mut q = format!(
        "/directory/vault-authentication?audience={}&tenant={tenant}&project={proj}&policies=glidex-project",
        pct(&audience)
    );
    if let Ok(f) = std::env::var("GLIDEX_E2E_ISSUER_CA") {
        let ca = std::fs::read_to_string(&f).expect("GLIDEX_E2E_ISSUER_CA");
        q.push_str(&format!("&certificate_authority={}", pct(&ca)));
    }
    let (status, generated) = api.call("GET", &q, None);
    let (config, role_name, role) = match status {
        200 => (
            generated["config"].as_str().expect("a config").to_string(),
            generated["role_name"]
                .as_str()
                .expect("a role name")
                .to_string(),
            generated["role"].as_str().expect("a role").to_string(),
        ),
        404 => {
            let read = |v: &str| {
                let f = std::env::var(v).unwrap_or_else(|_| {
                    panic!("this glidex has no /directory/vault-authentication: set {v}")
                });
                std::fs::read_to_string(f).expect("the body")
            };
            eprintln!("no generator route on this glidex: the bodies from files");
            (
                read("GLIDEX_E2E_VAULT_CONFIG"),
                format!("{tenant}-{proj}"),
                read("GLIDEX_E2E_VAULT_ROLE"),
            )
        }
        s => panic!("GET /directory/vault-authentication answered {s}: {generated}"),
    };
    let r: Value = serde_json::from_str(&role).expect("the role is JSON");
    assert_eq!(r["bound_audiences"], json!([audience]), "{role}");
    assert_eq!(r["token_policies"], json!(["glidex-project"]), "{role}");

    server.check("auth enable jwt", b"");
    server.check("write auth/jwt/config -", config.as_bytes());
    server.check(
        &format!("write auth/jwt/role/{role_name} -"),
        role.as_bytes(),
    );
    let mounts: Value = serde_json::from_str(&server.check("auth list -format=json", b"")).unwrap();
    let accessor = mounts["jwt/"]["accessor"]
        .as_str()
        .expect("the mount's accessor")
        .to_string();
    let m = format!("identity.entity.aliases.{accessor}.metadata");
    let policy = format!(
        "path \"secret/data/{{{{{m}.tenant}}}}/{{{{{m}.project}}}}/*\" {{\n  capabilities = [\"read\"]\n}}\n"
    );
    server.check("policy write glidex-project -", policy.as_bytes());
    let secrets: Value =
        serde_json::from_str(&server.check("secrets list -format=json", b"")).unwrap();
    if secrets.get("secret/").is_none() {
        server.check("secrets enable -path=secret -version=2 kv", b"");
    }
    let other_proj = format!("gxbao-{tag}");
    server.check(
        &format!("kv put secret/{tenant}/{proj}/db password=mine-{tag}"),
        b"",
    );
    server.check(
        &format!("kv put secret/{tenant}/{other_proj}/db password=theirs-{tag}"),
        b"",
    );

    step("B1: the guest logs in; its entity alias is its sub, with its metadata");
    let me = a.token("tok", &audience, None);
    let sub = me["sub"].as_str().unwrap().to_string();
    let auth = a.login(&role_name, "tok").expect("the login");
    eprintln!(
        "policies {}, metadata {}",
        auth["policies"], auth["metadata"]
    );
    let entity_id = auth["entity_id"].as_str().expect("an entity").to_string();
    let entity: Value = serde_json::from_str(&server.check(
        &format!("read -format=json identity/entity/id/{entity_id}"),
        b"",
    ))
    .unwrap();
    let alias = entity["data"]["aliases"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["mount_accessor"] == accessor.as_str()))
        .unwrap_or_else(|| panic!("no alias on the jwt mount: {entity}"))
        .clone();
    assert_eq!(alias["name"].as_str(), Some(sub.as_str()), "{alias}");
    assert_eq!(alias["metadata"]["tenant"].as_str(), Some(tenant.as_str()));
    assert_eq!(alias["metadata"]["project"].as_str(), Some(proj.as_str()));
    assert_eq!(
        alias["metadata"]["vm_name"].as_str(),
        Some(format!("gxbao-{tag}-a").as_str())
    );
    assert!(
        auth["policies"]
            .as_array()
            .is_some_and(|p| p.iter().any(|x| x == "glidex-project")),
        "{auth}"
    );

    step("B2: it reads its project's secret, not another project's");
    let (ok, out) = a.bao(&format!("kv get -field=password secret/{tenant}/{proj}/db"));
    assert!(
        ok && out.trim() == format!("mine-{tag}"),
        "its own secret: {out}"
    );
    let (ok, out) = a.bao(&format!(
        "kv get -field=password secret/{tenant}/{other_proj}/db"
    ));
    assert!(
        !ok && out.contains("permission denied"),
        "another project's: {out}"
    );

    step("B3: another audience is refused");
    a.token("tok-aud", "gx-e2e-another-audience", None);
    let e = a
        .login(&role_name, "tok-aud")
        .expect_err("another audience");
    eprintln!("{}", e.trim());

    step("B4: a VM of another project can't use this project's role");
    let b = Caller {
        ssh: make(&mut made, format!("gxbao-{tag}-b"), &other_id, &other_cred),
        addr,
    };
    let them = b.token("tok", &audience, None);
    assert_ne!(them["glidex"]["project"], me["glidex"]["project"]);
    let e = b
        .login(&role_name, "tok")
        .expect_err("the other project's VM");
    eprintln!("{}", e.trim());

    step("B3: an expired token is refused, past the role's leeway");
    let start = Instant::now();
    // Vault's expiration leeway (150 s) and clock skew leeway (60 s), and
    // a margin.
    while now() < old_exp + 240 {
        std::thread::sleep(Duration::from_secs(10));
    }
    eprintln!(
        "waited {} s for the 10-minute token to expire",
        start.elapsed().as_secs()
    );
    let e = a
        .login(&role_name, "tok-old")
        .expect_err("an expired token");
    eprintln!("{}", e.trim());
    // And a fresh one still logs in.
    a.token("tok", &audience, None);
    a.login(&role_name, "tok")
        .expect("a fresh token after the wait");
    drop(made);
}

/// Percent-encode a query value.
fn pct(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
