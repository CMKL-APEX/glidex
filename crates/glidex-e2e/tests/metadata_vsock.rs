//! The metadata endpoint over vsock, through `glidex-meta` in the guest
//! (spec/29-workload-identity.md W12, W15, W16, §7.2, §10), on this host's
//! glidex: it must be installed from this workspace (`glidex-metad` with
//! its relay socket and vsock listener, and `glidex-meta` in
//! `/usr/local/share/glidex`).
//!
//! 1. A service account and a VM with it, on a network only for SSH.
//! 2. In the guest: the seed installed `glidex-meta`, its unit is active,
//!    `169.254.169.254` is on `glidex-meta0` and routed locally, and the
//!    VM has a vsock CID (3 under Cloud Hypervisor).
//! 3. With the guest's NIC down: `/v1/instance` names the VM and an
//!    identity token says who it is, so they came over vsock.
//! 4. The VM is deleted and another made: it gets only its own identity,
//!    and under QEMU the same CID (the lowest free).
//!
//! Ignored by default: it needs a glidex on this host whose API socket the
//! user can use, KVM, the image and the firmware, and a few minutes:
//!
//! ```text
//! cargo test -p glidex-e2e --test metadata_vsock -- --ignored --nocapture
//! GLIDEX_E2E_HYPERVISOR=qemu GLIDEX_E2E_FIRMWARE=ovmf cargo test -p glidex-e2e --test metadata_vsock -- --ignored --nocapture
//! ```
//!
//! `GLIDEX_E2E_NETWORK` names the VMs' network (default `default`, which
//! a cluster may not have). `GLIDEX_E2E_HYPERVISOR` (`ch`, the default, or
//! `qemu`), `GLIDEX_E2E_FIRMWARE` (default `cloudhv-edk2`),
//! `GLIDEX_E2E_NODE` (a node to place the VMs on, such as an agent node),
//! `GLIDEX_E2E_PROJECT`, `GLIDEX_E2E_IMAGE` and `GLIDEX_E2E_KEEP=1` as in
//! `metadata.rs`.
//!
//! No host reaches a guest on an OVN network. For one, set
//! `GLIDEX_E2E_VIA` to a network this host does reach: the test then makes
//! a jump VM with a NIC on each and reaches the VMs through it, as for an
//! agent node:
//!
//! ```text
//! GLIDEX_E2E_NODE=<agent> GLIDEX_E2E_NETWORK=<ovn net> GLIDEX_E2E_VIA=<local net> \
//!   cargo test -p glidex-e2e --test metadata_vsock -- --ignored --nocapture
//! ```

use glidex_e2e::*;
use serde_json::{Value, json};
use std::time::Duration;

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn step(what: &str) {
    eprintln!("\n==> {what}");
}

/// What this test made, removed at the end unless kept.
struct Made {
    api: Api<'static>,
    vm: Option<String>,
    jump: Option<String>,
    credential: String,
    token: Option<String>,
    keydir: std::path::PathBuf,
    keep: bool,
}

impl Drop for Made {
    fn drop(&mut self) {
        if self.keep {
            eprintln!("GLIDEX_E2E_KEEP set: leaving VM {:?}", self.vm);
            return;
        }
        for id in self.vm.iter().chain(&self.jump) {
            delete_vm(&self.api, id);
        }
        if let Some(t) = &self.token {
            let _ = self.api.call("DELETE", &format!("/tokens/{t}"), None);
        }
        let _ = self.api.call(
            "DELETE",
            &format!(
                "/credentials/{}?project={}",
                self.credential,
                env("GLIDEX_E2E_PROJECT", "default")
            ),
            None,
        );
        let _ = std::fs::remove_dir_all(&self.keydir);
    }
}

fn delete_vm(api: &Api, id: &str) {
    let _ = api.call("POST", &format!("/vms/{id}/stop?wait=60"), Some(&json!({})));
    let _ = api.call("DELETE", &format!("/vms/{id}?wait=120"), None);
}

/// The claims of a JWT, unverified.
fn claims(jwt: &str) -> Value {
    use base64::Engine as _;
    let payload = jwt.split('.').nth(1).expect("a JWT");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .expect("base64url");
    serde_json::from_slice(&bytes).expect("JWT claims are JSON")
}

/// The guest's vsock CID, as `glidex-meta --check` reports it.
fn guest_cid(ssh: &Ssh) -> u32 {
    let out = ssh.check("sudo /usr/local/sbin/glidex-meta --check");
    out.trim()
        .rsplit(' ')
        .next()
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("no CID in {out:?}"))
}

