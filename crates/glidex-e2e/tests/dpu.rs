//! A VM's NIC on the node's DPU (spec/31-dpu.md D4, §7.1, §7.2), on this
//! host's glidex: a cluster (one server is enough) with OVN and its edge,
//! whose node here has a prepared DPU enrolled as a chassis.
//!
//! 1. A cluster NAT network, and a VM on it with a host tap (`backend`
//!    `host`), which is also how this host reaches the network's guests.
//! 2. The network's backend becomes `dpu`, and a second VM gets a VF: a
//!    virtio NIC in the guest, one tagged row on the DPU.
//! 3. In the second VM: its address came by DHCP from OVN, and it pings
//!    the first VM and, through the edge, an address outside.
//! 4. None of the DPU's private keys is on this host.
//! 5. The second VM is deleted: its tagged row and its VF are released.
//!
//! Ignored by default, and refused without `GLIDEX_TEST_DPU=1`: it needs
//! the hardware, a glidex on this host whose API socket the user can use
//! as a cluster admin, `sudo` without a password (to look for keys), the
//! image and the firmware, and a few minutes:
//!
//! ```text
//! GLIDEX_TEST_DPU=1 GLIDEX_TEST_DPU_SSH=<user>@<the DPU's address> \
//!   cargo test -p glidex-e2e --test dpu -- --ignored --nocapture
//! ```
//!
//! `GLIDEX_TEST_DPU_SSH` is where to read the DPU's certificates (never its
//! keys), with `sudo` there. `GLIDEX_TEST_DPU_ID` (default: the node's first
//! DPU), `GLIDEX_E2E_NODE` (this host's node, default its host name),
//! `GLIDEX_E2E_OUTSIDE` (the address outside, default 1.1.1.1),
//! `GLIDEX_E2E_PROJECT`, `GLIDEX_E2E_IMAGE` (default ubuntu-24.04),
//! `GLIDEX_E2E_FIRMWARE` and `GLIDEX_E2E_KEEP=1` as in `metadata_vsock.rs`.

use glidex_e2e::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::process::Command;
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
    vms: Vec<String>,
    networks: Vec<String>,
    credential: String,
    keydir: std::path::PathBuf,
    keep: bool,
}

