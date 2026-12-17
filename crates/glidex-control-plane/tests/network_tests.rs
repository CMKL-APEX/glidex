//! Control-plane networking against an in-process glidex-netd (real Unix
//! socket, recording executor underneath): no root, no OVS.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use glidex_control_plane::api::create_router;
use glidex_control_plane::network::Netd;
use glidex_control_plane::state::VmManager;
use glidex_netd::server::{self, Access, Config, Netd as NetdServer};
use glidex_netd::supervisor::FakeSupervisor;
use glidex_ovs::{Output, RecordingExec};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

const OWNED_BRIDGE: &str = r#"{"data":[["gxbr-lab","system",["map",[["glidex-owner","glidex"],["glidex-role","bridge"]]],["set",[]]]],"headings":["name","datapath_type","external_ids","ports"]}"#;
const OWNED_IF: &str = r#"{"data":[["gx00000000-0",["map",[["glidex-owner","glidex"],["glidex-role","vm"]]],""]],"headings":["name","external_ids","type"]}"#;

struct Harness {
    app: Router,
    manager: std::sync::Arc<VmManager>,
    exec: Arc<RecordingExec>,
    _dir: TempDir,
}

/// The VM in a `{vm}` answer (`POST /vms`, writes), in the proto3 JSON
/// shape (spec/18-grpc.md §9.1).
fn vm_of(v: &Value) -> &Value {
    assert!(v["vm"].is_object(), "not a VM answer: {v}");
    &v["vm"]
}

/// The id of the VM in a `{vm}` answer.
fn vm_id(v: &Value) -> String {
    vm_of(v)["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no VM id: {v}"))
        .to_string()
}

/// A proto VM's `state`, short and lower-case (`VM_STATE_FAILED` is
/// `failed`).
fn state(vm: &Value) -> String {
    let s = vm["state"]
        .as_str()
        .unwrap_or_else(|| panic!("no state: {vm}"));
    s.strip_prefix("VM_STATE_")
        .unwrap_or_else(|| panic!("not a VM state: {s}"))
        .to_ascii_lowercase()
}