/// In the guest, as root, with its default route's NIC down: `/v1/instance`
/// and an identity token, then the NIC up again. Returns both bodies once
/// SSH is back.
fn ask_with_the_nic_down(ssh: &Ssh) -> (Value, String) {
    // Double quotes: the script is in single ones.
    let flavor = "-H \"Metadata-Flavor: Glidex\"";
    ssh.check("sudo rm -f /tmp/gxmd-*");
    // Detached, as SSH goes with the NIC; the files are read once it's back.
    ssh.check(&format!(
        "sudo systemd-run --unit gxmd-nic-down --collect sh -c '\
         dev=$(ip route | awk \"/^default/ {{print \\$5; exit}}\"); \
         ip link set $dev down; sleep 2; \
         ip -o link show $dev > /tmp/gxmd-link; \
         curl -s --max-time 10 {flavor} http://169.254.169.254/v1/instance > /tmp/gxmd-instance; \
         curl -s --max-time 10 {flavor} \"http://169.254.169.254/v1/identity?audience=gx-e2e\" > /tmp/gxmd-identity; \
         ip link set $dev up; networkctl reconfigure $dev || true; \
         touch /tmp/gxmd-done'"
    ));
    std::thread::sleep(Duration::from_secs(5));
    wait_for("SSH back after the NIC", Duration::from_secs(180), || {
        (ssh.reachable() && ssh.run("test -e /tmp/gxmd-done").status.success()).then_some(())
    });
    let link = ssh.check("cat /tmp/gxmd-link");
    assert!(
        !link.contains("state UP"),
        "the NIC was not down while asking: {link}"
    );
    let inst = ssh.check("cat /tmp/gxmd-instance");
    let inst: Value = serde_json::from_str(inst.trim())
        .unwrap_or_else(|_| panic!("/v1/instance over vsock: {inst:?}"));
    (inst, ssh.check("cat /tmp/gxmd-identity").trim().to_string())
}

#[test]
#[ignore = "needs this host's glidex installed from this workspace, with glidex-meta, and KVM"]
fn a_guest_gets_its_identity_over_vsock() {
    let api = Api::Local(API_SOCKET.into());
    let project = env("GLIDEX_E2E_PROJECT", "default");
    let qemu = env("GLIDEX_E2E_HYPERVISOR", "ch") == "qemu";
    let tag = uuid::Uuid::new_v4().simple().to_string()[..6].to_string();
    let keydir = std::env::temp_dir().join(format!("gxe2e-mv-{tag}"));
    std::fs::create_dir_all(&keydir).unwrap();
    let (key, public) = ssh_keypair(&keydir);
    let credential = format!("gxmv{tag}");
    let mut made = Made {
        api: Api::Local(API_SOCKET.into()),
        vm: None,
        jump: None,
        credential: credential.clone(),
        token: None,
        keydir,
        keep: std::env::var("GLIDEX_E2E_KEEP").is_ok(),
    };

    step("a credential, a service account and a VM with it");
    api.ok(
        "POST",
        "/credentials",
        Some(
            &json!({ "username": credential, "ssh_authorized_keys": [public], "project": project }),
        ),
    );
    let sa = api.ok(
        "POST",
        "/tokens",
        Some(&json!({ "name": format!("gxmv-{tag}"), "kind": "TOKEN_KIND_SERVICE_ACCOUNT", "project": project,
            "roles": [{ "role": "role.viewer", "project": project }], "expires_in_days": 1 })),
    );
    let sa_id = sa["record"]["id"]
        .as_str()
        .expect("a service account")
        .to_string();
    made.token = Some(sa_id.clone());
    let guest = Guest {
        api: &api,
        credential: &credential,
        project: &project,
        key: &key,
    };
    let jump = std::env::var("GLIDEX_E2E_VIA").ok().map(|via| {
        step("a jump VM on this host's network and the VMs'");
        let id = guest.make(
            &format!("gxmv-{tag}-jump"),
            json!({ "networks": [{ "network": via }, { "network": env("GLIDEX_E2E_NETWORK", "default") }],
                    "metadata_helper": false }),
            None,
        );
        made.jump = Some(id.0.clone());
        id.1.host
    });
    let mut spec = json!({
        "service_account": sa_id,
        "hypervisor": if qemu { "HYPERVISOR_QEMU" } else { "HYPERVISOR_CLOUD_HYPERVISOR" },
        "networks": [{ "network": env("GLIDEX_E2E_NETWORK", "default") }],
    });
    if let Ok(node) = std::env::var("GLIDEX_E2E_NODE") {
        spec["node"] = json!(node);
    }
    let vm = |name: &str| guest.make(name, spec.clone(), jump.clone());
    let (id, ssh) = vm(&format!("gxmv-{tag}"));
    made.vm = Some(id.clone());

    step("in the guest: glidex-meta runs and holds the address");
    assert_eq!(
        ssh.check("systemctl is-active glidex-meta").trim(),
        "active"
    );
    let addr = ssh.check("ip -4 -o addr show dev glidex-meta0");
    assert!(addr.contains("169.254.169.254/32"), "{addr}");
    let route = ssh.check("ip route get 169.254.169.254");
    assert!(route.starts_with("local 169.254.169.254"), "{route}");
    let cid = guest_cid(&ssh);
    if !qemu {
        assert_eq!(cid, 3, "every Cloud Hypervisor guest has CID 3");
    }
    eprintln!("guest CID {cid}");

    step("with the NIC down: the instance and an identity token, over vsock");
    let (inst, jwt) = ask_with_the_nic_down(&ssh);
    assert_eq!(inst["vm_id"], id.as_str(), "{inst}");
    let c = claims(&jwt);
    assert!(
        c["sub"].as_str().unwrap().ends_with(&format!("/vm/{id}")),
        "{c}"
    );
    assert_eq!(c["glidex"]["service_account"], sa_id.as_str(), "{c}");

    step("a new VM after this one: its own identity (and, under QEMU, the same CID)");
    delete_vm(&api, &id);
    made.vm = None;
    let (id2, ssh2) = vm(&format!("gxmv-{tag}-2"));
    made.vm = Some(id2.clone());
    let cid2 = guest_cid(&ssh2);
    eprintln!("first VM's CID {cid}, second's {cid2}");
    // The identity first: it matters more than which CID was given.
    let (inst, jwt) = ask_with_the_nic_down(&ssh2);
    assert_eq!(inst["vm_id"], id2.as_str(), "{inst}");
    let c = claims(&jwt);
    assert!(
        c["sub"].as_str().unwrap().ends_with(&format!("/vm/{id2}")),
        "the old VM's identity reached the new one: {c}"
    );
    if qemu {
        // The lowest free CID: the deleted VM's, unless another QEMU VM
        // started on this host in between.
        assert_eq!(cid2, cid, "the freed CID was not given again");
    } else {
        assert_eq!(cid2, 3);
    }
    drop(made);
}