impl Drop for Made {
    fn drop(&mut self) {
        if self.keep {
            eprintln!(
                "GLIDEX_E2E_KEEP set: leaving VMs {:?} and networks {:?}",
                self.vms, self.networks
            );
            return;
        }
        for id in self.vms.iter().rev() {
            delete_vm(&self.api, id);
        }
        for id in &self.networks {
            let (code, v) = self
                .api
                .call("DELETE", &format!("/networks/{id}?wait=60"), None);
            if !(200..300).contains(&code) {
                eprintln!("network {id} not deleted ({code}): {v}");
            }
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

/// The tagged rows on the DPU for `vm`.
fn dpu_rows(api: &Api, node: &str, dpu: &str, vm: &str) -> Vec<Value> {
    let v = api.ok("GET", &format!("/nodes/{node}/dpus/{dpu}/ports"), None);
    v.as_array()
        .unwrap_or_else(|| panic!("the DPU's ports: {v}"))
        .iter()
        .filter(|r| r["port"]["vm_id"] == vm)
        .cloned()
        .collect()
}

/// The DPU's own VF count, not the node's reported status, which lags.
fn vfs_free(api: &Api, node: &str, dpu: &str) -> u64 {
    let v = api.ok("GET", &format!("/nodes/{node}/dpus"), None);
    v["dpus"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["status"]["id"] == dpu)
        .and_then(|d| d["probe"]["vfs_free"].as_u64())
        .unwrap_or_else(|| panic!("no probe of {dpu}: {v}"))
}

/// The public keys `cmd` prints, one base64 line each.
fn public_keys(cmd: &mut Command, what: &str) -> BTreeSet<String> {
    let out = run(cmd);
    assert!(
        out.status.success(),
        "{what}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let keys: BTreeSet<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    assert!(!keys.is_empty(), "{what}: none found");
    keys
}

/// The public keys of the DPU's certificates: its agent's and its chassis'.
const DPU_PUBLIC_KEYS: &str = r#"set -eu
for c in /etc/glidex/dpu-agent/agent.pem /etc/glidex/dpu-agent/ovn/chassis.crt; do
  openssl x509 -in "$c" -noout -pubkey | openssl pkey -pubin -outform DER | base64 -w0; echo
done"#;

/// The public half of every private key glidex or OVS keeps on this host.
/// Only public keys are printed; a key file that can't be read is a failure,
/// not a pass.
const HOST_PUBLIC_KEYS: &str = r#"set -eu
for d in /etc/glidex /var/lib/glidex /var/lib/glidex-control-plane /var/lib/openvswitch /etc/openvswitch /etc/ovn; do
  [ -d "$d" ] || continue
  find "$d" -xdev -type f -size -64k -exec grep -lIs -e 'PRIVATE KEY' {} + || true
done | while read -r f; do
  k=$(openssl pkey -in "$f" -passin pass: -pubout -outform DER 2>/dev/null | base64 -w0)
  [ -n "$k" ] || { echo "no key read from $f" >&2; exit 1; }
  echo "$k"
done"#;

#[test]
#[ignore = "needs GLIDEX_TEST_DPU=1: a DPU on this host, enrolled in its glidex cluster's OVN"]
fn a_vm_gets_its_nic_on_the_dpu() {
    assert_eq!(
        env("GLIDEX_TEST_DPU", ""),
        "1",
        "set GLIDEX_TEST_DPU=1 on a host with a DPU"
    );
    let dpu_ssh = std::env::var("GLIDEX_TEST_DPU_SSH")
        .expect("set GLIDEX_TEST_DPU_SSH to <user>@<the DPU's address>");
    let api = Api::Local(API_SOCKET.into());
    let project = env("GLIDEX_E2E_PROJECT", "default");
    let node = std::env::var("GLIDEX_E2E_NODE").unwrap_or_else(|_| {
        let out = run(&mut Command::new("hostname"));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    });

    step("the node's DPU is healthy");
    let dpus = api.ok("GET", &format!("/nodes/{node}/dpus"), None);
    let wanted = std::env::var("GLIDEX_TEST_DPU_ID").ok();
    let dpu = dpus["dpus"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| wanted.as_deref().is_none_or(|w| d["status"]["id"] == w))
        .unwrap_or_else(|| panic!("no such DPU on {node}: {dpus}"));
    assert_eq!(dpu["healthy"], true, "{dpu}");
    let dpu = dpu["status"]["id"].as_str().unwrap().to_string();
    let free = vfs_free(&api, &node, &dpu);
    assert!(free > 0, "{dpu} has no free VF");

    let tag = uuid::Uuid::new_v4().simple().to_string()[..6].to_string();
    let keydir = std::env::temp_dir().join(format!("gxe2e-dpu-{tag}"));
    std::fs::create_dir_all(&keydir).unwrap();
    let (key, public) = ssh_keypair(&keydir);
    let credential = format!("gxdpu{tag}");
    let mut made = Made {
        api: Api::Local(API_SOCKET.into()),
        vms: Vec::new(),
        networks: Vec::new(),
        credential: credential.clone(),
        keydir,
        keep: std::env::var("GLIDEX_E2E_KEEP").is_ok(),
    };

    step("a credential, a network this host reaches and a cluster NAT network");
    api.ok(
        "POST",
        "/credentials",
        Some(
            &json!({ "username": credential, "ssh_authorized_keys": [public], "project": project }),
        ),
    );
    let mut network = |spec: Value| {
        let v = api.ok("POST", "/networks", Some(&spec));
        let id = v["network"]["id"].as_str().expect("a network").to_string();
        made.networks.push(id.clone());
        wait_for("the network to be ready", Duration::from_secs(60), || {
            let v = api.ok("GET", &format!("/networks/{id}"), None);
            (v["network"]["phase"] == "NETWORK_PHASE_READY").then_some(())
        });
        id
    };
    let via = network(
        json!({ "name": format!("gxdpu-{tag}-via"), "mode": "NETWORK_MODE_NAT", "port_type": "PORT_TYPE_TAP",
                "scope": "NETWORK_SCOPE_NODE", "node": node, "grants": [project] }),
    );
    let net = network(
        json!({ "name": format!("gxdpu-{tag}"), "mode": "NETWORK_MODE_NAT", "port_type": "PORT_TYPE_TAP",
                "scope": "NETWORK_SCOPE_CLUSTER", "backend": "NETWORK_BACKEND_HOST", "grants": [project] }),
    );

    let start = |name: &str, networks: Value| {
        let vm = api.ok(
            "POST",
            "/vms",
            Some(&json!({
                "name": name, "vcpu_count": 1, "mem_size_mib": 1024,
                "image": env("GLIDEX_E2E_IMAGE", "ubuntu-24.04"),
                "firmware": env("GLIDEX_E2E_FIRMWARE", "cloudhv-edk2"),
                "root_disk_size_gib": 10, "credential": credential, "project": project,
                "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR", "node": node,
                "networks": networks, "kernel_image_path": "", "rootfs_path": "",
            })),
        );
        vm["vm"]["id"].as_str().unwrap().to_string()
    };
    // Starts it, and returns its NICs' addresses once each has one.
    let addresses = |id: &str| -> Vec<String> {
        api.ok(
            "POST",
            &format!("/vms/{id}/start?wait=120"),
            Some(&json!({})),
        );
        wait_for("the VM's addresses", Duration::from_secs(120), || {
            let v = api.ok("GET", &format!("/vms/{id}"), None);
            v["vm"]["nics"]
                .as_array()?
                .iter()
                .map(|n| n["ipv4"].as_str().map(String::from))
                .collect()
        })
    };
    let reach = |host: &str, jump: Option<String>| {
        let ssh = Ssh {
            host: host.to_string(),
            user: credential.clone(),
            key: key.clone(),
            jump,
        };
        wait_for("SSH to the VM", Duration::from_secs(300), || {
            ssh.reachable().then_some(())
        });
        ssh
    };

    step("a VM with a host tap on the cluster network");
    let peer = start(
        &format!("gxdpu-{tag}-host"),
        json!([{ "network": via }, { "network": net }]),
    );
    made.vms.push(peer.clone());
    let peer_ips = addresses(&peer);
    reach(&peer_ips[0], None);
    assert!(
        dpu_rows(&api, &node, &dpu, &peer).is_empty(),
        "a host-backed VM has a port on the DPU"
    );

    step("the network's backend becomes dpu, and a VM gets a VF");
    api.ok(
        "PUT",
        &format!("/networks/{net}/backend"),
        Some(&json!({ "backend": "NETWORK_BACKEND_DPU" })),
    );
    let vm = start(&format!("gxdpu-{tag}-vf"), json!([{ "network": net }]));
    made.vms.push(vm.clone());
    let ip = addresses(&vm).remove(0);
    let rows = dpu_rows(&api, &node, &dpu, &vm);
    assert_eq!(rows.len(), 1, "one tagged row: {rows:?}");
    assert_eq!(rows[0]["recorded"], true, "{rows:?}");
    eprintln!("representor {}", rows[0]["port"]["name"]);
    assert_eq!(vfs_free(&api, &node, &dpu), free - 1, "one VF taken");
    // The NIC placed before keeps its tap (decision 8).
    assert!(
        dpu_rows(&api, &node, &dpu, &peer).is_empty(),
        "the host-backed VM's NIC moved to the DPU"
    );

    step("in the guest: a virtio NIC with its address from OVN's DHCP");
    let ssh = reach(&ip, Some(peer_ips[0].clone()));
    let nic = ssh
        .check("ip -4 route show default | awk '{print $5; exit}'")
        .trim()
        .to_string();
    let driver = ssh.check(&format!("sudo ethtool -i {nic} | sed -n 's/^driver: //p'"));
    assert_eq!(driver.trim(), "virtio_net");
    let addr = ssh.check(&format!("ip -4 -o addr show dev {nic}"));
    assert!(
        addr.contains(&format!("inet {ip}/")) && addr.contains("dynamic"),
        "{addr}"
    );

    step("in the guest: the host-backed VM and an address outside answer");
    let ping = |to: &str| {
        let out = ssh.run(&format!("ping -c 5 -W 2 {to}"));
        let log = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(log.contains(" 0% packet loss"), "ping {to}: {log}");
    };
    ping(&peer_ips[1]);
    ping(&env("GLIDEX_E2E_OUTSIDE", "1.1.1.1"));

    step("none of the DPU's private keys is on this host");
    let on_dpu = public_keys(
        Command::new("ssh")
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", &dpu_ssh])
            .arg(format!("sudo -n sh -c {}", shell_quote(DPU_PUBLIC_KEYS))),
        "the DPU's certificates",
    );
    assert_eq!(on_dpu.len(), 2, "the agent's and the chassis' keys differ");
    let on_host = public_keys(
        Command::new("sudo").args(["-n", "sh", "-c", HOST_PUBLIC_KEYS]),
        "this host's private keys",
    );
    eprintln!("{} private keys on this host", on_host.len());
    assert!(
        on_dpu.is_disjoint(&on_host),
        "a private key of the DPU's is on this host"
    );

    step("the VM deleted: no tagged row, and its VF is free");
    delete_vm(&api, &vm);
    wait_for("the DPU's port released", Duration::from_secs(60), || {
        (dpu_rows(&api, &node, &dpu, &vm).is_empty() && vfs_free(&api, &node, &dpu) == free)
            .then_some(())
    });
    made.vms.retain(|id| *id != vm);
    drop(made);
}
