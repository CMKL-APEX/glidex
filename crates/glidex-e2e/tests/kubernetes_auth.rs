//! A Kubernetes API server that trusts the directory's VM identity tokens
//! (spec/29-workload-identity.md W19–W22, §13 WI2-k8s task 3: K1–K4), on
//! this host's glidex. k3s runs in a VM; two guests call it with their
//! identity tokens:
//!
//! 1. A k3s VM, given the directory's `AuthenticationConfiguration` (from
//!    `GET /directory/kubernetes-authentication`, as `gxctl directory
//!    kubernetes-auth` prints it) with `--kube-apiserver-arg`.
//! 2. **K1**: a guest of the test's project runs `kubectl auth whoami`
//!    with its token: `glidex:spiffe://…` and the two groups.
//! 3. **K2**: without a `RoleBinding` it may not list pods (`Forbidden`);
//!    with the project's group bound to `view` in a namespace, it may.
//! 4. **K3**: a token for another audience, and an expired one, are
//!    refused (`Unauthorized`).
//! 5. **K4**: a guest of another project (made for the test, on the same
//!    network by a share) is its own user, in its own groups, which the
//!    binding doesn't cover (`Forbidden`).
//!
//! The tokens stay in files in the guests: `kubectl` reads them through a
//! kubeconfig's `tokenFile`, and nothing prints them.
//!
//! Ignored by default: it needs a glidex on this host whose API socket the
//! user can use, with an issuer URL the VMs reach over HTTPS, KVM, the
//! image, a network with a way out (k3s and `kubectl` are downloaded), and
//! about 20 minutes, most of it waiting for a token to expire:
//!
//! ```text
//! GLIDEX_E2E_NETWORK=<net> cargo test -p glidex-e2e --test kubernetes_auth -- --ignored --nocapture
//! ```
//!
//! `GLIDEX_E2E_NETWORK` names the VMs' network; this host must reach the
//! guests on it. `GLIDEX_E2E_PROJECT`, `GLIDEX_E2E_IMAGE`,
//! `GLIDEX_E2E_FIRMWARE` and `GLIDEX_E2E_KEEP=1` as in `metadata.rs`;
//! `GLIDEX_E2E_K3S_CHANNEL` picks k3s's release channel (default `stable`;
//! it must be 1.34 or later).
//!
//! A glidex without the generator's route answers it `404`. For one, give
//! the configuration in `GLIDEX_E2E_K8S_AUTH_FILE` and the audience it
//! names in `GLIDEX_E2E_K8S_AUDIENCE` (otherwise the audience is the API
//! server's URL); the binding is then made with `kubectl create
//! rolebinding` for the group the token names.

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

/// A guest that calls the API server with its identity tokens.
struct Caller {
    ssh: Ssh,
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