/// What the test's VMs share: their credential, project and key.
struct Guest<'a> {
    api: &'a Api<'static>,
    credential: &'a str,
    project: &'a str,
    key: &'a std::path::Path,
}

impl Guest<'_> {
    /// Make and start a VM with `spec` over the defaults, and reach it over
    /// SSH (through `jump` if given) once cloud-init is done.
    fn make(&self, name: &str, spec: Value, jump: Option<String>) -> (String, Ssh) {
        let mut body = json!({
            "name": name, "vcpu_count": 1, "mem_size_mib": 1024,
            "image": env("GLIDEX_E2E_IMAGE", "ubuntu-26.04"),
            "firmware": env("GLIDEX_E2E_FIRMWARE", "cloudhv-edk2"),
            "root_disk_size_gib": 10, "credential": self.credential, "project": self.project,
            "kernel_image_path": "", "rootfs_path": "",
        });
        for (k, v) in spec.as_object().unwrap() {
            body[k] = v.clone();
        }
        let api = self.api;
        let vm = api.ok("POST", "/vms", Some(&body));
        let id = vm["vm"]["id"].as_str().unwrap().to_string();
        api.ok(
            "POST",
            &format!("/vms/{id}/start?wait=120"),
            Some(&json!({})),
        );
        // The first NIC: on the jump VM, the one this host reaches.
        let ip = wait_for("the VM's address", Duration::from_secs(120), || {
            let v = api.ok("GET", &format!("/vms/{id}"), None);
            v["vm"]["nics"][0]["ipv4"].as_str().map(String::from)
        });
        let ssh = Ssh {
            host: ip,
            user: self.credential.to_string(),
            key: self.key.to_path_buf(),
            jump,
        };
        wait_for("SSH to the VM", Duration::from_secs(300), || {
            ssh.reachable().then_some(())
        });
        // cloud-init enables the helper at the end of its first boot.
        wait_for("cloud-init done", Duration::from_secs(300), || {
            ssh.run("cloud-init status --wait >/dev/null 2>&1; test -e /var/lib/cloud/instance/boot-finished")
                .status
                .success()
                .then_some(())
        });
        (id, ssh)
    }
}
