//! Pods calling glidex: a workload federation that trusts a Kubernetes
//! cluster's service account issuer (spec/19-tenancy.md §9; the
//! operator guide's *Workload federation*, its Kubernetes row). The reverse
//! of `kubernetes_auth.rs`.
//!
//! A Kubernetes API server is an issuer on a private address with its own
//! CA, so the glidex that trusts it needs `auth.federation.allow_private_issuers`
//! and the CA in its host's trust store. That is set on a glidex installed
//! for the test in a VM (as `nested_cluster.rs` does), never on this host's:
//!
//! 1. This host's glidex makes two VMs on one network: `g`, where glidex is
//!    installed from this workspace (`glidex-install --prebuilt`), and
//!    `k`, running k3s whose service account issuer is its own API URL,
//!    with discovery readable without credentials.
//! 2. On `g`, the federation is refused while private issuers aren't
//!    allowed, and while the k3s CA isn't trusted; it is taken once both
//!    are set.
//! 3. A pod with a projected service account token for the federation's
//!    audience exchanges it at `POST /auth/exchange` and calls the API as
//!    the service account the rule names. The same token again, and a
//!    token of another service account, are refused (`invalid_grant`).
//!
//! The tokens stay in the pods: they print only HTTP codes and the API's
//! `whoami`.
//!
//! Ignored by default: it needs a glidex on this host whose API socket the
//! user can use, nested KVM (for the installer; no VM runs in `g`), a way
//! out for the VMs (packages, k3s, a container image), the web UI built
//! (`bun run build`; the test builds the release binaries), and about 20
//! minutes:
//!
//! ```text
//! GLIDEX_E2E_NETWORK=<net> cargo test -p glidex-e2e --test kubernetes_federation -- --ignored --nocapture
//! ```
//!
//! `GLIDEX_E2E_NETWORK` names the VMs' network; this host must reach the
//! guests on it, and they each other. `GLIDEX_E2E_PROJECT`,
//! `GLIDEX_E2E_IMAGE`, `GLIDEX_E2E_KEEP=1` and `GLIDEX_E2E_K3S_CHANNEL` as in
//! `kubernetes_auth.rs`; `GLIDEX_E2E_CURL_IMAGE` is the pods' image
//! (default `curlimages/curl:latest`).

use glidex_e2e::*;
use serde_json::{Value, json};
use std::time::Duration;

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn step(what: &str) {
    eprintln!("\n==> {what}");
}

/// What this test made on this host's glidex, removed at the end unless kept.
struct Made {
    api: Api<'static>,
    vms: Vec<String>,
    credential: String,
    project: String,
    keydir: std::path::PathBuf,
    keep: bool,
}

impl Drop for Made {
    fn drop(&mut self) {
        if self.keep {
            eprintln!("GLIDEX_E2E_KEEP set: leaving VMs {:?}", self.vms);
            return;
        }
        for id in &self.vms {
            let _ = self
                .api
                .call("POST", &format!("/vms/{id}/stop?wait=60"), Some(&json!({})));
            let _ = self
                .api
                .call("DELETE", &format!("/vms/{id}?wait=120"), None);
        }
        let _ = self.api.call(
            "DELETE",
            &format!("/credentials/{}?project={}", self.credential, self.project),
            None,
        );
        let _ = std::fs::remove_dir_all(&self.keydir);
    }
}