    /// `kubectl` with the token in `/tmp/<file>`: its output, stderr
    /// included, and whether it succeeded.
    fn kubectl(&self, file: &str, args: &str) -> (bool, String) {
        let out = self
            .ssh
            .run(&format!("kubectl --kubeconfig /tmp/kc-{file} {args} 2>&1"));
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    /// A kubeconfig for the API server, reading the token from `/tmp/<file>`.
    fn kubeconfig(&self, api_url: &str, file: &str) {
        let kc = format!(
            "apiVersion: v1\nkind: Config\n\
             clusters: [{{name: k, cluster: {{server: {api_url:?}, certificate-authority: /tmp/k8s-ca.crt}}}}]\n\
             users: [{{name: g, user: {{tokenFile: /tmp/{file}}}}}]\n\
             contexts: [{{name: c, context: {{cluster: k, user: g}}}}]\n\
             current-context: c\n"
        );
        let out = self
            .ssh
            .run_with_input(&format!("cat > /tmp/kc-{file}"), kc.as_bytes());
        assert!(out.status.success(), "writing the kubeconfig");
    }

    /// `kubectl auth whoami`: the user's name and groups.
    fn whoami(&self, file: &str) -> (String, Vec<String>) {
        let (ok, out) = self.kubectl(file, "auth whoami -o json");
        assert!(ok, "kubectl auth whoami: {out}");
        let v: Value = serde_json::from_str(&out).unwrap_or_else(|_| panic!("whoami: {out}"));
        let u = &v["status"]["userInfo"];
        let groups = u["groups"]
            .as_array()
            .map(|g| {
                g.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        (
            u["username"].as_str().unwrap_or_default().to_string(),
            groups,
        )
    }
}

/// `kubectl` matching the server, into the guest.
fn install_kubectl(ssh: &Ssh, version: &str) {
    ssh.check(&format!(
        "arch=$(dpkg --print-architecture); \
         curl -sfLo /tmp/kubectl https://dl.k8s.io/release/{version}/bin/linux/$arch/kubectl \
         && sudo install -m 0755 /tmp/kubectl /usr/local/bin/kubectl"
    ));
}

#[test]
#[ignore = "needs this host's glidex with an issuer URL, KVM, and a way out for the VMs"]
fn a_kubernetes_api_server_trusts_vm_identity_tokens() {
    let api = Api::Local(API_SOCKET.into());
    let project = env("GLIDEX_E2E_PROJECT", "default");
    let network =
        std::env::var("GLIDEX_E2E_NETWORK").expect("GLIDEX_E2E_NETWORK: the VMs' network");
    let net_id = api.ok("GET", &format!("/networks/{network}"), None)["network"]["id"]
        .as_str()
        .expect("the network's id")
        .to_string();
    let tag = uuid::Uuid::new_v4().simple().to_string()[..6].to_string();
    let keydir = std::env::temp_dir().join(format!("gxe2e-k8s-{tag}"));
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

    step("a credential, and another project on the same network by a share");
    let cred = credential(&mut made, &project, format!("gxk8s{tag}"));
    let other = api.ok(
        "POST",
        "/projects",
        Some(&json!({ "name": format!("gxk8s-{tag}"), "description": "glidex-e2e kubernetes_auth; deleted at its end" })),
    );
    let other_id = other["project"]["id"]
        .as_str()
        .expect("a project")
        .to_string();
    made.other_project = Some(other_id.clone());
    let other_cred = credential(&mut made, &other_id, format!("gxk8sb{tag}"));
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

    let make = |made: &mut Made, name: String, project: &str, cred: &str, big: bool| {
        let body = json!({
            "name": name, "vcpu_count": if big { 2 } else { 1 },
            "mem_size_mib": if big { 4096 } else { 1024 },
            "image": env("GLIDEX_E2E_IMAGE", "ubuntu-26.04"),
            "firmware": env("GLIDEX_E2E_FIRMWARE", "cloudhv-edk2"),
            "root_disk_size_gib": if big { 20 } else { 10 },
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
        ssh
    };

    step("the k3s VM");
    let k3s = make(&mut made, format!("gxk8s-{tag}-k3s"), &project, &cred, true);
    let api_url = format!("https://{}:6443", k3s.host);
    let audience = env("GLIDEX_E2E_K8S_AUDIENCE", &api_url);

    step("a guest of this project; a token that will expire, asked for first");
    let a = Caller {
        ssh: make(&mut made, format!("gxk8s-{tag}-a"), &project, &cred, false),
    };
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
    let group = format!("glidex:project:{tenant}/{proj}");

    step("the directory's configuration, and k3s with it");
    let (status, generated) = api.call(
        "GET",
        &format!(
            "/directory/kubernetes-authentication?audience={}&tenant={tenant}&project={proj}",
            pct(&audience)
        ),
        None,
    );
    let (config, binding) = match status {
        200 => (
            generated["authentication_configuration"]
                .as_str()
                .expect("a configuration")
                .to_string(),
            generated["role_binding"].as_str().map(String::from),
        ),
        404 => {
            let f = std::env::var("GLIDEX_E2E_K8S_AUTH_FILE").expect(
                "this glidex has no /directory/kubernetes-authentication: set GLIDEX_E2E_K8S_AUTH_FILE",
            );
            eprintln!("no generator route on this glidex: the configuration from {f}");
            (std::fs::read_to_string(f).expect("the configuration"), None)
        }
        s => panic!("GET /directory/kubernetes-authentication answered {s}: {generated}"),
    };
    assert!(
        config.contains(&serde_json::to_string(&audience).unwrap()),
        "the configuration doesn't name the audience {audience}"
    );
    let out = k3s.run_with_input(
        "sudo install -d -m 0755 /etc/rancher/k3s && sudo tee /etc/rancher/k3s/glidex-auth.yaml >/dev/null",
        config.as_bytes(),
    );
    assert!(out.status.success(), "writing the configuration");
    k3s.check(
        "printf 'kube-apiserver-arg:\\n  - authentication-config=/etc/rancher/k3s/glidex-auth.yaml\\n' \
         | sudo tee /etc/rancher/k3s/config.yaml >/dev/null",
    );
    k3s.check(&format!(
        "curl -sfL https://get.k3s.io | sudo INSTALL_K3S_CHANNEL={} sh -s - >/tmp/k3s-install.log 2>&1 \
         || {{ tail -20 /tmp/k3s-install.log; false; }}",
        shell_quote(&env("GLIDEX_E2E_K3S_CHANNEL", "stable"))
    ));
    wait_for("the API server ready", Duration::from_secs(300), || {
        k3s.run("sudo k3s kubectl get --raw /readyz")
            .status
            .success()
            .then_some(())
    });
    let v: Value = serde_json::from_str(&k3s.check("sudo k3s kubectl version -o json")).unwrap();
    let git = v["serverVersion"]["gitVersion"]
        .as_str()
        .unwrap()
        .to_string();
    let minor: u32 = v["serverVersion"]["minor"]
        .as_str()
        .unwrap()
        .trim_end_matches('+')
        .parse()
        .unwrap();
    eprintln!("k3s {git}");
    assert!(
        minor >= 34,
        "k3s {git}: the v1 configuration needs 1.34 or later"
    );
    let kube_version = git.split('+').next().unwrap().to_string();
    let ca = k3s.check("sudo cat /var/lib/rancher/k3s/server/tls/server-ca.crt");
    let ns = format!("gxk8s-{tag}");
    k3s.check(&format!("sudo k3s kubectl create namespace {ns}"));

    let b = Caller {
        ssh: make(
            &mut made,
            format!("gxk8s-{tag}-b"),
            &other_id,
            &other_cred,
            false,
        ),
    };
    for c in [&a, &b] {
        install_kubectl(&c.ssh, &kube_version);
        assert!(
            c.ssh
                .run_with_input("cat > /tmp/k8s-ca.crt", ca.as_bytes())
                .status
                .success()
        );
    }
    for f in ["tok", "tok-old", "tok-aud"] {
        a.kubeconfig(&api_url, f);
    }
    b.kubeconfig(&api_url, "tok");

    step("K1: whoami shows the VM and its two groups");
    // A fresh one: the first may have waited out much of its life.
    let me = a.token("tok", &audience, None);
    let sub = me["sub"].as_str().unwrap().to_string();
    let (user, groups) = a.whoami("tok");
    eprintln!("user {user}, groups {groups:?}");
    assert_eq!(user, format!("glidex:{sub}"));
    assert!(sub.starts_with("spiffe://"), "{sub}");
    for g in [format!("glidex:tenant:{tenant}"), group.clone()] {
        assert!(groups.contains(&g), "{g} not in {groups:?}");
    }

    step("K2: no binding, no pods; the project's group bound to view, pods");
    let (ok, out) = a.kubectl("tok", &format!("-n {ns} get pods"));
    assert!(!ok && out.contains("Forbidden"), "without a binding: {out}");
    match binding {
        Some(b) => {
            let b = b.replace("<namespace>", &ns);
            assert!(b.contains(&group), "the binding doesn't name {group}: {b}");
            let out = k3s.run_with_input("sudo k3s kubectl apply -f -", b.as_bytes());
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        None => {
            k3s.check(&format!(
                "sudo k3s kubectl -n {ns} create rolebinding glidex-view --clusterrole=view --group={}",
                shell_quote(&group)
            ));
        }
    }
    let (ok, out) = wait_for("the binding to apply", Duration::from_secs(30), || {
        let r = a.kubectl("tok", &format!("-n {ns} get pods"));
        (!r.1.contains("Forbidden")).then_some(r)
    });
    assert!(ok, "with the binding: {out}");
    eprintln!("{}", out.trim());

    step("K3: another audience is refused");
    a.token("tok-aud", "gx-e2e-another-audience", None);
    let (ok, out) = a.kubectl("tok-aud", &format!("-n {ns} get pods"));
    assert!(
        !ok && out.contains("Unauthorized"),
        "another audience: {out}"
    );

    step("K4: a VM of another project is its own user, not in the binding");
    let them = b.token("tok", &audience, None);
    let (user_b, groups_b) = b.whoami("tok");
    eprintln!("user {user_b}, groups {groups_b:?}");
    assert_eq!(user_b, format!("glidex:{}", them["sub"].as_str().unwrap()));
    assert_ne!(user_b, user);
    let group_b = format!(
        "glidex:project:{}/{}",
        them["glidex"]["tenant"].as_str().unwrap(),
        them["glidex"]["project"].as_str().unwrap()
    );
    assert_ne!(group_b, group);
    assert!(groups_b.contains(&group_b), "{group_b} not in {groups_b:?}");
    let (ok, out) = b.kubectl("tok", &format!("-n {ns} get pods"));
    assert!(
        !ok && out.contains("Forbidden"),
        "the other project's VM: {out}"
    );

    step("K3: an expired token is refused");
    let start = Instant::now();
    while now() < old_exp + 30 {
        std::thread::sleep(Duration::from_secs(10));
    }
    eprintln!(
        "waited {} s for the 10-minute token to expire",
        start.elapsed().as_secs()
    );
    let (ok, out) = a.kubectl("tok-old", &format!("-n {ns} get pods"));
    assert!(
        !ok && out.contains("Unauthorized"),
        "an expired token: {out}"
    );
    // And the binding still holds for a fresh one.
    a.token("tok", &audience, None);
    let (ok, out) = a.kubectl("tok", &format!("-n {ns} get pods"));
    assert!(ok, "a fresh token after the wait: {out}");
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