fn fake_exec(ovs_running: bool) -> Arc<RecordingExec> {
    let exec = Arc::new(RecordingExec::new());
    if ovs_running {
        exec.on(
            "ovs-vsctl --version",
            Output::ok("ovs-vsctl (Open vSwitch) 3.7.1\n"),
        );
    } else {
        exec.on("ovs-vsctl --version", Output::failed(127, "not found"));
    }
    exec.on(
        "ovs-vsctl --format=json --columns=iface_types",
        Output::ok(r#"{"data":[[["set",["internal","system","tap"]],["set",["system"]],false]],"headings":["iface_types","datapath_types","dpdk_initialized"]}"#),
    );
    exec.on(
        "ovs-vsctl --format=json --columns=name,datapath_type,external_ids,ports find Bridge",
        Output::ok(OWNED_BRIDGE),
    );
    exec.on(
        "ovs-vsctl --format=json --columns=name,external_ids,type find Interface",
        Output::ok(OWNED_IF),
    );
    exec.on(
        "ip -4 -j route show",
        Output::ok(r#"[{"dst":"default","dev":"eth0"}]"#),
    );
    exec.file("/proc/sys/net/ipv4/ip_forward", "1\n");
    exec
}

/// Control plane + fake netd listening in a temp run dir.
fn harness(ovs_running: bool) -> Harness {
    let dir = TempDir::new().unwrap();
    let run_dir = dir.path().join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let exec = fake_exec(ovs_running);
    let my_group = nix::unistd::Group::from_gid(nix::unistd::getgid())
        .unwrap()
        .unwrap()
        .name;
    let netd = Arc::new(
        NetdServer::new(
            exec.clone(),
            Arc::new(FakeSupervisor::default()),
            // netd's policy for the test user's own group (the socket is
            // bound to it below), so the result doesn't depend on whether
            // the user running the tests is in glidex or glidex-admin.
            Config {
                run_dir: run_dir.clone(),
                state_path: dir.path().join("netd.db"),
                group: my_group.clone(),
                admin_group: "no-such-group-glidex-test".into(),
                policy: glidex_netd::auth::default_policy(&my_group, "no-such-group-glidex-test"),
                ..Config::default()
            },
        )
        .unwrap(),
    );
    let gid = Some(nix::unistd::getgid().as_raw());
    let full = server::bind(&run_dir.join("netd.sock"), 0o660, gid).unwrap();
    let status = server::bind(&run_dir.join("netd-ro.sock"), 0o666, None).unwrap();
    let n2 = netd.clone();
    std::thread::spawn(move || server::serve(n2, status, Access::Status, None));
    std::thread::spawn(move || server::serve(netd, full, Access::Full, gid));

    let manager =
        VmManager::with_db_path_and_netd(dir.path().join("cp.db"), Netd::new(&run_dir)).unwrap();
    Harness {
        app: create_router(manager.clone()),
        manager,
        exec,
        _dir: dir,
    }
}

async fn request(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let builder = Request::builder().method(method).uri(uri);
    let req = match body {
        Some(b) => builder
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn vm(name: &str, networks: Value) -> Value {
    json!({
        "name": name, "vcpu_count": 1, "mem_size_mib": 512,
        "hypervisor": "HYPERVISOR_CLOUD_HYPERVISOR",
        "firmware_path": "/nonexistent/CLOUDHV.fd",
        "rootfs_path": "/nonexistent/disk.raw",
        "networks": networks
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn nat_network_crud() {
    let h = harness(true);
    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let net = &body["network"];
    let id = net["id"].as_str().unwrap().to_string();
    // D24: the bridge is named after the id, as names repeat across tenants.
    let bridge = format!("gxbr-{}", &id[..8]);
    assert_eq!(net["bridge"], bridge.as_str(), "{body}");
    assert_eq!(net["port_type"], "PORT_TYPE_TAP");
    assert_eq!(net["mode"], "NETWORK_MODE_NAT");
    let calls = h.exec.calls();
    assert!(
        calls
            .iter()
            .any(|c| *c == format!("ip addr replace 10.88.0.1/24 dev {bridge}")),
        "{calls:#?}"
    );

    let (status, list) = request(&h.app, "GET", "/networks", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["networks"].as_array().unwrap().len(), 1);
    // By id or by name.
    let (status, by_id) = request(&h.app, "GET", &format!("/networks/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{by_id}");
    assert_eq!(by_id["network"]["name"], "lab");

    let (status, _) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = request(&h.app, "DELETE", "/networks/lab", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = request(&h.app, "GET", "/networks/lab", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn vms_reference_networks() {
    let h = harness(true);
    request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;

    let (status, body) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm("v1", json!([{"network": "lab"}]))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mac = vm_of(&body)["nics"][0]["mac"].as_str().unwrap().to_string();
    assert!(
        mac.starts_with("02:"),
        "stable MAC assigned at create: {mac}"
    );
    let id = vm_id(&body);

    let (status, body) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm("v2", json!([{"network": "nope"}]))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let mut qemu = vm("v3", json!([{"network": "lab"}]));
    qemu["hypervisor"] = json!("HYPERVISOR_QEMU");
    qemu["kernel_image_path"] = json!("/k");
    qemu.as_object_mut().unwrap().remove("firmware_path");
    let (status, body) = request(&h.app, "POST", "/vms", Some(qemu)).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "QEMU VMs take networks too: {body}"
    );
    assert!(
        vm_of(&body)["nics"][0]["mac"]
            .as_str()
            .unwrap()
            .starts_with("02:"),
        "{body}"
    );
    let qemu_id = vm_id(&body);

    let (status, body) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm(
            "v4",
            json!([{"network": "lab", "mac": "01:00:5e:00:00:01"}]),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "multicast MAC: {body}");

    let (status, body) = request(&h.app, "DELETE", "/networks/lab", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["message"].as_str().unwrap().contains("v1"));

    for vm_id in [&id, &qemu_id] {
        let (status, _) = request(&h.app, "DELETE", &format!("/vms/{vm_id}"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let (status, _) = request(&h.app, "DELETE", "/networks/lab", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// `AttachNetwork` and `DetachNetwork` (`POST /vms/{id}/networks`,
/// `DELETE /vms/{id}/networks/{network}`): kept NICs keep their MACs, and
/// a new one takes a MAC no other NIC has.
#[tokio::test(flavor = "multi_thread")]
async fn vms_attach_and_detach_networks() {
    let h = harness(true);
    for (name, mode) in [
        ("lab", "NETWORK_MODE_NAT"),
        ("iso", "NETWORK_MODE_ISOLATED"),
    ] {
        let (status, body) = request(
            &h.app,
            "POST",
            "/networks",
            Some(json!({"name": name, "mode": mode, "bridge": format!("gxbr-{name}")})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm("v1", json!([{"network": "lab"}, {"network": "iso"}]))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = vm_id(&body);
    let nics = |body: &Value| -> Vec<(String, String)> {
        vm_of(body)["nics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| {
                (
                    n["network_name"].as_str().unwrap().to_string(),
                    n["mac"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let first = nics(&body);
    let (lab0, iso0) = (first[0].1.clone(), first[1].1.clone());
    let path = format!("/vms/{id}/networks");

    let (status, body) = request(&h.app, "POST", &path, Some(json!({"network": "lab"}))).await;
    assert!(status.is_success(), "{status} {body}");
    let now = nics(&body);
    assert_eq!(now.len(), 3, "{body}");
    assert_eq!((&now[0].1, &now[1].1), (&lab0, &iso0), "kept MACs: {body}");
    let lab2 = now[2].1.clone();
    assert!(lab2 != lab0 && lab2 != iso0, "{body}");

    // Two NICs on `lab`: which one is the MAC's to say.
    let (status, body) = request(&h.app, "DELETE", &format!("{path}/lab"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = request(&h.app, "DELETE", &format!("{path}/lab?mac={lab0}"), None).await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(
        nics(&body),
        vec![
            ("iso".to_string(), iso0.clone()),
            ("lab".to_string(), lab2.clone())
        ]
    );

    // The NIC added now is second in line, but its MAC isn't the one the
    // second NIC (iso) has.
    let (status, body) = request(&h.app, "POST", &path, Some(json!({"network": "iso"}))).await;
    assert!(status.is_success(), "{status} {body}");
    let now = nics(&body);
    let macs: std::collections::HashSet<_> = now.iter().map(|n| &n.1).collect();
    assert_eq!(macs.len(), 3, "distinct MACs: {body}");

    // Refusals: a MAC another NIC has, a network the VM isn't on, no such
    // network.
    let (status, body) = request(
        &h.app,
        "POST",
        &path,
        Some(json!({"network": "lab", "mac": iso0})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = request(
        &h.app,
        "DELETE",
        &format!("{path}/lab?mac=02:00:00:00:00:01"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = request(&h.app, "POST", &path, Some(json!({"network": "nope"}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, _) = request(&h.app, "DELETE", &format!("/vms/{id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// A NIC's MAC is unique on its network: a second VM can't take one
/// another VM's NIC has there, at create, edit or attach. The same MAC on
/// another network is another NIC, and a VM saves its own NICs again.
#[tokio::test(flavor = "multi_thread")]
async fn a_mac_is_unique_on_its_network() {
    let h = harness(true);
    for (name, mode) in [
        ("lab", "NETWORK_MODE_NAT"),
        ("iso", "NETWORK_MODE_ISOLATED"),
    ] {
        let (status, body) = request(
            &h.app,
            "POST",
            "/networks",
            Some(json!({"name": name, "mode": mode, "bridge": format!("gxbr-{name}")})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let mac = "52:54:00:12:34:56";
    let (status, body) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm("v1", json!([{"network": "lab", "mac": mac}]))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let v1 = vm_id(&body);

    // Create: the same MAC on the same network, in any case.
    for m in [mac, "52:54:00:12:34:56".to_ascii_uppercase().as_str()] {
        let (status, body) = request(
            &h.app,
            "POST",
            "/vms",
            Some(vm("v2", json!([{"network": "lab", "mac": m}]))),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body["message"].as_str().unwrap().contains("in use"),
            "{body}"
        );
    }
    // Another network: allowed.
    let (status, body) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm("v2", json!([{"network": "iso", "mac": mac}]))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let v2 = vm_id(&body);

    let (status, body) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm("v3", json!([{"network": "lab"}]))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let v3 = vm_id(&body);
    let v3_lab = vm_of(&body)["nics"][0]["mac"].as_str().unwrap().to_string();

    // Attach: refused, and the VM keeps its NICs.
    let (status, body) = request(
        &h.app,
        "POST",
        &format!("/vms/{v3}/networks"),
        Some(json!({"network": "lab", "mac": mac})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (_, body) = request(&h.app, "GET", &format!("/vms/{v3}"), None).await;
    assert_eq!(vm_of(&body)["nics"].as_array().unwrap().len(), 1, "{body}");

    // Edit: v3 can't move its NIC to v1's MAC.
    let (status, body) = request(
        &h.app,
        "PATCH",
        &format!("/vms/{v3}"),
        Some(json!({"change": {"networks": [{"network": "lab", "mac": mac}]}})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // v1 saves its own NIC again, and adds one.
    let (status, body) = request(
        &h.app,
        "PATCH",
        &format!("/vms/{v1}"),
        Some(json!({"change": {"networks": [
            {"network": "lab", "mac": mac},
            {"network": "iso"}
        ]}})),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(vm_of(&body)["nics"].as_array().unwrap().len(), 2, "{body}");
    // But not a generated MAC v3 has.
    let (status, body) = request(
        &h.app,
        "POST",
        &format!("/vms/{v1}/networks"),
        Some(json!({"network": "lab", "mac": v3_lab})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // A deleted VM's MAC is free again.
    let (status, _) = request(&h.app, "DELETE", &format!("/vms/{v1}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = request(
        &h.app,
        "POST",
        &format!("/vms/{v3}/networks"),
        Some(json!({"network": "lab", "mac": mac})),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");

    for id in [&v2, &v3] {
        let (status, _) = request(&h.app, "DELETE", &format!("/vms/{id}"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_start_detaches_ports() {
    failed_start_detaches_ports_for("cloudhypervisor", "cloud-hypervisor").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn qemu_failed_start_detaches_ports() {
    failed_start_detaches_ports_for("qemu", "qemu-system-x86_64").await;
}

/// A hypervisor's short name (`qemu`, `cloudhypervisor`) as its proto name.
fn hypervisor_pb(h: &str) -> String {
    match h {
        "cloudhypervisor" => "HYPERVISOR_CLOUD_HYPERVISOR".into(),
        h => format!("HYPERVISOR_{}", h.to_ascii_uppercase()),
    }
}

async fn failed_start_detaches_ports_for(hypervisor: &str, binary: &str) {
    if std::process::Command::new(binary)
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipping: {binary} not installed");
        return;
    }
    let h = harness(true);
    h.manager.initialize().await.unwrap();
    h.manager.start_controllers();
    request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    let mut spec = vm("boom", json!([{"network": "lab"}]));
    spec["hypervisor"] = json!(hypervisor_pb(hypervisor));
    let (_, body) = request(&h.app, "POST", "/vms", Some(spec)).await;
    let id = vm_id(&body);
    let port = glidex_ovs::names::port_name(&id, 0).unwrap();

    // The firmware path doesn't exist, so the launch fails after the port
    // was attached (spec/12-reconciliation.md §9.1 step 5).
    let (status, body) = request(&h.app, "POST", &format!("/vms/{id}/start?wait=60"), None).await;
    assert!(
        status.is_server_error() || status.is_client_error(),
        "{status} {body}"
    );
    assert_eq!(state(&body["details"]["vm"]), "failed", "{body}");
    let calls = h.exec.calls();
    let attached = calls
        .iter()
        .position(|c| c.starts_with(&format!("ip tuntap add dev {port}")))
        .expect("attached");

    // Ports belong to the VM while it should run (D16); stopping it
    // releases them.
    let (status, body) = request(&h.app, "POST", &format!("/vms/{id}/stop?wait=60"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // `created` when the launch failed before anything ran (QEMU refuses
    // the missing firmware while building its command line).
    assert!(
        matches!(state(vm_of(&body)).as_str(), "stopped" | "created"),
        "{body}"
    );
    let calls = h.exec.calls();
    let detached = calls
        .iter()
        .rposition(|c| c == &format!("ovs-vsctl --if-exists del-port {port}"))
        .expect("detached");
    assert!(detached > attached);
    assert!(vm_of(&body)["nics"][0]["port"].is_null(), "{body}");
    request(&h.app, "DELETE", &format!("/vms/{id}?wait=30"), None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ovs_status_and_bridges() {
    let h = harness(true);
    // Two ports in one subnet netd doesn't manage (spec/09-networking.md §8.6).
    h.exec.on(
        "ip -j addr show",
        Output::ok(
            r#"[{"ifname":"ib0","addr_info":[{"local":"10.40.1.5","prefixlen":24,"scope":"global"}]},
                {"ifname":"ib1","addr_info":[{"local":"10.40.1.6","prefixlen":24,"scope":"global"}]}]"#,
        ),
    );
    h.exec
        .file("/proc/sys/net/ipv4/conf/ib0/arp_ignore", "1\n")
        .file("/proc/sys/net/ipv4/conf/ib0/rp_filter", "1\n");
    let (status, body) = request(&h.app, "GET", "/ovs/status", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["netd"]["available"], true);
    assert_eq!(body["netd"]["access"], "NETD_ACCESS_FULL");
    assert_eq!(body["host"]["ovs_version"], "3.7.1");
    let shared = &body["source_routes"]["subnets"][0];
    assert_eq!(shared["subnet"], "10.40.1.0/24", "{body}");
    assert!(
        shared["managed"].is_null() || shared["managed"] == false,
        "{body}"
    );
    let ib0 = &shared["ports"][0];
    assert_eq!(ib0["ifname"], "ib0");
    assert_eq!(ib0["addresses"][0]["address"], "10.40.1.5");
    assert_eq!(
        ib0["addresses"][0]["state"],
        "SOURCE_ADDRESS_STATE_UNMANAGED"
    );
    assert_eq!(
        (ib0["arp_ignore"].as_u64(), ib0["rp_filter"].as_u64()),
        (Some(1), Some(1)),
        "{body}"
    );

    let (status, body) = request(
        &h.app,
        "POST",
        "/ovs/bridges",
        Some(json!({"name": "gxbr-lab", "datapath": "DATAPATH_SYSTEM"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["bridge"]["spec"]["datapath"], "DATAPATH_SYSTEM",
        "{body}"
    );
    let (status, body) = request(&h.app, "GET", "/ovs/bridges", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["bridges"][0]["spec"]["name"], "gxbr-lab");
    // The same over RPC (glidex.host.v1).
    let (status, body) = request(
        &h.app,
        "POST",
        "/glidex.host.v1.HostNetworkService/ListBridges",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["bridges"][0]["spec"]["name"], "gxbr-lab");
    let (status, body) = request(
        &h.app,
        "POST",
        "/glidex.host.v1.HostNetworkService/GetOvsStatus",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["host"]["ovs_version"], "3.7.1", "{body}");
    let (status, body) = request(
        &h.app,
        "POST",
        "/glidex.host.v1.PciService/ListPciDevices",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = request(&h.app, "GET", "/ovs/bridges/gxbr-lab/uplinks", None).await;
    assert_eq!((status, &body), (StatusCode::OK, &json!({})), "no uplinks");

    let (status, body) = request(
        &h.app,
        "POST",
        "/ovs/bridges",
        Some(json!({"name": "Bad!", "datapath": "DATAPATH_SYSTEM"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "invalid_network");
}

/// spec/12-reconciliation.md §10.3: the network controller checks netd's
/// records and reports the network's phase.
#[tokio::test(flavor = "multi_thread")]
async fn network_controller_reports_the_phase() {
    let h = harness(true);
    h.manager.start_controllers();
    let (status, _) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let mut net = Value::Null;
    for _ in 0..50 {
        let (_, n) = request(&h.app, "GET", "/networks/lab", None).await;
        if n["network"]["conditions"]
            .as_array()
            .is_some_and(|c| !c.is_empty())
        {
            net = n["network"].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // The fake OVS reports the bridge with no ports and no running
    // dnsmasq: the controller says what is missing instead of guessing.
    assert!(
        matches!(
            net["phase"].as_str(),
            Some("NETWORK_PHASE_READY" | "NETWORK_PHASE_DEGRADED")
        ),
        "{net}"
    );
    let ready = &net["conditions"][0];
    assert_eq!(ready["kind"], "Ready", "{net}");
    if net["phase"] == "NETWORK_PHASE_DEGRADED" {
        assert!(!ready["message"].as_str().unwrap().is_empty(), "{net}");
        let (status, ev) = request(&h.app, "GET", "/networks/lab/events", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ev["events"][0]["reason"], "Degraded", "{ev}");
    }
    h.manager.stop_controllers().await;
}

/// An isolated network's bridge is marked isolated in netd, which fences
/// it off from the host (spec/11-security.md §8.4); bridges recorded before
/// the flag existed are marked by the network controller.
#[tokio::test(flavor = "multi_thread")]
async fn isolated_networks_are_fenced_by_netd() {
    use glidex_netd::proto::{BridgeRecord, Op};
    use glidex_ovs::bridge::{BridgeSpec, Datapath};
    let h = harness(true);
    let netd = Netd::new(h._dir.path().join("run"));
    let isolated = |name: &str| {
        netd.call::<Vec<BridgeRecord>>(Op::ListBridges)
            .unwrap()
            .into_iter()
            .find(|b| b.spec.name == name)
            .map(|b| b.spec.isolated)
    };

    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "iso", "mode": "NETWORK_MODE_ISOLATED", "bridge": "gxbr-iso"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let iso = body["network"]["id"].as_str().unwrap().to_string();
    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(isolated("gxbr-iso"), Some(true));
    assert_eq!(
        isolated("gxbr-lab"),
        Some(false),
        "NAT bridges are fenced by their NAT rules"
    );

    // A record from before the flag: the controller marks it.
    let old = BridgeSpec {
        name: "gxbr-iso".into(),
        datapath: Datapath::System,
        mtu: None,
        adopt: false,
        isolated: false,
    };
    netd.call::<BridgeRecord>(Op::EnsureBridge(old)).unwrap();
    assert_eq!(isolated("gxbr-iso"), Some(false));
    h.manager.reconcile_network(&iso).await.unwrap();
    assert_eq!(isolated("gxbr-iso"), Some(true));
    let (_, ev) = request(&h.app, "GET", "/networks/iso/events", None).await;
    assert_eq!(ev["events"][0]["reason"], "BridgeUpdated", "{ev}");
    // Then it is left alone.
    h.manager.reconcile_network(&iso).await.unwrap();
    let (_, ev2) = request(&h.app, "GET", "/networks/iso/events", None).await;
    assert_eq!(
        ev2["events"].as_array().unwrap().len(),
        ev["events"].as_array().unwrap().len(),
        "{ev2}"
    );
}

/// netd lost its records (state database wiped): the NAT is created again
/// while no VM uses the network, but only reported once one does, since a
/// new subnet would renumber its VMs.
#[tokio::test(flavor = "multi_thread")]
async fn lost_nat_is_recreated_only_without_vms() {
    use glidex_netd::proto::{NatInfo, Op};
    let h = harness(true);
    let netd = Netd::new(h._dir.path().join("run"));
    let nat_exists = || {
        netd.call::<Vec<NatInfo>>(Op::ListNat)
            .unwrap()
            .iter()
            .any(|n| n.state.bridge == "gxbr-lab")
    };
    let lose_nat = || {
        netd.call::<Value>(Op::DeleteNat {
            bridge: "gxbr-lab".into(),
        })
        .unwrap();
    };

    let (_, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    let lab = body["network"]["id"].as_str().unwrap().to_string();
    assert!(nat_exists());

    lose_nat();
    assert!(!nat_exists());
    h.manager.reconcile_network(&lab).await.unwrap();
    assert!(nat_exists(), "no VM uses it: the NAT is created again");
    let (_, ev) = request(&h.app, "GET", "/networks/lab/events", None).await;
    assert_eq!(ev["events"][0]["reason"], "NatRestored", "{ev}");

    let (status, body) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm("v1", json!([{"network": "lab"}]))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    lose_nat();
    h.manager.reconcile_network(&lab).await.unwrap();
    assert!(
        !nat_exists(),
        "a VM uses it: not renumbered behind its back"
    );
    let (_, net) = request(&h.app, "GET", "/networks/lab", None).await;
    let net = &net["network"];
    assert_eq!(net["phase"], "NETWORK_PHASE_DEGRADED", "{net}");
    assert_eq!(
        net["conditions"][0]["message"], "netd has no NAT for it",
        "{net}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn netd_errors_map_to_rest() {
    // OVS not running: creating a network is unsupported on this host.
    let h = harness(false);
    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "unsupported_on_host");
    assert!(body["details"]["missing"].as_array().is_some());

    // No netd at all.
    let dir = TempDir::new().unwrap();
    let manager =
        VmManager::with_db_path_and_netd(dir.path().join("cp.db"), Netd::new(dir.path())).unwrap();
    let app = create_router(manager);
    let (status, body) = request(
        &app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "netd_unavailable");
    let (status, body) = request(&app, "GET", "/ovs/status", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["netd"]["available"], false);
    // VMs without networks still work.
    let mut v = vm("plain", json!([]));
    v.as_object_mut().unwrap().remove("networks");
    let (status, _) = request(&app, "POST", "/vms", Some(v)).await;
    assert_eq!(status, StatusCode::CREATED);
}

/// Project networks, quotas and two-sided sharing (spec/11-security.md §6.2).
#[tokio::test(flavor = "multi_thread")]
async fn project_networks_and_sharing() {
    let h = harness(true);
    let pa = h
        .manager
        .projects()
        .create("pa", String::new(), None)
        .unwrap()
        .id;
    let pb = h
        .manager
        .projects()
        .create("pb", String::new(), None)
        .unwrap()
        .id;

    let (status, net) = request(
        &h.app,
        "POST",
        &format!("/projects/{pa}/networks"),
        Some(json!({"name": "pnet", "mode": "NETWORK_MODE_NAT"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{net}");
    let net = &net["network"];
    let pnet = net["id"].as_str().unwrap().to_string();
    assert_eq!(net["project"], pa);
    assert!(net["bridge"].as_str().unwrap().starts_with("gxp-"), "{net}");
    // Project networks are NAT or isolated, never bridged, and pick their own bridge.
    let (status, _) = request(
        &h.app,
        "POST",
        &format!("/projects/{pa}/networks"),
        Some(json!({"name": "x", "mode": "NETWORK_MODE_BRIDGED"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = request(
        &h.app,
        "POST",
        &format!("/projects/{pa}/networks"),
        Some(json!({"name": "x", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-mine"})),
    )
    .await;
    // Not a field of a project network's create (the proto shape refuses it).
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let pc = h
        .manager
        .projects()
        .create("pc", String::new(), None)
        .unwrap()
        .id;
    let (status, iso) = request(
        &h.app,
        "POST",
        &format!("/projects/{pc}/networks"),
        Some(json!({"name": "iso", "mode": "NETWORK_MODE_ISOLATED"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{iso}");
    let iso = &iso["network"];
    assert_eq!(
        (
            iso["mode"].as_str(),
            iso["port_type"].as_str(),
            iso["project"].as_str()
        ),
        (
            Some("NETWORK_MODE_ISOLATED"),
            Some("PORT_TYPE_TAP"),
            Some(pc.as_str())
        )
    );
    // vhost-user is allowed too, but only where the host has DPDK (this one hasn't).
    let (status, body) = request(
        &h.app,
        "POST",
        &format!("/projects/{pc}/networks"),
        Some(json!({"name": "iso-dpdk", "mode": "NETWORK_MODE_ISOLATED", "port_type": "PORT_TYPE_VHOST_USER"})),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("unsupported_on_host")
        ),
        "{body}"
    );
    // An isolated network has no subnet to choose.
    let (status, _) = request(
        &h.app,
        "POST",
        &format!("/projects/{pc}/networks"),
        Some(json!({"name": "iso2", "mode": "NETWORK_MODE_ISOLATED", "subnet": "10.99.0.0/24"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Quota: 2 project networks by default.
    let req = |n: &str| serde_json::from_value(json!({"name": n, "mode": "nat"})).unwrap();
    h.manager
        .create_project_network(
            &pa,
            req("pnet2"),
            glidex_control_plane::tenancy::QuotaMode::Enforce,
        )
        .await
        .unwrap();
    let over = h
        .manager
        .create_project_network(
            &pa,
            req("pnet3"),
            glidex_control_plane::tenancy::QuotaMode::Enforce,
        )
        .await;
    assert!(
        matches!(
            over,
            Err(glidex_control_plane::state::VmManagerError::QuotaExceeded(
                _
            ))
        ),
        "{over:?}"
    );

    // Not usable from another project until shared and accepted; the
    // refusal names the network and who can share it (spec/11 decision 27).
    let mut spec = vm("b1", json!([{"network": "pnet"}]));
    spec["project"] = json!(pb);
    let (status, body) = request(&h.app, "POST", "/vms", Some(spec.clone())).await;
    assert_eq!(
        (status, body["error"].as_str(), body["message"].as_str()),
        (
            StatusCode::FORBIDDEN,
            Some("forbidden"),
            Some(format!(
                "not allowed: useNetwork on network {pnet}: it is another project's network and not shared with project {pb}; its owner can share it"
            )
            .as_str())
        ),
        "{body}"
    );
    // Project networks are never granted, only shared.
    let (status, _) = request(
        &h.app,
        "PUT",
        "/networks/pnet/grants",
        Some(json!({"grants": [pb]})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = request(
        &h.app,
        "POST",
        "/networks/pnet/shares",
        Some(json!({"project": pb})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    // Offers to unknown projects look the same and record nothing.
    let (status, _) = request(
        &h.app,
        "POST",
        "/networks/pnet/shares",
        Some(json!({"project": "no-such-project"})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, shares) = request(
        &h.app,
        "GET",
        &format!("/projects/{pb}/network-shares"),
        None,
    )
    .await;
    let expires = shares["shares"][0]["expires_at"].clone();
    assert!(expires.is_string(), "{shares}");
    assert_eq!(
        shares,
        json!({"shares": [{"network": pnet, "network_name": "pnet", "owner_project": pa, "status": "SHARE_STATUS_OFFERED", "expires_at": expires}]})
    );
    // An offer alone grants nothing.
    let (status, _) = request(&h.app, "POST", "/vms", Some(spec.clone())).await;
    assert!(status.is_client_error());

    let (status, body) = request(
        &h.app,
        "POST",
        &format!("/projects/{pb}/network-shares/pnet/accept"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["network"]["shares"], json!([pb]));
    let (status, body) = request(&h.app, "POST", "/vms", Some(spec)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = vm_id(&body);

    // Ending the share is refused while the target's VMs use it.
    let (status, _) = request(
        &h.app,
        "DELETE",
        &format!("/networks/pnet/shares/{pb}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = request(
        &h.app,
        "DELETE",
        &format!("/projects/{pb}/network-shares/pnet"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Deleting the network is refused too.
    let (status, _) = request(&h.app, "DELETE", "/networks/pnet", None).await;
    assert_eq!(status, StatusCode::CONFLICT);

    request(&h.app, "DELETE", &format!("/vms/{id}"), None).await;
    let (status, _) = request(
        &h.app,
        "DELETE",
        &format!("/projects/{pb}/network-shares/pnet"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, shares) = request(
        &h.app,
        "GET",
        &format!("/projects/{pb}/network-shares"),
        None,
    )
    .await;
    assert_eq!(shares, json!({}));
    // A project that still owns networks can't be deleted.
    let (status, _) = request(&h.app, "DELETE", &format!("/projects/{pa}"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

/// Deleting a network is a request the network controller finishes
/// (spec/12-reconciliation.md §6.3, §10.3): with netd away it waits, says
/// why, and keeps the network from new VMs; once netd is back, netd's NAT
/// and bridge go, then the record.
#[tokio::test(flavor = "multi_thread")]
async fn network_deletion_waits_for_netd() {
    let Harness {
        app,
        manager,
        exec,
        _dir: dir,
    } = harness(true);
    let (status, body) = request(
        &app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    drop(app);
    drop(manager);

    // The same database, with netd unreachable.
    let away = dir.path().join("away");
    std::fs::create_dir_all(&away).unwrap();
    let manager =
        VmManager::with_db_path_and_netd(dir.path().join("cp.db"), Netd::new(&away)).unwrap();
    let app = create_router(manager.clone());
    let (status, net) = request(&app, "DELETE", "/networks/lab", None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{net}");
    let net = &net["network"];
    assert!(net["deletion_requested_at"].is_string(), "{net}");
    assert_eq!(net["phase"], "NETWORK_PHASE_NETD_UNAVAILABLE", "{net}");
    assert_eq!(net["conditions"][0]["reason"], "NetdUnavailable", "{net}");
    // No new VM may use it meanwhile.
    let (status, body) = request(
        &app,
        "POST",
        "/vms",
        Some(vm("late", json!([{"network": "lab"}]))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("being deleted"),
        "{body}"
    );
    drop(app);
    drop(manager);

    // netd is back: the controller finishes the deletion.
    let manager = VmManager::with_db_path_and_netd(
        dir.path().join("cp.db"),
        Netd::new(dir.path().join("run")),
    )
    .unwrap();
    let app = create_router(manager.clone());
    manager.start_controllers();
    let mut gone = false;
    for _ in 0..100 {
        let (status, _) = request(&app, "GET", "/networks/lab", None).await;
        if status == StatusCode::NOT_FOUND {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(gone, "the network controller deleted it");
    let calls = exec.calls();
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("ip addr del") || c.contains("gxbr-lab")),
        "{calls:#?}"
    );
    manager.stop_controllers().await;
}

/// Host networks granted to a whole tenant (spec/19-tenancy.md D25), and
/// project networks shared only within their tenant.
#[tokio::test(flavor = "multi_thread")]
async fn host_networks_are_granted_to_tenants_and_shares_stay_in_one() {
    use glidex_control_plane::tenants::DEFAULT_TENANT;
    let h = harness(true);
    let (status, t) = request(&h.app, "POST", "/tenants", Some(json!({"slug": "acme"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{t}");
    let acme = t["tenant"]["id"].as_str().unwrap().to_string();
    let (status, a) = request(&h.app, "PUT", "/admissions/acme", Some(json!({}))).await;
    assert!(status.is_success(), "{a}");
    let projects = h.manager.projects();
    let pa = projects
        .create_in(&acme, "pa", String::new(), None)
        .unwrap()
        .id;
    let pa2 = projects
        .create_in(&acme, "pa2", String::new(), None)
        .unwrap()
        .id;
    let pd = projects.create("pd", String::new(), None).unwrap().id;
    let in_project = |name: &str, project: &str, net: &str| {
        let mut spec = vm(name, json!([{"network": net}]));
        spec["project"] = json!(project);
        spec
    };

    // Granted to acme, by slug: its projects may attach, others may not.
    let (status, net) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "tenants": ["acme"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{net}");
    assert_eq!(net["network"]["tenant_grants"], json!([acme]));
    assert!(
        net["network"]["grants"].is_null(),
        "no default project grant: {net}"
    );
    let (status, body) = request(&h.app, "POST", "/vms", Some(in_project("a1", &pa, "lab"))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = request(&h.app, "POST", "/vms", Some(in_project("d1", &pd, "lab"))).await;
    assert!(status.is_client_error(), "{status} {body}");
    // Cedar (base.network-grant) refuses before the manager's own check.
    assert!(
        body["error"] == "forbidden" || body["message"].as_str().unwrap().contains("not available"),
        "{body}"
    );

    // Regranted to the default tenant instead.
    let (status, net) = request(
        &h.app,
        "PUT",
        "/networks/lab/grants",
        Some(json!({"tenants": [DEFAULT_TENANT]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{net}");
    assert_eq!(net["network"]["tenant_grants"], json!([DEFAULT_TENANT]));
    let (status, body) = request(&h.app, "POST", "/vms", Some(in_project("d2", &pd, "lab"))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) = request(&h.app, "POST", "/vms", Some(in_project("a2", &pa, "lab"))).await;
    assert!(status.is_client_error());
    let (status, _) = request(
        &h.app,
        "PUT",
        "/networks/lab/grants",
        Some(json!({"tenants": ["no-such-tenant"]})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A project network of acme is offered to another acme project, but an
    // offer to the default tenant's project records nothing, with the
    // same answer.
    let (status, body) = request(
        &h.app,
        "POST",
        &format!("/projects/{pa}/networks"),
        Some(json!({"name": "apnet", "mode": "NETWORK_MODE_ISOLATED"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for target in [&pd, &pa2] {
        let (status, why) = request(
            &h.app,
            "POST",
            "/networks/apnet/shares",
            Some(json!({"project": target})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{why}");
    }
    let (_, shares) = request(
        &h.app,
        "GET",
        &format!("/projects/{pd}/network-shares"),
        None,
    )
    .await;
    assert_eq!(shares, json!({}), "nothing across tenants");
    let (_, shares) = request(
        &h.app,
        "GET",
        &format!("/projects/{pa2}/network-shares"),
        None,
    )
    .await;
    assert_eq!(
        shares["shares"][0]["status"], "SHARE_STATUS_OFFERED",
        "{shares}"
    );
}

/// H26, H27 (spec/22-host-topology.md): a host network's grant names its
/// project by id, `<tenant>/<project>` or a bare name only one project
/// has.
#[tokio::test(flavor = "multi_thread")]
async fn host_network_grants_name_one_project() {
    let h = harness(true);
    let mut ids = Vec::new();
    for slug in ["acme", "lab"] {
        let (status, t) = request(&h.app, "POST", "/tenants", Some(json!({"slug": slug}))).await;
        assert_eq!(status, StatusCode::CREATED, "{t}");
        ids.push(t["tenant"]["id"].as_str().unwrap().to_string());
    }
    let (acme, lab) = (ids[0].clone(), ids[1].clone());
    let projects = h.manager.projects();
    let acme_web = projects
        .create_in(&acme, "web", String::new(), None)
        .unwrap()
        .id;
    let lab_web = projects
        .create_in(&lab, "web", String::new(), None)
        .unwrap()
        .id;
    let only = projects
        .create_in(&lab, "only", String::new(), None)
        .unwrap()
        .id;

    // A bare name two projects have is refused, saying how to name one.
    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "grants": ["web"]})),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::CONFLICT, Some("ambiguous")),
        "{body}"
    );
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("<tenant>/<project>"),
        "{body}"
    );

    // `<tenant>/<project>`, and a bare name only one project has.
    let (status, net) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "grants": ["acme/web", "only"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{net}");
    let mut granted: Vec<String> = net["network"]["grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g.as_str().unwrap().to_string())
        .collect();
    granted.sort();
    let mut want = vec![acme_web.clone(), only.clone()];
    want.sort();
    assert_eq!(granted, want);

    // Regranting checks the same way.
    let (status, body) = request(
        &h.app,
        "PUT",
        "/networks/lab/grants",
        Some(json!({"grants": ["web"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, net) = request(
        &h.app,
        "PUT",
        "/networks/lab/grants",
        Some(json!({"grants": [format!("{lab}/web")]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{net}");
    assert_eq!(net["network"]["grants"], json!([lab_web]));

    // A VM of a project without a grant is refused, naming the network and
    // who can grant it (spec/11-security.md decision 27).
    // (A project of the default tenant: the others aren't admitted here.)
    let lab_net = net["network"]["id"].as_str().unwrap().to_string();
    let other = projects.create("other", String::new(), None).unwrap().id;
    let mut spec = vm("v1", json!([{"network": lab_net}]));
    spec["project"] = json!(other);
    let (status, body) = request(&h.app, "POST", "/vms", Some(spec)).await;
    assert_eq!(
        (status, body["error"].as_str(), body["message"].as_str()),
        (
            StatusCode::FORBIDDEN,
            Some("forbidden"),
            Some(format!(
                "not allowed: useNetwork on network {lab_net}: project {other} has no grant on it; an operator can grant it"
            )
            .as_str())
        ),
        "{body}"
    );
}

/// D24 (spec/19-tenancy.md): networks are keyed by id; a project network's
/// name is unique in its tenant, a host network's on the cluster. A name
/// several networks have is ambiguous where both are in view; a VM's NIC
/// names its network by id, with the name beside it; the RPC transport
/// takes the same keys.
#[tokio::test(flavor = "multi_thread")]
async fn network_names_are_per_tenant_and_ids_are_the_keys() {
    let h = harness(true);
    let (status, t) = request(&h.app, "POST", "/tenants", Some(json!({"slug": "acme"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{t}");
    let (status, a) = request(&h.app, "PUT", "/admissions/acme", Some(json!({}))).await;
    assert!(status.is_success(), "{a}");
    let acme = t["tenant"]["id"].as_str().unwrap().to_string();
    let projects = h.manager.projects();
    let pa = projects
        .create_in(&acme, "pa", String::new(), None)
        .unwrap()
        .id;
    let pa2 = projects
        .create_in(&acme, "pa2", String::new(), None)
        .unwrap()
        .id;
    let pd = projects.create("pd", String::new(), None).unwrap().id;
    let create = |project: &str| {
        let uri = format!("/projects/{project}/networks");
        let app = h.app.clone();
        async move {
            request(
                &app,
                "POST",
                &uri,
                Some(json!({"name": "web", "mode": "NETWORK_MODE_ISOLATED"})),
            )
            .await
        }
    };

    // Two tenants may each have `web`; one tenant may not have two.
    let (status, a_web) = create(&pa).await;
    assert_eq!(status, StatusCode::CREATED, "{a_web}");
    let (status, d_web) = create(&pd).await;
    assert_eq!(status, StatusCode::CREATED, "{d_web}");
    let (status, body) = create(&pa2).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let a_id = a_web["network"]["id"].as_str().unwrap().to_string();
    let d_id = d_web["network"]["id"].as_str().unwrap().to_string();
    assert_ne!(a_id, d_id);
    assert_ne!(a_web["network"]["bridge"], d_web["network"]["bridge"]);
    // A host network can't take a name a project network has.
    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "web", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Seeing both (the test caller sees every project): the name is
    // ambiguous, the ids are not.
    let (status, body) = request(&h.app, "GET", "/networks/web", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "ambiguous", "{body}");
    let (status, body) = request(&h.app, "GET", &format!("/networks/{a_id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["network"]["project"], pa.as_str());

    // A VM's network name resolves in its project's tenant, and its NIC
    // carries the id and the name.
    let mut spec = vm("v1", json!([{"network": "web"}]));
    spec["project"] = json!(pd);
    let (status, body) = request(&h.app, "POST", "/vms", Some(spec)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let nic = &vm_of(&body)["nics"][0];
    assert_eq!(
        (nic["network"].as_str(), nic["network_name"].as_str()),
        (Some(d_id.as_str()), Some("web")),
        "{body}"
    );
    let vm = vm_id(&body);

    // The same over RPC (Connect, JSON).
    let (status, body) = request(
        &h.app,
        "POST",
        "/glidex.network.v1.NetworkService/GetNetwork",
        Some(json!({"id": d_id})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["network"]["name"], "web");
    assert_eq!(body["network"]["mode"], "NETWORK_MODE_ISOLATED");
    let (status, body) = request(
        &h.app,
        "POST",
        "/glidex.network.v1.NetworkService/GetNetwork",
        Some(json!({"id": "web"})),
    )
    .await;
    // `ambiguous` (the ErrorInfo reason) is a failed precondition in RPCs.
    assert_eq!(body["code"], "failed_precondition", "{status} {body}");
    let (status, body) = request(
        &h.app,
        "POST",
        "/glidex.network.v1.NetworkService/ListNetworks",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["networks"].as_array().unwrap().len(), 2, "{body}");
    let (status, body) = request(
        &h.app,
        "POST",
        "/glidex.network.v1.RouterService/ListRouters",
        Some(json!({"project": pa})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Deleting by id leaves the other tenant's `web` alone.
    let (status, body) = request(&h.app, "DELETE", &format!("/vms/{vm}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = request(&h.app, "DELETE", &format!("/networks/{d_id}"), None).await;
    assert!(status.is_success(), "{status} {body}");
    let (status, body) = request(&h.app, "GET", "/networks/web", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["network"]["id"], a_id.as_str());
}

/// The next message of a Connect server stream (`application/connect+json`);
/// `None` at its end.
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
        let frame = tokio::time::timeout(std::time::Duration::from_secs(15), body.frame())
            .await
            .expect("a frame within 15 s")?
            .unwrap();
        if let Ok(data) = frame.into_data() {
            buf.extend_from_slice(&data);
        }
    }
}

/// `glidex.watch.v1.WatchService.WatchEvents` (spec/18-grpc.md G4): an
/// object's events as a stream, the ones it has, `synced`, then new ones
/// as they happen.
#[tokio::test(flavor = "multi_thread")]
async fn a_networks_events_stream_as_they_happen() {
    use glidex_netd::proto::Op;
    let h = harness(true);
    let (_, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    let lab = body["network"]["id"].as_str().unwrap().to_string();
    let mut req = vec![0u8];
    let msg = json!({"kind": "WATCH_KIND_NETWORK", "id": lab}).to_string();
    req.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    req.extend_from_slice(msg.as_bytes());
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/glidex.watch.v1.WatchService/WatchEvents")
                .header("content-type", "application/connect+json")
                .body(Body::from(req))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let mut buf = Vec::new();
    loop {
        let e = next_frame(&mut body, &mut buf).await.expect("synced");
        if e["type"] == "WATCH_EVENT_TYPE_SYNCED" {
            break;
        }
        assert_eq!(e["type"], "WATCH_EVENT_TYPE_ADDED", "{e}");
    }
    // netd lost the NAT; the controller makes it again and says so.
    let netd = Netd::new(h._dir.path().join("run"));
    netd.call::<Value>(Op::DeleteNat {
        bridge: "gxbr-lab".into(),
    })
    .unwrap();
    h.manager.reconcile_network(&lab).await.unwrap();
    let e = next_frame(&mut body, &mut buf).await.expect("an event");
    assert_eq!(e["type"], "WATCH_EVENT_TYPE_ADDED", "{e}");
    assert_eq!(e["event"]["reason"], "NatRestored", "{e}");

    // A kind without events, or an object the caller can't see, is refused.
    let mut req = vec![0u8];
    let msg = json!({"kind": "WATCH_KIND_NODE", "id": "local"}).to_string();
    req.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    req.extend_from_slice(msg.as_bytes());
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/glidex.watch.v1.WatchService/WatchEvents")
                .header("content-type", "application/connect+json")
                .body(Body::from(req))
                .unwrap(),
        )
        .await
        .unwrap();
    let mut body = resp.into_body();
    let mut buf = Vec::new();
    assert!(
        next_frame(&mut body, &mut buf).await.is_none(),
        "refused: the stream ends at once with its error"
    );
}

/// spec/29-workload-identity.md §15: a node NAT network's guests may be given
/// this host's API; netd opens its ports for that bridge only, and closes
/// them again. An isolated network's can't.
#[tokio::test(flavor = "multi_thread")]
async fn a_nat_network_may_open_the_hosts_api() {
    let h = harness(true);
    let (status, net) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{net}");
    let id = net["network"]["id"].as_str().unwrap().to_string();
    assert!(
        net["network"].get("host_api").is_none(),
        "closed by default"
    );
    let last_nft = || {
        h.exec
            .calls()
            .into_iter()
            .rfind(|c| c.starts_with("nft -f -") && c.contains("table inet glidex {"))
            .unwrap_or_default()
    };
    let open = "iifname \"gxbr-lab\" tcp dport { 8841 } accept";
    assert!(!last_nft().contains(open));

    let (status, net) = request(
        &h.app,
        "PUT",
        "/networks/lab/host_api",
        Some(json!({"host_api": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{net}");
    assert_eq!(net["network"]["host_api"], true, "{net}");
    h.manager.reconcile_network(&id).await.unwrap();
    assert!(last_nft().contains(open), "{}", last_nft());
    let (_, ev) = request(&h.app, "GET", "/networks/lab/events", None).await;
    assert!(ev.to_string().contains("HostApi"), "{ev}");

    let (status, _) = request(
        &h.app,
        "PUT",
        "/networks/lab/host_api",
        Some(json!({"host_api": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    h.manager.reconcile_network(&id).await.unwrap();
    assert!(!last_nft().contains(open), "{}", last_nft());

    let (status, _) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "iso", "mode": "NETWORK_MODE_ISOLATED", "bridge": "gxbr-iso"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = request(
        &h.app,
        "PUT",
        "/networks/iso/host_api",
        Some(json!({"host_api": true})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// A node network created for another node: recorded for that node,
/// `PENDING`, and nothing of it made here (that node's controller makes
/// its bridge and NAT). A subnet or a bridged network can't be made from
/// here; an unknown node is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_network_may_be_made_for_another_node() {
    use glidex_control_plane::node::Node;
    use glidex_netd::proto::{BridgeRecord, NatInfo, Op};
    let h = harness(true);
    let me = h.manager.local_node_id();
    let spec =
        |name: &str| serde_json::from_value(json!({"name": name, "role": "server"})).unwrap();
    h.manager
        .nodes()
        .put(&Node::new(&me, spec("here")))
        .unwrap();
    let other = Node::new("00000000-0000-4000-8000-0000000000aa", spec("other"));
    h.manager.nodes().put(&other).unwrap();
    let netd = Netd::new(h._dir.path().join("run"));
    let here = |bridge: &str| {
        let b = netd
            .call::<Vec<BridgeRecord>>(Op::ListBridges)
            .unwrap()
            .iter()
            .any(|r| r.spec.name == bridge);
        let n = netd
            .call::<Vec<NatInfo>>(Op::ListNat)
            .unwrap()
            .iter()
            .any(|n| n.state.bridge == bridge);
        (b, n)
    };
    let mk = |name: &str, extra: Value| {
        let mut b =
            json!({"name": name, "mode": "NETWORK_MODE_NAT", "bridge": format!("gxbr-{name}")});
        b.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        b
    };

    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(mk("far", json!({"node": "other"}))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let net = &body["network"];
    assert_eq!(net["node"], other.meta.id.as_str(), "{net}");
    assert_eq!(net["phase"], "NETWORK_PHASE_PENDING", "{net}");
    assert_eq!(
        here("gxbr-far"),
        (false, false),
        "made on its node, not here"
    );
    let id = net["id"].as_str().unwrap().to_string();
    h.manager.reconcile_network(&id).await.unwrap();
    assert_eq!(here("gxbr-far"), (false, false), "not this node's to make");

    // This node, by name: made here at once, as without `node`.
    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(mk("near", json!({"node": "here"}))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["network"]["node"], me.as_str());
    assert_eq!(body["network"]["phase"], "NETWORK_PHASE_READY");
    assert_eq!(here("gxbr-near"), (true, true));

    for (name, extra) in [
        ("sub", json!({"node": "other", "subnet": "10.89.7.0/24"})),
        ("unknown", json!({"node": "no-such-node"})),
        (
            "cl",
            json!({"node": "other", "scope": "NETWORK_SCOPE_CLUSTER"}),
        ),
    ] {
        let (status, body) = request(&h.app, "POST", "/networks", Some(mk(name, extra))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
    }
    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(
            json!({"name": "br", "mode": "NETWORK_MODE_BRIDGED", "bridge": "br0", "node": "other"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// spec/09-networking.md decision 19: `port_security: false` on a NIC
/// needs `setPortSecurity` (a project owner's) and, on a host network,
/// `setHostPortSecurity` (a net-admin's); an editor attaches NICs but
/// can't lift their checks. The VM shows the value on its NICs.
#[tokio::test(flavor = "multi_thread")]
async fn port_security_off_needs_its_permission() {
    use glidex_control_plane::api::App;
    use glidex_control_plane::auth::{AuthService, store::TokenKind};
    use glidex_control_plane::authz::Ent;
    use glidex_control_plane::config::Config;

    let h = harness(true);
    let pa = h
        .manager
        .projects()
        .create("pa", String::new(), None)
        .unwrap()
        .id;
    // As the local administrator (the unauthenticated test router).
    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab", "all_projects": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = request(
        &h.app,
        "POST",
        &format!("/projects/{pa}/networks"),
        Some(json!({"name": "pnet", "mode": "NETWORK_MODE_ISOLATED"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let dir = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.authz.policy_files_dir = dir.path().join("policies");
    let auth = AuthService::new(h.manager.database(), cfg).unwrap();
    let app = Arc::new(App {
        manager: h.manager.clone(),
        auth,
    });
    let router = glidex_control_plane::api::router(app.clone());
    let user = |name: &str| {
        let id = app
            .auth
            .store
            .user_for_identity("pam", name, name, None, true)
            .unwrap()
            .unwrap()
            .id;
        let token = app
            .auth
            .create_token(
                "t",
                TokenKind::Personal { owner: id.clone() },
                &id,
                None,
                None,
                None,
            )
            .unwrap()
            .0;
        (id, token)
    };
    let link = |role: &str, who: &str, on: Ent| {
        if on == Ent::Cluster {
            app.auth
                .tenants
                .add_member(
                    glidex_control_plane::tenants::ADMIN_TENANT,
                    Ent::User(who.into()),
                    "test",
                )
                .unwrap();
        }
        app.auth
            .add_link(role, Ent::User(who.into()), on, "test")
            .unwrap();
    };
    let (owner, ot) = user("owner");
    let (editor, et) = user("editor");
    link("role.owner", &owner, Ent::Project(pa.clone()));
    link("role.editor", &editor, Ent::Project(pa.clone()));
    for u in [&owner, &editor] {
        link("grant.host-paths", u, Ent::Cluster);
    }
    let call = |method: &'static str, path: String, body: Value, token: String| {
        let router = router.clone();
        async move {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    let body = |name: &str, net: &str, ps: Option<bool>| {
        let mut nic = json!({"network": net});
        if let Some(ps) = ps {
            nic["port_security"] = json!(ps);
        }
        let mut b = vm(name, json!([nic]));
        b["project"] = json!(pa);
        b
    };

    // An editor attaches NICs, checked as usual, but can't lift the checks.
    let (s, v) = call("POST", "/vms".into(), body("e1", "pnet", None), et.clone()).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(vm_of(&v)["nics"][0]["port_security"], json!(true), "{v}");
    let e1 = vm_id(&v);
    let (s, v) = call(
        "POST",
        "/vms".into(),
        body("e2", "pnet", Some(false)),
        et.clone(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(v.to_string().contains("setPortSecurity"), "{v}");

    // The owner, on the project's own network.
    let (s, v) = call(
        "POST",
        "/vms".into(),
        body("o1", "pnet", Some(false)),
        ot.clone(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(vm_of(&v)["nics"][0]["port_security"], json!(false), "{v}");
    let o1 = vm_id(&v);

    // A host network takes host.network too.
    let (s, v) = call(
        "POST",
        "/vms".into(),
        body("o2", "lab", Some(false)),
        ot.clone(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(v.to_string().contains("setHostPortSecurity"), "{v}");
    link("role.net-admin", &owner, Ent::Cluster);
    let (s, v) = call(
        "POST",
        "/vms".into(),
        body("o2", "lab", Some(false)),
        ot.clone(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    // Edits: changing the value is asked for; keeping it isn't.
    let mac = |v: &Value| vm_of(v)["nics"][0]["mac"].as_str().unwrap().to_string();
    let (_, cur) = request(&h.app, "GET", &format!("/vms/{e1}"), None).await;
    let e1_mac = cur["vm"]["nics"][0]["mac"].as_str().unwrap().to_string();
    let patch = |ps: bool, m: &str| json!({"change": {"networks": [{"network": "pnet", "mac": m, "port_security": ps}]}});
    let (s, v) = call(
        "PATCH",
        format!("/vms/{e1}"),
        patch(false, &e1_mac),
        et.clone(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = call(
        "PATCH",
        format!("/vms/{e1}"),
        patch(true, &e1_mac),
        et.clone(),
    )
    .await;
    assert!(s.is_success(), "unchanged: {v}");
    let (_, cur) = request(&h.app, "GET", &format!("/vms/{o1}"), None).await;
    let o1_mac = mac(&cur);
    let (s, v) = call(
        "PATCH",
        format!("/vms/{o1}"),
        patch(true, &o1_mac),
        et.clone(),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "putting the checks back is a change too: {v}"
    );
    let (s, v) = call(
        "PATCH",
        format!("/vms/{o1}"),
        patch(false, &o1_mac),
        et.clone(),
    )
    .await;
    assert!(s.is_success(), "unchanged: {v}");

    // Attaching one more NIC without checks: the same.
    let (s, v) = call(
        "POST",
        format!("/vms/{e1}/networks"),
        json!({"network": "pnet", "port_security": false}),
        et.clone(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = call(
        "POST",
        format!("/vms/{e1}/networks"),
        json!({"network": "pnet", "port_security": false}),
        ot.clone(),
    )
    .await;
    assert!(s.is_success(), "{v}");
    assert_eq!(vm_of(&v)["nics"][1]["port_security"], json!(false), "{v}");
}

/// spec/09-networking.md decision 20: a NIC's `allowed_addresses` fit its
/// network (a NAT network's subnet, IPv4 only), no two VMs' lists overlap
/// on one network, and the VM shows them; refused with `422`.
#[tokio::test(flavor = "multi_thread")]
async fn allowed_addresses_fit_the_network_and_dont_overlap() {
    let h = harness(true);
    for (name, mode) in [
        ("lab", "NETWORK_MODE_NAT"),
        ("iso", "NETWORK_MODE_ISOLATED"),
    ] {
        let (status, body) = request(
            &h.app,
            "POST",
            "/networks",
            Some(json!({"name": name, "mode": mode, "bridge": format!("gxbr-{name}")})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let nic = |net: &str, list: &[&str]| json!([{"network": net, "allowed_addresses": list}]);
    let (s, v) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm("v1", nic("lab", &["10.88.0.100"]))),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(
        vm_of(&v)["nics"][0]["allowed_addresses"],
        json!(["10.88.0.100"]),
        "{v}"
    );
    let v1 = vm_id(&v);

    for (list, why) in [
        (&["10.88.0.96/28"][..], "overlaps"),
        (&["10.99.0.1"][..], "outside"),
        (&["fd00::1"][..], "IPv4 only"),
        (&["10.88.0.7/24"][..], "host bits"),
    ] {
        let (s, v) = request(&h.app, "POST", "/vms", Some(vm("v2", nic("lab", list)))).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{list:?}: {v}");
        assert!(v.to_string().contains(why), "{why}: {v}");
    }
    // Another network is another space.
    let (s, v) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm("v2", nic("iso", &["10.88.0.96/28", "fd00::/64"]))),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, v) = request(
        &h.app,
        "POST",
        "/vms",
        Some(vm("v3", nic("iso", &["fd00::9"]))),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");

    // Edited with the VM's networks: no other permission (decision 20).
    let (s, v) = request(
        &h.app,
        "PATCH",
        &format!("/vms/{v1}"),
        Some(json!({"change": {"networks": [{"network": "lab", "allowed_addresses": ["10.88.0.96/28"]}]}})),
    )
    .await;
    assert!(s.is_success(), "{s} {v}");
    assert_eq!(
        vm_of(&v)["nics"][0]["allowed_addresses"],
        json!(["10.88.0.96/28"]),
        "{v}"
    );
}

/// spec/11-security.md decision 26: a caller who may not grant a host
/// network sees its grants cut to the projects it can see, and no bridge
/// or physical network; an operator sees it in full.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_sees_a_host_network_trimmed() {
    use glidex_control_plane::api::App;
    use glidex_control_plane::auth::{AuthService, store::TokenKind};
    use glidex_control_plane::authz::Ent;
    use glidex_control_plane::config::Config;

    let h = harness(true);
    let projects = h.manager.projects();
    let pa = projects.create("pa", String::new(), None).unwrap().id;
    let pb = projects.create("pb", String::new(), None).unwrap().id;
    let (status, body) = request(
        &h.app,
        "POST",
        "/networks",
        Some(json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "bridge": "gxbr-lab", "grants": [pa, pb]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let lab = body["network"]["id"].as_str().unwrap().to_string();

    let dir = TempDir::new().unwrap();
    let mut cfg = Config::default();
    cfg.authz.policy_files_dir = dir.path().join("policies");
    let auth = AuthService::new(h.manager.database(), cfg).unwrap();
    let app = Arc::new(App {
        manager: h.manager.clone(),
        auth,
    });
    let router = glidex_control_plane::api::router(app.clone());
    let owner = app
        .auth
        .store
        .user_for_identity("pam", "owner", "owner", None, true)
        .unwrap()
        .unwrap()
        .id;
    let token = app
        .auth
        .create_token(
            "t",
            TokenKind::Personal {
                owner: owner.clone(),
            },
            &owner,
            None,
            None,
            None,
        )
        .unwrap()
        .0;
    app.auth
        .add_link(
            "role.owner",
            Ent::User(owner.clone()),
            Ent::Project(pa.clone()),
            "test",
        )
        .unwrap();
    let get = |path: String| {
        let router = router.clone();
        let token = token.clone();
        async move {
            let req = Request::builder()
                .uri(path)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    let trimmed = |n: &Value| {
        assert_eq!(n["grants"], json!([pa]), "{n}");
        assert_eq!(n["bridge"].as_str().unwrap_or(""), "", "{n}");
        assert!(n["physnet"].is_null(), "{n}");
    };

    let (status, body) = get(format!("/networks/{lab}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    trimmed(&body["network"]);
    let (status, body) = get("/networks".into()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = body["networks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == json!(lab))
        .unwrap_or_else(|| panic!("{body}"));
    trimmed(listed);

    // The operator sees every grant and the bridge.
    let (status, body) = request(&h.app, "GET", &format!("/networks/{lab}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut grants: Vec<String> =
        serde_json::from_value(body["network"]["grants"].clone()).unwrap();
    grants.sort();
    let mut want = vec![pa.clone(), pb.clone()];
    want.sort();
    assert_eq!(grants, want);
    assert_eq!(body["network"]["bridge"], json!("gxbr-lab"), "{body}");
}

/// spec/11-security.md decision 25: the list marks the networks the asking
/// project may use (`?project=`, else the default project) and
/// `?usable=true` keeps only those; every readable network is still listed.
#[tokio::test(flavor = "multi_thread")]
async fn the_list_marks_what_a_project_may_use() {
    let h = harness(true);
    let projects = h.manager.projects();
    let pa = projects.create("pa", String::new(), None).unwrap().id;
    let pb = projects.create("pb", String::new(), None).unwrap().id;
    let mut ids = std::collections::HashMap::new();
    for (name, body) in [
        (
            "lab",
            json!({"name": "lab", "mode": "NETWORK_MODE_NAT", "grants": [pa]}),
        ),
        (
            "all",
            json!({"name": "all", "mode": "NETWORK_MODE_NAT", "all_projects": true}),
        ),
    ] {
        let (status, n) = request(&h.app, "POST", "/networks", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{n}");
        ids.insert(name, n["network"]["id"].as_str().unwrap().to_string());
    }
    let (status, n) = request(
        &h.app,
        "POST",
        &format!("/projects/{pb}/networks"),
        Some(json!({"name": "pnet", "mode": "NETWORK_MODE_ISOLATED"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{n}");
    ids.insert("pnet", n["network"]["id"].as_str().unwrap().to_string());

    let marks = |body: &Value| -> Vec<(String, Option<bool>)> {
        let mut v: Vec<_> = body["networks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| {
                let name = ids
                    .iter()
                    .find(|(_, id)| n["id"] == json!(id))
                    .map(|(k, _)| k.to_string())
                    .unwrap_or_else(|| panic!("{n}"));
                (name, n["usable"].as_bool())
            })
            .collect();
        v.sort();
        v
    };
    let m = |v: &[(&str, bool)]| -> Vec<(String, Option<bool>)> {
        v.iter().map(|(n, u)| (n.to_string(), Some(*u))).collect()
    };

    let (status, body) = request(&h.app, "GET", &format!("/networks?project={pa}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        marks(&body),
        m(&[("all", true), ("lab", true), ("pnet", false)])
    );
    let (status, body) = request(&h.app, "GET", "/networks?project=pb", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        marks(&body),
        m(&[("all", true), ("lab", false), ("pnet", true)])
    );
    let (status, body) = request(
        &h.app,
        "GET",
        &format!("/networks?project={pa}&usable=true"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(marks(&body), m(&[("all", true), ("lab", true)]));
    // No project named: the default project asks.
    let (status, body) = request(&h.app, "GET", "/networks", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        marks(&body),
        m(&[("all", true), ("lab", false), ("pnet", false)])
    );
    let (status, body) = request(&h.app, "GET", "/networks?project=nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}