/// A pod in namespace `ns` as service account `sa`, with a projected token
/// for `audience`, that runs `script` (sh) with the token at
/// `/var/run/gx/token` and glidex's CA at `/var/run/gx-ca/ca.crt`; its log
/// once it has ended.
fn run_pod(k: &Ssh, ns: &str, name: &str, sa: &str, audience: &str, script: &str) -> String {
    let pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": { "name": name, "namespace": ns },
        "spec": {
            "serviceAccountName": sa,
            "automountServiceAccountToken": false,
            "restartPolicy": "Never",
            "containers": [{
                "name": "c",
                "image": env("GLIDEX_E2E_CURL_IMAGE", "curlimages/curl:latest"),
                "command": ["sh", "-c", script],
                "volumeMounts": [
                    { "name": "gx", "mountPath": "/var/run/gx", "readOnly": true },
                    { "name": "ca", "mountPath": "/var/run/gx-ca", "readOnly": true }
                ]
            }],
            "volumes": [
                { "name": "gx", "projected": { "sources": [
                    { "serviceAccountToken": { "audience": audience, "expirationSeconds": 600, "path": "token" } }
                ] } },
                { "name": "ca", "configMap": { "name": "glidex-ca" } }
            ]
        }
    });
    let out = k.run_with_input("sudo k3s kubectl apply -f -", pod.to_string().as_bytes());
    assert!(
        out.status.success(),
        "pod {name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    wait_for(
        &format!("pod {name} to end"),
        Duration::from_secs(300),
        || {
            let phase = k.check(&format!(
                "sudo k3s kubectl -n {ns} get pod {name} -o jsonpath='{{.status.phase}}'"
            ));
            matches!(phase.trim(), "Succeeded" | "Failed").then_some(())
        },
    );
    k.check(&format!("sudo k3s kubectl -n {ns} logs {name}"))
}

/// The lines of a pod's log that start with `key=`.
fn field<'a>(log: &'a str, key: &str) -> &'a str {
    log.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key}= in the pod's log:\n{log}"))
}

#[test]
#[ignore = "needs this host's glidex, the release binaries and the web UI built, and a way out for the VMs"]
fn a_pod_exchanges_its_service_account_token_for_a_glidex_token() {
    build_release();
    let api = Api::Local(API_SOCKET.into());
    let project = env("GLIDEX_E2E_PROJECT", "default");
    let network =
        std::env::var("GLIDEX_E2E_NETWORK").expect("GLIDEX_E2E_NETWORK: the VMs' network");
    let tag = uuid::Uuid::new_v4().simple().to_string()[..6].to_string();
    let keydir = std::env::temp_dir().join(format!("gxe2e-k8sfed-{tag}"));
    std::fs::create_dir_all(&keydir).unwrap();
    let (key, public) = ssh_keypair(&keydir);
    let credential = format!("gxkf{tag}");
    api.ok(
        "POST",
        "/credentials",
        Some(
            &json!({ "username": credential, "ssh_authorized_keys": [public], "project": project }),
        ),
    );
    let mut made = Made {
        api: Api::Local(API_SOCKET.into()),
        vms: Vec::new(),
        credential: credential.clone(),
        project: project.clone(),
        keydir,
        keep: std::env::var("GLIDEX_E2E_KEEP").is_ok(),
    };
    let make = |made: &mut Made, name: String, vcpus: u32, mib: u32, gib: u32| {
        let body = json!({
            "name": name, "vcpu_count": vcpus, "mem_size_mib": mib,
            "image": env("GLIDEX_E2E_IMAGE", "ubuntu-26.04"),
            "firmware": "cloudhv-edk2", "root_disk_size_gib": gib,
            "credential": credential, "project": project,
            "networks": [{ "network": network }],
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
            user: credential.clone(),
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

    step("two VMs: g for glidex, k for k3s");
    let g = make(&mut made, format!("gxkf-{tag}-g"), 4, 4096, 30);
    let k = make(&mut made, format!("gxkf-{tag}-k"), 2, 4096, 20);
    let issuer = format!("https://{}:6443", k.host);
    let audience = "glidex-e2e";
    eprintln!("glidex on {}, k3s on {}", g.host, k.host);

    step("k3s, its service account issuer its own URL, discovery open");
    k.check(&format!(
        "sudo install -d -m 0755 /etc/rancher/k3s && printf '%s\\n' \
         'kube-apiserver-arg:' '  - service-account-issuer={issuer}' \
         '  - service-account-jwks-uri={issuer}/openid/v1/jwks' '  - anonymous-auth=true' \
         | sudo tee /etc/rancher/k3s/config.yaml >/dev/null"
    ));
    k.check(&format!(
        "curl -sfL https://get.k3s.io | sudo INSTALL_K3S_CHANNEL={} sh -s - >/tmp/k3s-install.log 2>&1 \
         || {{ tail -20 /tmp/k3s-install.log; false; }}",
        shell_quote(&env("GLIDEX_E2E_K3S_CHANNEL", "stable"))
    ));
    wait_for("the API server ready", Duration::from_secs(300), || {
        k.run("sudo k3s kubectl get --raw /readyz")
            .status
            .success()
            .then_some(())
    });
    eprintln!("k3s {}", k.check("sudo k3s --version | head -1").trim());
    // The issuer's discovery and keys, for anyone: what a relying party reads.
    k.check(
        "sudo k3s kubectl create clusterrolebinding gx-oidc-discovery \
         --clusterrole=system:service-account-issuer-discovery --group=system:unauthenticated",
    );
    let k3s_ca = k.check("sudo cat /var/lib/rancher/k3s/server/tls/server-ca.crt");
    let disc = wait_for(
        "discovery without credentials",
        Duration::from_secs(60),
        || {
            let out = g.run_with_input(
            &format!(
                "cat > /tmp/k3s-ca.crt && curl -sf --cacert /tmp/k3s-ca.crt {issuer}/.well-known/openid-configuration"
            ),
            k3s_ca.as_bytes(),
        );
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        },
    );
    let disc: Value = serde_json::from_str(&disc).expect("discovery is JSON");
    assert_eq!(disc["issuer"], issuer.as_str(), "{disc}");

    step("glidex on g, from this workspace");
    install_glidex(&g);
    let inner = Api::Remote(&g);
    wait_for("the inner control plane", Duration::from_secs(120), || {
        (inner.call("GET", "/nodes", None).0 == 200).then_some(())
    });
    let sa = inner.ok(
        "POST",
        "/tokens",
        Some(&json!({ "name": "k8s-deployer", "kind": "TOKEN_KIND_SERVICE_ACCOUNT", "project": "default",
            "roles": [{ "role": "role.viewer", "project": "default" }], "expires_in_days": 1 })),
    );
    let sa_id = sa["record"]["id"]
        .as_str()
        .expect("a service account")
        .to_string();
    let ns = "ci";
    let sub = format!("system:serviceaccount:{ns}:deployer");
    let federation = json!({ "federation": {
        "id": "k3s", "display_name": "k3s in a VM", "issuer": issuer, "audience": audience,
        "rules": [{ "match": { "sub": sub }, "service_account": sa_id }] } });
    let add = || inner.call("POST", "/tenants/default/federations", Some(&federation));

    step("refused: a private issuer, while private issuers aren't allowed");
    let (code, v) = add();
    assert_eq!(code, 422, "{v}");
    assert_eq!(v["error"], "issuer_unreachable", "{v}");
    eprintln!("{}", v["message"]);

    let restart = || {
        g.check("sudo systemctl restart glidex-control-plane");
        wait_for(
            "the inner control plane again",
            Duration::from_secs(120),
            || (inner.call("GET", "/nodes", None).0 == 200).then_some(()),
        );
    };
    step("refused: allowed, but the issuer's CA not trusted");
    // A fresh install has no file (its defaults); the documented owner and
    // mode when it's made.
    g.check(
        "sudo python3 -c 'import json,os; p=\"/etc/glidex/control-plane.json\"; \
         c=json.load(open(p)) if os.path.exists(p) else {}; \
         c.setdefault(\"auth\",{}).setdefault(\"federation\",{})[\"allow_private_issuers\"]=True; \
         json.dump(c,open(p,\"w\"),indent=2)' \
         && sudo chown root:glidex /etc/glidex/control-plane.json && sudo chmod 0640 /etc/glidex/control-plane.json",
    );
    restart();
    let (code, v) = add();
    assert_eq!(code, 422, "{v}");
    assert_eq!(v["error"], "issuer_unreachable", "{v}");
    eprintln!("{}", v["message"]);

    step("taken: allowed, and the CA in the host's trust store");
    let out = g.run_with_input(
        "sudo tee /usr/local/share/ca-certificates/gx-e2e-k3s.crt >/dev/null && sudo update-ca-certificates >/dev/null",
        k3s_ca.as_bytes(),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    restart();
    let (code, v) = add();
    assert_eq!(code, 201, "{v}");

    step("a pod exchanges its token, and calls glidex as the service account");
    let glidex_ca = g.check("cat /run/glidex-cp/tls.crt");
    k.check(&format!(
        "sudo k3s kubectl create namespace {ns} && \
         sudo k3s kubectl -n {ns} create serviceaccount deployer && \
         sudo k3s kubectl -n {ns} create serviceaccount other"
    ));
    let out = k.run_with_input(
        &format!("cat > /tmp/glidex-ca.crt && sudo k3s kubectl -n {ns} create configmap glidex-ca --from-file=ca.crt=/tmp/glidex-ca.crt"),
        glidex_ca.as_bytes(),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let api_url = format!("https://{}:8841", g.host);
    // Exchange twice with the same token; call whoami with the first answer.
    // Only codes, errors and whoami are printed, never a token.
    let script = format!(
        r#"set -u
ex() {{ curl -s --cacert /var/run/gx-ca/ca.crt -o /tmp/ex -w '%{{http_code}}' {api_url}/auth/exchange \
  --data-urlencode grant_type=urn:ietf:params:oauth:grant-type:token-exchange \
  --data-urlencode subject_token_type=urn:ietf:params:oauth:token-type:jwt \
  --data-urlencode subject_token@/var/run/gx/token \
  --data-urlencode federation=default/k3s; }}
echo "exchange=$(ex)"
tok=$(sed -n 's/.*"access_token":"\([^"]*\)".*/\1/p' /tmp/ex)
printf 'Authorization: Bearer %s\n' "$tok" > /tmp/auth
echo "whoami_code=$(curl -s --cacert /var/run/gx-ca/ca.crt -H @/tmp/auth -o /tmp/who -w '%{{http_code}}' {api_url}/auth/whoami)"
echo "whoami=$(tr -d '\n' < /tmp/who)"
echo "again=$(ex)"
echo "again_body=$(tr -d '\n' < /tmp/ex)"
"#
    );
    let log = run_pod(&k, ns, "deployer", "deployer", audience, &script);
    assert_eq!(field(&log, "exchange"), "200", "{log}");
    assert_eq!(field(&log, "whoami_code"), "200", "{log}");
    let who: Value = serde_json::from_str(field(&log, "whoami")).expect("whoami JSON");
    eprintln!("whoami: {who}");
    assert_eq!(
        who["token_id"],
        sa_id.as_str(),
        "the glidex token doesn't act as the service account: {who}"
    );
    assert_eq!(field(&log, "again"), "400", "the same token twice: {log}");
    assert!(field(&log, "again_body").contains("invalid_grant"), "{log}");

    step("another service account's token matches no rule");
    let script = format!(
        r#"echo "exchange=$(curl -s --cacert /var/run/gx-ca/ca.crt -o /tmp/ex -w '%{{http_code}}' {api_url}/auth/exchange \
  --data-urlencode grant_type=urn:ietf:params:oauth:grant-type:token-exchange \
  --data-urlencode subject_token_type=urn:ietf:params:oauth:token-type:jwt \
  --data-urlencode subject_token@/var/run/gx/token \
  --data-urlencode federation=default/k3s)"
echo "body=$(tr -d '\n' < /tmp/ex)"
"#
    );
    let log = run_pod(&k, ns, "other", "other", audience, &script);
    assert_eq!(field(&log, "exchange"), "400", "{log}");
    assert!(field(&log, "body").contains("invalid_grant"), "{log}");
    drop(made);
}
