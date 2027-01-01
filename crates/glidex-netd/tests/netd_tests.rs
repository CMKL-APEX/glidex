//! glidex-netd tests without root or OVS: handlers against a recording
//! executor, and the real socket layer in a temp directory.

use glidex_netd::auth::{Peer, Policy};
use glidex_netd::client::{Client, ClientError};
use glidex_netd::proto::*;
use glidex_netd::server::{self, Access, Config, Netd};
use glidex_netd::supervisor::FakeSupervisor;
use glidex_ovs::bridge::{BridgeSpec, Datapath};
use glidex_ovs::host::HostCapabilities;
use glidex_ovs::names;
use glidex_ovs::nat::NatSpec;
use glidex_ovs::vm_port::{PortBackend, VmPortKind, VmPortSpec};
use glidex_ovs::{Output, RecordingExec};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

const VM: &str = "1a2b3c4d-5e6f-4a1b-9c2d-0123456789ab";
const OWNED_BRIDGE: &str = r#"{"data":[["gxbr-nat","system",["map",[["glidex-owner","glidex"],["glidex-role","bridge"]]],["set",[]]]],"headings":["name","datapath_type","external_ids","ports"]}"#;
const OWNED_IF: &str = r#"{"data":[["gx1a2b3c4d-0",["map",[["glidex-owner","glidex"],["glidex-role","vm"]]],""]],"headings":["name","external_ids","type"]}"#;

fn exec() -> Arc<RecordingExec> {
    let exec = Arc::new(RecordingExec::new());
    exec.on(
        "ovs-vsctl --version",
        Output::ok("ovs-vsctl (Open vSwitch) 3.7.1\n"),
    );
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
    // A VM port's OpenFlow number, for its metadata rule.
    exec.on("ovs-vsctl get Interface", Output::ok("5\n"));
    exec.on(
        "ip -4 -j route show",
        Output::ok(r#"[{"dst":"default","dev":"eth0"}]"#),
    );
    exec.file("/proc/sys/net/ipv4/ip_forward", "1\n");
    exec
}

fn netd(exec: Arc<RecordingExec>, dir: &TempDir) -> (Netd, Arc<FakeSupervisor>) {
    netd_with_policy(exec, dir, test_policy(&["*"]))
}

fn netd_with_policy(
    exec: Arc<RecordingExec>,
    dir: &TempDir,
    policy: Policy,
) -> (Netd, Arc<FakeSupervisor>) {
    let sup = Arc::new(FakeSupervisor::default());
    let config = Config {
        run_dir: dir.path().join("run"),
        state_path: dir.path().join("netd.db"),
        policy,
        ..Config::default()
    };
    (Netd::new(exec, sup.clone(), config).unwrap(), sup)
}

/// A policy granting `patterns` to the test user's primary group (the
/// socket tests connect as that user, not as a `glidex` member).
fn test_policy(patterns: &[&str]) -> Policy {
    let group = nix::unistd::Group::from_gid(nix::unistd::getgid())
        .unwrap()
        .unwrap()
        .name;
    [(group, patterns.iter().map(|p| p.to_string()).collect())]
        .into_iter()
        .collect()
}

fn peer() -> Peer {
    Peer {
        uid: 1000,
        gid: 1000,
        pid: 1,
    }
}

fn port_spec() -> VmPortSpec {
    VmPortSpec {
        bridge: "gxbr-nat".into(),
        vm_id: VM.into(),
        nic_index: 0,
        kind: VmPortKind::Tap,
        mac: names::mac_address(VM, 0).unwrap(),
        vlan: None,
        mtu: None,
        queue_pairs: 1,
        ovn_lport: None,
        port_security: true,
        allowed_addresses: vec![],
        backend: PortBackend::Host,
        down: None,
    }
}

fn setup_nat(netd: &Netd) {
    netd.handle(
        Op::EnsureBridge(BridgeSpec {
            name: "gxbr-nat".into(),
            datapath: Datapath::System,
            mtu: None,
            adopt: false,
            isolated: false,
        }),
        &peer(),
    )
    .unwrap();
    netd.handle(
        Op::EnsureNat(NatSpec {
            bridge: "gxbr-nat".into(),
            subnet: None,
            dns: true,
            host_api_ports: vec![],
        }),
        &peer(),
    )
    .unwrap();
}

#[test]
fn nat_network_lifecycle() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, sup) = netd(exec.clone(), &dir);
    setup_nat(&netd);

    let calls = exec.calls();
    assert!(
        calls.contains(&"ip addr replace 10.88.0.1/24 dev gxbr-nat".to_string()),
        "{calls:#?}"
    );
    assert!(calls.iter().any(|c| {
        c.starts_with("nft -f - <<< table inet glidex\ndelete table inet glidex")
            && c.contains("masquerade")
    }));
    assert!(sup.running("gxbr-nat"));

    let nats: Vec<NatInfo> =
        serde_json::from_value(netd.handle(Op::ListNat, &peer()).unwrap()).unwrap();
    assert_eq!(nats.len(), 1);
    assert_eq!(nats[0].state.subnet.to_string(), "10.88.0.0/24");
    assert!(nats[0].dnsmasq_running);
}

#[test]
fn nat_passes_dockers_forward_drop() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    exec.on("iptables -w -S DOCKER-USER", Output::ok("-N DOCKER-USER\n"));
    exec.on(
        "iptables -w -C DOCKER-USER -j GLIDEX-FORWARD",
        Output::failed(1, "Bad rule"),
    );
    let (netd, _sup) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    let calls = exec.calls();
    for c in [
        "iptables -w -A GLIDEX-FORWARD -i gxbr-nat -s 10.88.0.0/24 -j ACCEPT",
        "iptables -w -I DOCKER-USER 1 -j GLIDEX-FORWARD",
    ] {
        assert!(calls.iter().any(|x| x == c), "missing {c}: {calls:#?}");
    }

    // Deleting the last NAT network takes glidex's chain out again.
    netd.handle(
        Op::DeleteNat {
            bridge: "gxbr-nat".into(),
        },
        &peer(),
    )
    .unwrap();
    let calls = exec.calls();
    for c in [
        "iptables -w -D DOCKER-USER -j GLIDEX-FORWARD",
        "iptables -w -X GLIDEX-FORWARD",
    ] {
        assert!(calls.iter().any(|x| x == c), "missing {c}: {calls:#?}");
    }
}

#[test]
fn nat_passes_ufws_input_drop() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    exec.on("iptables -w -S INPUT", Output::ok("-P INPUT DROP\n"));
    exec.on(
        "iptables -w -C INPUT -j GLIDEX-INPUT",
        Output::failed(1, "Bad rule"),
    );
    let (netd, _sup) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    let calls = exec.calls();
    for c in [
        "iptables -w -A GLIDEX-INPUT -i gxbr-nat -p udp --dport 67 -j ACCEPT",
        "iptables -w -I INPUT 1 -j GLIDEX-INPUT",
    ] {
        assert!(calls.iter().any(|x| x == c), "missing {c}: {calls:#?}");
    }

    // Deleting the last NAT network takes the chain and its jump out again.
    netd.handle(
        Op::DeleteNat {
            bridge: "gxbr-nat".into(),
        },
        &peer(),
    )
    .unwrap();
    let calls = exec.calls();
    for c in [
        "iptables -w -D INPUT -j GLIDEX-INPUT",
        "iptables -w -X GLIDEX-INPUT",
    ] {
        assert!(calls.iter().any(|x| x == c), "missing {c}: {calls:#?}");
    }
}

use glidex_netd::supervisor::Supervisor;

#[test]
fn attach_reserves_address_and_detach_keeps_it() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, sup) = netd(exec.clone(), &dir);
    setup_nat(&netd);

    let res: AttachResult =
        serde_json::from_value(netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap())
            .unwrap();
    assert_eq!(res.port, "gx1a2b3c4d-0");
    assert_eq!(res.ipv4.unwrap().to_string(), "10.88.0.2");
    assert!(
        exec.calls()
            .iter()
            .any(|c| c == "ip tuntap add dev gx1a2b3c4d-0 mode tap user 1000"),
        "tap owned by the peer uid"
    );
    let hosts = exec
        .writes()
        .into_iter()
        .rfind(|(p, _)| p.ends_with("gxbr-nat.hosts"))
        .unwrap();
    assert_eq!(
        String::from_utf8(hosts.1).unwrap(),
        format!("{},10.88.0.2\n", port_spec().mac)
    );
    assert!(
        sup.events
            .lock()
            .unwrap()
            .contains(&"reload gxbr-nat".to_string())
    );

    // Detach (VM stop) keeps the reservation; the next start gets the same IP.
    netd.handle(
        Op::DetachVmPort {
            vm_id: VM.into(),
            nic_index: 0,
        },
        &peer(),
    )
    .unwrap();
    let ports: Vec<VmPortRecord> =
        serde_json::from_value(netd.handle(Op::ListVmPorts, &peer()).unwrap()).unwrap();
    assert!(ports.is_empty());
    let again: AttachResult =
        serde_json::from_value(netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap())
            .unwrap();
    assert_eq!(again.ipv4, res.ipv4);

    // Release (VM delete) detaches and frees the address.
    netd.handle(Op::ReleaseVm { vm_id: VM.into() }, &peer())
        .unwrap();
    let nats: Vec<NatInfo> =
        serde_json::from_value(netd.handle(Op::ListNat, &peer()).unwrap()).unwrap();
    assert!(nats[0].state.reservations.is_empty());
}

/// Metering counters (spec/13-metering.md D14): attaching adds the VM's
/// counters; releasing deletes only that VM's, never the table, and the
/// NAT table rebuilds never touch `inet glidex_meter`.
#[test]
fn nat_meter_counters_follow_reservations_incrementally() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _sup) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    let mac = port_spec().mac.replace(':', "");
    let meter_calls = |exec: &RecordingExec| -> Vec<String> {
        exec.calls()
            .into_iter()
            .filter(|c| c.starts_with("nft -f - <<< add table inet glidex_meter"))
            .collect()
    };
    assert_eq!(
        meter_calls(&exec).len(),
        1,
        "ensure_nat adds the network's counters"
    );
    netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap();
    let after_attach = meter_calls(&exec).pop().unwrap();
    assert!(
        after_attach.contains(&format!("add counter inet glidex_meter m_{mac}_out")),
        "{after_attach}"
    );
    assert!(!after_attach.contains("delete"), "{after_attach}");

    // The counters now exist; releasing the VM deletes only its own.
    let listed = format!(
        r#"{{"nftables":[{{"counter":{{"family":"inet","name":"br_gxbr_nat_in","table":"glidex_meter","handle":2,"packets":0,"bytes":0}}}},
            {{"counter":{{"family":"inet","name":"br_gxbr_nat_out","table":"glidex_meter","handle":3,"packets":0,"bytes":0}}}},
            {{"counter":{{"family":"inet","name":"m_{mac}_in","table":"glidex_meter","handle":4,"packets":0,"bytes":0}}}},
            {{"counter":{{"family":"inet","name":"m_{mac}_out","table":"glidex_meter","handle":5,"packets":0,"bytes":0}}}}]}}"#
    );
    exec.on(
        "nft -j list counters table inet glidex_meter",
        Output::ok(listed),
    );
    netd.handle(Op::ReleaseVm { vm_id: VM.into() }, &peer())
        .unwrap();
    let after_release = meter_calls(&exec).pop().unwrap();
    let deletes: Vec<&str> = after_release
        .lines()
        .filter(|l| l.starts_with("delete"))
        .collect();
    assert_eq!(
        deletes,
        vec![
            format!("delete counter inet glidex_meter m_{mac}_in"),
            format!("delete counter inet glidex_meter m_{mac}_out")
        ]
    );
    assert!(
        exec.calls()
            .iter()
            .all(|c| !c.contains("delete table inet glidex_meter"))
    );
    // nat_counters reports the network's counters, normalized.
    let counters: Vec<glidex_ovs::nat_meter::NatCounter> =
        serde_json::from_value(netd.handle(Op::NatCounters, &peer()).unwrap()).unwrap();
    assert_eq!(counters.len(), 2, "{counters:?}");
}

/// A deleted VM's dnsmasq lease outlives its reservation; the next VM must
/// not be reserved that address (dnsmasq wouldn't hand it out). Deleting
/// the network drops the lease file.
#[test]
fn reservations_skip_live_leases_and_delete_drops_them() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    exec.file(
        "/var/lib/glidex/dnsmasq/gxbr-nat.leases",
        "4000000000 02:89:53:f9:ac:2d 10.88.0.2 * ff:b5\n",
    );

    let res: AttachResult =
        serde_json::from_value(netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap())
            .unwrap();
    assert_eq!(res.ipv4.unwrap().to_string(), "10.88.0.3");

    netd.handle(Op::ReleaseVm { vm_id: VM.into() }, &peer())
        .unwrap();
    netd.handle(
        Op::DeleteNat {
            bridge: "gxbr-nat".into(),
        },
        &peer(),
    )
    .unwrap();
    assert!(
        exec.calls()
            .contains(&"rm /var/lib/glidex/dnsmasq/gxbr-nat.leases".to_string()),
        "{:#?}",
        exec.calls()
    );
}

#[test]
fn deletes_are_refused_while_in_use() {
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec(), &dir);
    setup_nat(&netd);
    netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap();

    let err = netd
        .handle(
            Op::DeleteNat {
                bridge: "gxbr-nat".into(),
            },
            &peer(),
        )
        .unwrap_err();
    assert_eq!(err.code(), "conflict");
    let err = netd
        .handle(
            Op::DeleteBridge {
                name: "gxbr-nat".into(),
            },
            &peer(),
        )
        .unwrap_err();
    assert_eq!(err.code(), "conflict");

    netd.handle(
        Op::DetachVmPort {
            vm_id: VM.into(),
            nic_index: 0,
        },
        &peer(),
    )
    .unwrap();
    netd.handle(
        Op::DeleteNat {
            bridge: "gxbr-nat".into(),
        },
        &peer(),
    )
    .unwrap();
    netd.handle(
        Op::DeleteBridge {
            name: "gxbr-nat".into(),
        },
        &peer(),
    )
    .unwrap();
}

fn other_peer() -> Peer {
    Peer {
        uid: 2000,
        gid: 2000,
        pid: 2,
    }
}

fn root_peer() -> Peer {
    Peer {
        uid: 0,
        gid: 0,
        pid: 3,
    }
}

fn port_count(netd: &Netd) -> usize {
    serde_json::from_value::<Vec<VmPortRecord>>(netd.handle(Op::ListVmPorts, &peer()).unwrap())
        .unwrap()
        .len()
}

#[test]
fn only_the_owner_detaches_and_releases() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap();
    exec.clear_calls();

    let err = netd
        .handle(
            Op::DetachVmPort {
                vm_id: VM.into(),
                nic_index: 0,
            },
            &other_peer(),
        )
        .unwrap_err();
    assert_eq!(err.code(), "not_owned");
    assert!(err.to_string().contains("uid 1000"), "{err}");
    let err = netd
        .handle(Op::ReleaseVm { vm_id: VM.into() }, &other_peer())
        .unwrap_err();
    assert_eq!(err.code(), "not_owned");
    assert!(
        !exec.calls().iter().any(|c| c.contains("del-port")),
        "nothing detached: {:#?}",
        exec.calls()
    );
    assert_eq!(port_count(&netd), 1);
    let nats: Vec<NatInfo> =
        serde_json::from_value(netd.handle(Op::ListNat, &peer()).unwrap()).unwrap();
    assert_eq!(nats[0].state.reservations.len(), 1, "reservation kept");

    // The owner may.
    netd.handle(
        Op::DetachVmPort {
            vm_id: VM.into(),
            nic_index: 0,
        },
        &peer(),
    )
    .unwrap();
    assert_eq!(port_count(&netd), 0);
    // Without a record there is no owner to check (detach is idempotent).
    netd.handle(
        Op::DetachVmPort {
            vm_id: VM.into(),
            nic_index: 0,
        },
        &other_peer(),
    )
    .unwrap();
}

#[test]
fn root_may_detach_and_release_any_port() {
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec(), &dir);
    setup_nat(&netd);
    netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap();
    netd.handle(
        Op::DetachVmPort {
            vm_id: VM.into(),
            nic_index: 0,
        },
        &root_peer(),
    )
    .unwrap();
    netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap();
    netd.handle(Op::ReleaseVm { vm_id: VM.into() }, &root_peer())
        .unwrap();
    assert_eq!(port_count(&netd), 0);
}

#[test]
fn release_is_all_or_nothing() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    // nic 0 attached by the peer, nic 1 by someone else.
    netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap();
    let nic1 = VmPortSpec {
        nic_index: 1,
        mac: names::mac_address(VM, 1).unwrap(),
        ..port_spec()
    };
    netd.handle(Op::AttachVmPort(nic1), &other_peer()).unwrap();
    exec.clear_calls();

    let err = netd
        .handle(Op::ReleaseVm { vm_id: VM.into() }, &peer())
        .unwrap_err();
    assert_eq!(err.code(), "not_owned");
    assert!(
        !exec.calls().iter().any(|c| c.contains("del-port")),
        "no partial release: {:#?}",
        exec.calls()
    );
    assert_eq!(port_count(&netd), 2);
}

#[test]
fn attach_requires_a_glidex_bridge() {
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec(), &dir);
    let err = netd
        .handle(Op::AttachVmPort(port_spec()), &peer())
        .unwrap_err();
    assert_eq!(err.code(), "not_found");
}

#[test]
fn sync_detaches_stopped_vms_and_reports_orphans() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap();
    exec.on(
        "ovs-vsctl --format=json --columns=name,external_ids list Interface",
        Output::ok(r#"{"data":[["gxdeadbeef-0",["map",[["glidex-owner","glidex"],["glidex-role","vm"],["glidex-vm-id","deadbeef-0000"],["glidex-nic","0"]]]]],"headings":["name","external_ids"]}"#),
    );

    let report: ReconcileReport = serde_json::from_value(
        netd.handle(Op::SyncVms { running: vec![] }, &peer())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(report.detached, vec!["gx1a2b3c4d-0"]);
    assert_eq!(
        report.orphans,
        vec!["gxdeadbeef-0"],
        "untracked ports are reported, not deleted"
    );
    assert!(
        !exec
            .calls()
            .iter()
            .any(|c| c.contains("del-port gxdeadbeef-0"))
    );
}

#[test]
fn state_survives_restart_and_is_reconciled() {
    let dir = TempDir::new().unwrap();
    {
        let (netd, _) = netd(exec(), &dir);
        setup_nat(&netd);
    }
    let exec = exec();
    let (netd, sup) = netd(exec.clone(), &dir);
    let report = netd.reconcile_startup();
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(report.repaired.contains(&"nat gxbr-nat".to_string()));
    assert!(
        exec.calls()
            .contains(&"ip addr replace 10.88.0.1/24 dev gxbr-nat".to_string())
    );
    assert!(sup.running("gxbr-nat"));
}

#[test]
fn probe_reports_host_status() {
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec(), &dir);
    let caps: HostCapabilities =
        serde_json::from_value(netd.handle(Op::Probe, &peer()).unwrap()).unwrap();
    assert!(caps.ovs_installed && caps.ovs_running);
}

// ---- socket layer ----------------------------------------------------------

fn primary_gid() -> u32 {
    nix::unistd::getgid().as_raw()
}

fn start(dir: &TempDir, access: Access, group_gid: Option<u32>) -> std::path::PathBuf {
    start_with_policy(dir, access, group_gid, test_policy(&["*"]))
}

fn start_with_policy(
    dir: &TempDir,
    access: Access,
    group_gid: Option<u32>,
    policy: Policy,
) -> std::path::PathBuf {
    let (netd, _) = netd_with_policy(exec(), dir, policy);
    let path = dir.path().join(format!("{:?}.sock", access));
    let listener = server::bind(
        &path,
        if access == Access::Status {
            0o666
        } else {
            0o660
        },
        group_gid,
    )
    .unwrap();
    let netd = Arc::new(netd);
    std::thread::spawn(move || server::serve(netd, listener, access, group_gid));
    path
}

#[test]
fn full_socket_serves_group_members() {
    let dir = TempDir::new().unwrap();
    let path = start(&dir, Access::Full, Some(primary_gid()));
    let mut client = Client::connect(&path).unwrap();
    assert_eq!(client.hello.protocol, PROTOCOL_VERSION);
    let bridges: Vec<BridgeRecord> = client
        .call(Op::ListBridges, Duration::from_secs(5))
        .unwrap();
    assert!(bridges.is_empty());
    let err = client
        .call_value(
            Op::DeleteNat {
                bridge: "Bad Name!".into(),
            },
            Duration::from_secs(5),
        )
        .map(|_| ());
    // Unknown NAT is a no-op; the connection keeps working after errors too.
    assert!(err.is_ok());

    let mode = std::fs::metadata(&path)
        .map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777)
        .unwrap();
    assert_eq!(mode, 0o660);
}

#[test]
fn full_socket_rejects_peers_outside_the_group() {
    if nix::unistd::getuid().is_root() {
        return; // root is always authorized
    }
    let dir = TempDir::new().unwrap();
    // gid 0 ("root" group): an ordinary user isn't a member.
    let path = start(&dir, Access::Full, Some(0));
    match Client::connect(&path) {
        Err(ClientError::Unavailable(_)) => {}
        Ok(_) => panic!("non-member was served"),
        Err(e) => panic!("unexpected error: {e}"),
    }
}

#[test]
fn status_socket_serves_only_status() {
    let dir = TempDir::new().unwrap();
    let path = start(&dir, Access::Status, None);
    let mut client = Client::connect(&path).unwrap();
    let caps: HostCapabilities = client.call(Op::Probe, Duration::from_secs(5)).unwrap();
    assert!(caps.ovs_installed);
    // Traffic counters are tenant data (spec/13-metering.md §5.4).
    for op in [
        Op::ListBridges,
        Op::ListVmPorts,
        Op::PortStats,
        Op::NatCounters,
        Op::SyncVms { running: vec![] },
    ] {
        match client.call_value(op, Duration::from_secs(5)) {
            Err(ClientError::Remote(body)) => assert_eq!(body.code, "permission_denied"),
            other => panic!("expected permission_denied, got {other:?}"),
        }
    }
}

#[test]
fn hello_must_come_first_and_garbage_is_rejected() {
    use std::io::{BufRead, BufReader, Write};
    let dir = TempDir::new().unwrap();
    let path = start(&dir, Access::Full, Some(primary_gid()));
    let mut stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();

    stream
        .write_all(b"{\"id\":1,\"op\":\"list_bridges\"}\n")
        .unwrap();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("first request must be hello"), "{line}");

    line.clear();
    stream.write_all(b"not json\n").unwrap();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("protocol_error"), "{line}");

    line.clear();
    stream
        .write_all(b"{\"id\":2,\"op\":\"exec\",\"args\":{\"cmd\":\"sh\"}}\n")
        .unwrap();
    reader.read_line(&mut line).unwrap();
    assert!(
        line.contains("protocol_error"),
        "unknown ops don't parse: {line}"
    );
}

fn expect_denied(client: &mut Client, op: Op) {
    let name = op.name();
    match client.call_value(op, Duration::from_secs(5)) {
        Err(ClientError::Remote(body)) => {
            assert_eq!(body.code, "permission_denied", "{name}: {body:?}")
        }
        other => panic!("{name}: expected permission_denied, got {other:?}"),
    }
}

#[test]
fn policy_limits_ops_per_group() {
    if nix::unistd::getuid().is_root() {
        return; // root is exempt from the policy
    }
    let dir = TempDir::new().unwrap();
    let path = start_with_policy(
        &dir,
        Access::Full,
        Some(primary_gid()),
        test_policy(&["list_*", "delete_nat"]),
    );
    let mut client = Client::connect(&path).expect("hello is always allowed");
    let _: Vec<BridgeRecord> = client
        .call(Op::ListBridges, Duration::from_secs(5))
        .unwrap();
    let _: Vec<NatInfo> = client.call(Op::ListNat, Duration::from_secs(5)).unwrap();
    client
        .call_value(
            Op::DeleteNat {
                bridge: "gxbr-x".into(),
            },
            Duration::from_secs(5),
        )
        .unwrap();
    let _: HostCapabilities = client.call(Op::Probe, Duration::from_secs(5)).unwrap();
    expect_denied(
        &mut client,
        Op::DeleteBridge {
            name: "gxbr-x".into(),
        },
    );
    expect_denied(&mut client, Op::SyncVms { running: vec![] });
    expect_denied(&mut client, Op::ReleaseVm { vm_id: VM.into() });
    // The connection keeps working after a denial.
    let _: Vec<BridgeRecord> = client
        .call(Op::ListBridges, Duration::from_secs(5))
        .unwrap();
}

#[test]
fn policy_without_the_peers_groups_denies_everything_but_hello_and_probe() {
    if nix::unistd::getuid().is_root() {
        return;
    }
    let dir = TempDir::new().unwrap();
    // The default policy names glidex and glidex-admin; give the test a
    // policy whose only group surely isn't the user's.
    let policy: Policy = [(
        "no-such-group-glidex-test".to_string(),
        vec!["*".to_string()],
    )]
    .into_iter()
    .collect();
    let path = start_with_policy(&dir, Access::Full, Some(primary_gid()), policy);
    let mut client = Client::connect(&path).unwrap();
    let _: HostCapabilities = client.call(Op::Probe, Duration::from_secs(5)).unwrap();
    expect_denied(&mut client, Op::ListBridges);
    expect_denied(
        &mut client,
        Op::DetachVmPort {
            vm_id: VM.into(),
            nic_index: 0,
        },
    );
}

#[test]
fn admin_socket_serves_admin_group_members_under_the_policy() {
    let dir = TempDir::new().unwrap();
    let path = start_with_policy(
        &dir,
        Access::Admin,
        Some(primary_gid()),
        test_policy(&["list_*"]),
    );
    let mut client = Client::connect(&path).unwrap();
    let _: Vec<BridgeRecord> = client
        .call(Op::ListBridges, Duration::from_secs(5))
        .unwrap();
    if !nix::unistd::getuid().is_root() {
        expect_denied(&mut client, Op::SyncVms { running: vec![] });
    }
    let mode = std::fs::metadata(&path)
        .map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777)
        .unwrap();
    assert_eq!(mode, 0o660);
    assert_eq!(Access::Admin.socket_name(), "netd-admin.sock");
}

#[test]
fn admin_socket_rejects_peers_outside_the_admin_group() {
    if nix::unistd::getuid().is_root() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let path = start(&dir, Access::Admin, Some(0));
    assert!(matches!(
        Client::connect(&path),
        Err(ClientError::Unavailable(_))
    ));
    // No admin group on the host: nobody but root.
    let dir = TempDir::new().unwrap();
    let path = start(&dir, Access::Admin, None);
    assert!(matches!(
        Client::connect(&path),
        Err(ClientError::Unavailable(_))
    ));
}

#[test]
fn on_behalf_of_is_accepted_and_optional() {
    use std::io::{BufRead, BufReader, Write};
    let dir = TempDir::new().unwrap();
    let path = start(&dir, Access::Full, Some(primary_gid()));
    let mut client = Client::connect(&path).unwrap();
    let obo = OnBehalfOf {
        user: "alice".into(),
        project: Some("default".into()),
        request_id: Some("req-1".into()),
    };
    let _: ReconcileReport = client
        .call_as(
            Op::SyncVms { running: vec![] },
            Some(&obo),
            Duration::from_secs(5),
        )
        .unwrap();
    let _: Vec<BridgeRecord> = client
        .call_as(Op::ListBridges, None, Duration::from_secs(5))
        .unwrap();

    // A raw client that has never heard of on_behalf_of, and one that sends
    // only the user.
    let mut stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    for req in [
        r#"{"id":1,"op":"hello","args":{"protocol":1}}"#,
        r#"{"id":2,"op":"sync_vms","args":{"running":[]}}"#,
        r#"{"id":3,"op":"sync_vms","args":{"running":[]},"on_behalf_of":{"user":"bob"}}"#,
    ] {
        line.clear();
        stream.write_all(format!("{req}\n").as_bytes()).unwrap();
        reader.read_line(&mut line).unwrap();
        let resp: Response = serde_json::from_str(&line).unwrap();
        assert!(resp.error.is_none(), "{req}: {line}");
    }
}

// ---- uplinks (M6) ----------------------------------------------------------

use glidex_ovs::uplink::{UplinkKind, UplinkSpec};

const UP_BRIDGE: &str = r#"{"data":[["gxbr-up","system",["map",[["glidex-owner","glidex"],["glidex-role","bridge"]]],["set",[]]]],"headings":["name","datapath_type","external_ids","ports"]}"#;

fn uplink_exec(nic_addr: bool, gateway_ok: bool) -> Arc<RecordingExec> {
    let exec = exec();
    exec.on("ovs-vsctl --format=json --columns=name,datapath_type,external_ids,ports find Bridge name=gxbr-up", Output::ok(UP_BRIDGE));
    exec.on("ovs-vsctl --format=json --columns=name,external_ids find Interface name=gxup0", Output::ok(r#"{"data":[["gxup0",["map",[["glidex-owner","glidex"],["glidex-role","uplink"]]]]],"headings":["name","external_ids"]}"#));
    exec.on(
        "ovs-vsctl --format=json --columns=name,error,link_state find Interface",
        Output::ok(
            r#"{"data":[["gxup0",["set",[]],"up"]],"headings":["name","error","link_state"]}"#,
        ),
    );
    exec.file("/sys/class/net/gxup0", "");
    exec.file("/sys/class/net/gxup0/address", "52:54:00:12:34:56\n");
    let addr = if nic_addr {
        r#"{"family":"inet","local":"192.0.2.10","prefixlen":24,"scope":"global"}"#
    } else {
        ""
    };
    exec.on(
        "ip -j addr show dev gxup0",
        Output::ok(format!(r#"[{{"addr_info":[{addr}]}}]"#)),
    );
    exec.on(
        "ip -4 -j route show dev gxup0",
        Output::ok(r#"[{"dst":"default","gateway":"192.0.2.1","protocol":"static"}]"#),
    );
    let state = if gateway_ok {
        r#"["REACHABLE"],"lladdr":"aa:bb:cc:dd:ee:ff""#
    } else {
        r#"["FAILED"]"#
    };
    exec.on(
        "ip -j neigh show 192.0.2.1 dev gxbr-up",
        Output::ok(format!(r#"[{{"dst":"192.0.2.1","state":{state}}}]"#)),
    );
    exec
}

fn up_netd(exec: Arc<dyn glidex_ovs::Exec>, dir: &TempDir, commit_window: Duration) -> Netd {
    let config = Config {
        run_dir: dir.path().join("run"),
        state_path: dir.path().join("netd.db"),
        commit_window,
        gateway_check: Duration::from_millis(300),
        dcb_timing: Timing {
            settle: Duration::ZERO,
            every: Duration::ZERO,
            tries: 20,
            poll: Duration::ZERO,
        },
        ..Config::default()
    };
    let netd = Netd::new(exec, Arc::new(FakeSupervisor::default()), config).unwrap();
    netd.handle(
        Op::EnsureBridge(BridgeSpec {
            name: "gxbr-up".into(),
            datapath: Datapath::System,
            mtu: None,
            adopt: false,
            isolated: false,
        }),
        &peer(),
    )
    .unwrap();
    netd
}

fn kernel_uplink(migrate: bool) -> UplinkSpec {
    UplinkSpec {
        name: "gxup0".into(),
        bridge: "gxbr-up".into(),
        kind: UplinkKind::Kernel {
            ifname: "gxup0".into(),
        },
        migrate_ip: migrate,
        roce: None,
    }
}

fn ensure(
    netd: &Netd,
    spec: UplinkSpec,
    confirm: bool,
) -> Result<UplinkResult, glidex_ovs::OvsError> {
    netd.handle(
        Op::EnsureUplink(EnsureUplinkArgs {
            spec,
            confirm,
            accept_dhcp: false,
        }),
        &peer(),
    )
    .map(|v| serde_json::from_value(v).unwrap())
}

#[test]
fn free_nic_becomes_active_uplink() {
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(false, true);
    let netd = up_netd(exec.clone(), &dir, Duration::from_secs(60));
    let res = ensure(&netd, kernel_uplink(false), false).unwrap();
    assert_eq!(res.phase, UplinkPhase::Active);
    assert!(
        exec.calls()
            .iter()
            .any(|c| c.starts_with("ovs-vsctl --may-exist add-port gxbr-up gxup0"))
    );
    // Idempotent.
    assert_eq!(
        ensure(&netd, kernel_uplink(false), false).unwrap().phase,
        UplinkPhase::Active
    );
    // A bridge with uplinks can't be deleted.
    assert_eq!(
        netd.handle(
            Op::DeleteBridge {
                name: "gxbr-up".into()
            },
            &peer()
        )
        .unwrap_err()
        .code(),
        "conflict"
    );
}

#[test]
fn in_use_nic_needs_migrate_and_confirm() {
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(true, true);
    let netd = up_netd(exec.clone(), &dir, Duration::from_secs(60));
    for (migrate, confirm) in [(false, false), (true, false), (false, true)] {
        let err = ensure(&netd, kernel_uplink(migrate), confirm).unwrap_err();
        assert_eq!(
            err.code(),
            "host_interface_in_use",
            "migrate={migrate} confirm={confirm}"
        );
    }
    assert!(
        !exec
            .calls()
            .iter()
            .any(|c| c.contains("add-port gxbr-up gxup0")),
        "nothing changed"
    );
}

#[test]
fn migration_is_pending_until_committed_with_the_token() {
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(true, true);
    let netd = up_netd(exec.clone(), &dir, Duration::from_secs(60));
    let res = ensure(&netd, kernel_uplink(true), true).unwrap();
    assert_eq!(res.phase, UplinkPhase::PendingCommit);
    let token = res.record.pending.as_ref().unwrap().token.clone();
    assert_eq!(token.len(), 32);
    assert!(
        exec.calls()
            .contains(&"ip addr replace 192.0.2.10/24 dev gxbr-up".to_string())
    );

    let err = netd
        .handle(
            Op::CommitUplink {
                bridge: "gxbr-up".into(),
                name: "gxup0".into(),
                token: "wrong".into(),
            },
            &peer(),
        )
        .unwrap_err();
    assert_eq!(err.code(), "invalid_argument");
    let ok: UplinkResult = serde_json::from_value(
        netd.handle(
            Op::CommitUplink {
                bridge: "gxbr-up".into(),
                name: "gxup0".into(),
                token,
            },
            &peer(),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ok.phase, UplinkPhase::Active);
    assert!(
        netd.expire_pending().is_empty(),
        "committed uplinks never expire"
    );

    // Deleting gives the NIC its address back.
    exec.clear_calls();
    netd.handle(
        Op::DeleteUplink {
            bridge: "gxbr-up".into(),
            name: "gxup0".into(),
        },
        &peer(),
    )
    .unwrap();
    let calls = exec.calls();
    assert!(calls.contains(&"ovs-vsctl --if-exists del-port gxup0".to_string()));
    assert!(
        calls.contains(&"ip addr replace 192.0.2.10/24 dev gxup0".to_string()),
        "{calls:#?}"
    );
}

#[test]
fn uncommitted_migration_rolls_back_at_the_deadline() {
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(true, true);
    let netd = up_netd(exec.clone(), &dir, Duration::from_secs(0));
    ensure(&netd, kernel_uplink(true), true).unwrap();
    exec.clear_calls();
    assert_eq!(netd.expire_pending(), vec!["gxup0"]);
    let calls = exec.calls();
    assert!(calls.contains(&"ovs-vsctl --if-exists del-port gxup0".to_string()));
    assert!(calls.contains(&"ip addr replace 192.0.2.10/24 dev gxup0".to_string()));
    let uplinks: Vec<UplinkResult> =
        serde_json::from_value(netd.handle(Op::ListUplinks, &peer()).unwrap()).unwrap();
    assert!(uplinks.is_empty());
}

#[test]
fn unreachable_gateway_rolls_back_immediately() {
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(true, false);
    let netd = up_netd(exec.clone(), &dir, Duration::from_secs(60));
    let err = ensure(&netd, kernel_uplink(true), true).unwrap_err();
    assert_eq!(err.code(), "migration_rolled_back");
    let calls = exec.calls();
    assert!(
        calls.contains(&"ip addr replace 192.0.2.10/24 dev gxup0".to_string()),
        "address restored"
    );
    assert!(calls.contains(&"ovs-vsctl --if-exists del-port gxup0".to_string()));
}

// ---- RoCE on uplinks (M11, spec §8.7) ---------------------------------------

use glidex_ovs::dcb::{DcbSpec, FakeMlx5, Timing, Trust};
use glidex_ovs::roce::{RocePeer, RoceSpec, RoceState};

const ROCE_ADDR: &str = r#"{"family":"inet","local":"192.0.2.50","prefixlen":32,"scope":"global","noprefixroute":true,"protocol":"0x4d"}"#;

fn roce_uplink() -> UplinkSpec {
    UplinkSpec {
        roce: Some(RoceSpec {
            address: "192.0.2.50".parse().unwrap(),
            subnet: "192.0.2.0/24".parse().unwrap(),
            adopt: false,
            dcb: None,
        }),
        ..kernel_uplink(false)
    }
}

/// The host as `ip` shows it: `gxup0`'s addresses, and the RoCE peers there.
fn roce_host(exec: &RecordingExec, addrs: &str, peers: &[(&str, &str)]) {
    exec.set(
        "ip -j addr show",
        Output::ok(format!(
            r#"[{{"ifname":"gxup0","addr_info":[{addrs}]}},{{"ifname":"gxbr-up","addr_info":[{{"family":"inet","local":"192.0.2.10","prefixlen":24,"scope":"global"}}]}}]"#
        )),
    );
    let list = |f: &dyn Fn(&(&str, &str)) -> String| {
        format!("[{}]", peers.iter().map(f).collect::<Vec<_>>().join(","))
    };
    exec.set(
        "ip -4 -j route show table main",
        Output::ok(list(&|(ip, _)| {
            format!(r#"{{"dst":"{ip}","dev":"gxup0","protocol":"glidex","prefsrc":"192.0.2.50"}}"#)
        })),
    );
    exec.set(
        "ip -4 -j neigh show dev gxup0",
        Output::ok(list(&|(ip, mac)| {
            format!(
                r#"{{"dst":"{ip}","lladdr":"{mac}","state":["PERMANENT"],"protocol":"glidex"}}"#
            )
        })),
    );
}

fn roce_peer(node: &str, address: &str, mac: &str) -> RocePeer {
    RocePeer {
        node: node.into(),
        address: address.parse().unwrap(),
        mac: mac.into(),
    }
}

fn set_peers(netd: &Netd, peers: Vec<RocePeer>) -> Result<UplinkResult, glidex_ovs::OvsError> {
    netd.handle(
        Op::EnsureRocePeers(EnsureRocePeersArgs {
            bridge: "gxbr-up".into(),
            uplink: "gxup0".into(),
            peers,
        }),
        &peer(),
    )
    .map(|v| serde_json::from_value(v).unwrap())
}

/// The commands that change addresses, routes and neighbour entries.
fn roce_changes(exec: &RecordingExec) -> Vec<String> {
    exec.calls()
        .into_iter()
        .filter(|c| c.starts_with("ip ") && (c.contains(" replace ") || c.contains(" del ")))
        .collect()
}

const ADD_ADDR: &str = "ip addr replace 192.0.2.50/32 dev gxup0 noprefixroute proto 77";
const ADD_ROUTE: &str = "ip -4 route replace 192.0.2.51/32 dev gxup0 src 192.0.2.50 proto 77";
const ADD_NEIGH: &str =
    "ip -4 neigh replace 192.0.2.51 lladdr 02:00:00:00:00:51 dev gxup0 nud permanent proto 77";

#[test]
fn roce_on_an_uplink_that_is_there() {
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(false, true);
    roce_host(&exec, "", &[]);
    let netd = up_netd(exec.clone(), &dir, Duration::from_secs(60));
    ensure(&netd, kernel_uplink(false), false).unwrap();
    let peers = vec![roce_peer("node-b", "192.0.2.51", "02:00:00:00:00:51")];
    // Without `roce` there is nothing to have peers.
    assert_eq!(
        set_peers(&netd, peers.clone()).unwrap_err().code(),
        "conflict"
    );

    // Set without adding the port again.
    exec.clear_calls();
    let res = ensure(&netd, roce_uplink(), false).unwrap();
    assert_eq!(roce_changes(&exec), [ADD_ADDR]);
    assert!(!exec.calls().iter().any(|c| c.contains("add-port")));
    assert_eq!(res.record.spec, roce_uplink());

    // The peers, as the control plane lists them.
    roce_host(&exec, ROCE_ADDR, &[]);
    exec.clear_calls();
    set_peers(&netd, peers.clone()).unwrap();
    assert_eq!(roce_changes(&exec), [ADD_ROUTE, ADD_NEIGH]);
    roce_host(&exec, ROCE_ADDR, &[("192.0.2.51", "02:00:00:00:00:51")]);
    exec.clear_calls();
    let res = set_peers(&netd, peers).unwrap();
    assert_eq!(roce_changes(&exec), Vec::<String>::new(), "idempotent");
    assert_eq!(res.roce.unwrap().peers[0].state, RoceState::Ok);
    // Link events on it, or on a port of it, ask for a pass; others don't.
    assert!(netd.is_roce_link_event("7: gxup0: <BROADCAST,MULTICAST> mtu 9000 state DOWN"));
    assert!(netd.is_roce_link_event("5: bond0: <UP> mtu 9000 master gxup0 state UP"));
    assert!(!netd.is_roce_link_event("9: gxup01: <UP> mtu 1500 state UP"));
    // The §8.6 pass and a RoCE pass leave it all alone.
    netd.source_routes_pass();
    assert_eq!(netd.roce_pass().done, Vec::<String>::new());
    assert_eq!(roce_changes(&exec), Vec::<String>::new());

    // A peer that left.
    set_peers(&netd, vec![]).unwrap();
    assert_eq!(
        roce_changes(&exec),
        [
            "ip -4 neigh del 192.0.2.51 dev gxup0",
            "ip -4 route del 192.0.2.51/32 dev gxup0 proto 77",
        ]
    );

    // Cleared: the address goes, the uplink stays.
    roce_host(&exec, ROCE_ADDR, &[]);
    exec.clear_calls();
    let res = ensure(&netd, kernel_uplink(false), false).unwrap();
    assert_eq!(roce_changes(&exec), ["ip addr del 192.0.2.50/32 dev gxup0"]);
    assert!(res.roce.is_none());
    assert!(!exec.calls().iter().any(|c| c.contains("del-port")));
}

#[test]
fn roce_comes_back_at_start_and_goes_with_the_uplink() {
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(false, true);
    roce_host(&exec, "", &[]);
    let netd = up_netd(exec.clone(), &dir, Duration::from_secs(60));
    // With a new uplink, in one request.
    ensure(&netd, roce_uplink(), false).unwrap();
    set_peers(
        &netd,
        vec![roce_peer("node-b", "192.0.2.51", "02:00:00:00:00:51")],
    )
    .unwrap();
    drop(netd);

    // A reboot: nothing on the host, no control plane yet.
    exec.clear_calls();
    let netd = up_netd(exec.clone(), &dir, Duration::from_secs(60));
    let report = netd.reconcile_startup();
    assert_eq!(report.errors, Vec::<String>::new());
    assert_eq!(roce_changes(&exec), [ADD_ADDR, ADD_ROUTE, ADD_NEIGH]);
    assert!(report.repaired.contains(&format!("RoCE: {ADD_ADDR}")));

    // A pass puts back what went missing, and only that.
    roce_host(&exec, ROCE_ADDR, &[("192.0.2.51", "02:00:00:00:00:51")]);
    exec.set("ip -4 -j neigh show dev gxup0", Output::ok("[]"));
    assert_eq!(netd.roce_pass().done, [ADD_NEIGH]);

    // An address that can't be deleted yet doesn't keep the uplink, and the
    // next pass tries again.
    roce_host(&exec, ROCE_ADDR, &[("192.0.2.51", "02:00:00:00:00:51")]);
    exec.set(
        "ip addr del 192.0.2.50/32",
        Output {
            status: 2,
            ..Default::default()
        },
    );
    netd.handle(
        Op::DeleteUplink {
            bridge: "gxbr-up".into(),
            name: "gxup0".into(),
        },
        &peer(),
    )
    .unwrap();
    roce_host(&exec, ROCE_ADDR, &[]);
    exec.set("ip addr del 192.0.2.50/32", Output::ok(""));
    assert_eq!(
        netd.roce_pass().done,
        ["ip addr del 192.0.2.50/32 dev gxup0"]
    );
    assert_eq!(netd.roce_pass().done, Vec::<String>::new());
}

#[test]
fn roce_settings_that_cannot_work_are_refused() {
    let dir = TempDir::new().unwrap();
    // The NIC's own address, about to move to the bridge.
    let exec = uplink_exec(true, true);
    let netd = up_netd(exec.clone(), &dir, Duration::from_secs(60));
    let mut own = roce_uplink();
    own.migrate_ip = true;
    own.roce.as_mut().unwrap().address = "192.0.2.10".parse().unwrap();
    assert_eq!(ensure(&netd, own, true).unwrap_err().code(), "conflict");
    assert!(
        !exec
            .calls()
            .iter()
            .any(|c| c.contains("add-port gxbr-up gxup0")),
        "nothing changed"
    );
    // A NIC that leaves the kernel.
    let mut dpdk = roce_uplink();
    dpdk.kind = UplinkKind::Dpdk {
        pci: "0000:41:00.0".into(),
        n_rxq: 1,
    };
    assert_eq!(
        ensure(&netd, dpdk, false).unwrap_err().code(),
        "unsupported"
    );

    // An address the host has elsewhere: refused, and the uplink as it was.
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(false, true);
    roce_host(&exec, "", &[]);
    let netd = up_netd(exec.clone(), &dir, Duration::from_secs(60));
    ensure(&netd, kernel_uplink(false), false).unwrap();
    let mut taken = roce_uplink();
    taken.roce.as_mut().unwrap().address = "192.0.2.10".parse().unwrap();
    assert_eq!(ensure(&netd, taken, false).unwrap_err().code(), "conflict");
    let ups: Vec<UplinkResult> =
        serde_json::from_value(netd.handle(Op::ListUplinks, &peer()).unwrap()).unwrap();
    assert_eq!(ups[0].record.spec, kernel_uplink(false));
    // Anything but `roce` still needs the uplink added again.
    let mut other = roce_uplink();
    other.migrate_ip = true;
    assert_eq!(ensure(&netd, other, false).unwrap_err().code(), "conflict");

    // Peers outside the subnet.
    ensure(&netd, roce_uplink(), false).unwrap();
    let far = roce_peer("node-b", "198.51.100.1", "02:00:00:00:00:51");
    assert_eq!(
        set_peers(&netd, vec![far]).unwrap_err().code(),
        "invalid_argument"
    );
}

#[test]
fn list_uplinks_reports_the_roce_side() {
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(false, true);
    exec.file("/sys/class/net/gxup0/mtu", "9000\n");
    roce_host(&exec, ROCE_ADDR, &[("192.0.2.51", "02:00:00:00:00:51")]);
    // One RDMA port with GIDs on the uplink's interface: v1, then v2.
    let sys = dir.path().join("sys");
    let write = |rel: &str, text: &str| {
        let p = sys.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    let pci = "devices/0000:e1:00.0";
    write(&format!("{pci}/class"), "0x020000\n");
    write("class/net/nic0/type", "1\n");
    write("class/infiniband/mlx5_0/ports/1/link_layer", "Ethernet\n");
    for of in ["class/net/nic0/device", "class/infiniband/mlx5_0/device"] {
        std::os::unix::fs::symlink(sys.join(pci), sys.join(of)).unwrap();
    }
    let gid = |i: u32, kind: &str| {
        let port = "class/infiniband/mlx5_0/ports/1";
        write(
            &format!("{port}/gids/{i}"),
            "0000:0000:0000:0000:0000:ffff:c000:0232\n",
        );
        write(&format!("{port}/gid_attrs/types/{i}"), kind);
        write(&format!("{port}/gid_attrs/ndevs/{i}"), "gxup0\n");
    };
    gid(2, "IB/RoCE v1\n");
    let config = Config {
        run_dir: dir.path().join("run"),
        state_path: dir.path().join("netd.db"),
        sys: sys.clone(),
        ..Config::default()
    };
    let netd = Netd::new(exec.clone(), Arc::new(FakeSupervisor::default()), config).unwrap();
    netd.handle(
        Op::EnsureBridge(BridgeSpec {
            name: "gxbr-up".into(),
            datapath: Datapath::System,
            mtu: None,
            adopt: false,
            isolated: false,
        }),
        &peer(),
    )
    .unwrap();
    ensure(&netd, roce_uplink(), false).unwrap();
    set_peers(
        &netd,
        vec![
            roce_peer("node-b", "192.0.2.51", "02:00:00:00:00:51"),
            roce_peer("node-c", "192.0.2.52", "02:00:00:00:00:52"),
        ],
    )
    .unwrap();
    let list = || -> UplinkResult {
        let v = netd.handle(Op::ListUplinks, &peer()).unwrap();
        serde_json::from_value::<Vec<UplinkResult>>(v)
            .unwrap()
            .remove(0)
    };
    exec.clear_calls();
    let up = list();
    assert_eq!(roce_changes(&exec), Vec::<String>::new(), "only reads");
    let r = up.roce.unwrap();
    assert_eq!(
        (r.state, r.gid_v2, r.mtu),
        (RoceState::Ok, None, Some(9000))
    );
    assert_eq!(r.mac.as_deref(), Some("52:54:00:12:34:56"));
    let states: Vec<_> = r.peers.iter().map(|p| p.state).collect();
    assert_eq!(states, [RoceState::Ok, RoceState::Missing]);
    // A v1 GID isn't enough, and the missing peer is named.
    assert_eq!(up.live.warnings.len(), 2, "{:?}", up.live.warnings);
    assert!(up.live.warnings[0].contains("no RoCE v2 GID"));
    assert!(up.live.warnings[1].contains("node-c"));

    gid(3, "RoCE v2\n");
    let up = list();
    assert_eq!(up.roce.unwrap().gid_v2, Some(3));
    assert_eq!(up.live.warnings.len(), 1);
}

/// `gxup0` as an LACP bond of two mlx5 ports.
fn bond_nic(nic_addr: bool) -> Arc<FakeMlx5> {
    let exec = uplink_exec(nic_addr, true);
    roce_host(&exec, "", &[]);
    Arc::new(FakeMlx5::over(exec, &["nic0", "nic1"], Some("gxup0")))
}

fn dcb_uplink(pfc: &[u8], dscp: &[(u8, u8)]) -> UplinkSpec {
    let mut spec = roce_uplink();
    spec.roce.as_mut().unwrap().dcb = Some(DcbSpec {
        trust: Trust::Dscp,
        pfc: pfc.iter().copied().collect(),
        dscp: dscp.iter().copied().collect(),
    });
    spec
}

fn only_uplink(netd: &Netd) -> UplinkResult {
    let v = netd.handle(Op::ListUplinks, &peer()).unwrap();
    serde_json::from_value::<Vec<UplinkResult>>(v)
        .unwrap()
        .remove(0)
}

#[test]
fn pfc_and_trust_are_set_one_member_at_a_time_and_put_back() {
    let dir = TempDir::new().unwrap();
    let nic = bond_nic(false);
    nic.change("nic1", |p| p.pfc = 1 << 5);
    let netd = up_netd(nic.clone(), &dir, Duration::from_secs(60));
    let up = ensure(&netd, dcb_uplink(&[3], &[(26, 3)]), false).unwrap();
    // The request doesn't wait for links; the pass does the work.
    assert_eq!(nic.changes(), Vec::<String>::new());
    let ports = up.roce.unwrap().dcb;
    assert_eq!(ports.len(), 2);
    assert!(ports[0].detail.as_ref().unwrap().starts_with("being set"));

    assert_eq!(netd.dcb_pass().errors, Vec::<String>::new());
    for p in ["nic0", "nic1"] {
        let p = nic.port(p);
        assert_eq!((p.pfc, p.trusts_dscp, p.flaps), (1 << 3, true, 1));
        assert_eq!((p.stalls, p.admin_down), (0, false));
    }
    let up = only_uplink(&netd);
    assert!(
        up.roce
            .unwrap()
            .dcb
            .iter()
            .all(|p| p.state == RoceState::Ok)
    );
    assert_eq!(netd.dcb_pass().done, Vec::<String>::new());

    // Another mapping leaves the links up.
    ensure(&netd, dcb_uplink(&[3], &[(26, 3), (48, 6)]), false).unwrap();
    assert_eq!(netd.dcb_pass().done.len(), 2);
    assert_eq!(nic.port("nic0").flaps, 1);

    // The saved values outlast netd; without `dcb` the ports get them back.
    drop(netd);
    let netd = up_netd(nic.clone(), &dir, Duration::from_secs(60));
    ensure(&netd, roce_uplink(), false).unwrap();
    assert_eq!(netd.dcb_pass().errors, Vec::<String>::new());
    assert_eq!((nic.port("nic0").pfc, nic.port("nic1").pfc), (0, 1 << 5));
    assert!(!nic.port("nic0").trusts_dscp);
    assert_eq!(nic.port("nic0").pause, (true, true));
    // Nothing is saved any more: what the host sets now is its own.
    nic.change("nic0", |p| p.pfc = 1);
    assert_eq!(netd.dcb_pass().done, Vec::<String>::new());

    // Deleting the uplink puts them back too.
    ensure(&netd, dcb_uplink(&[3], &[(26, 3)]), false).unwrap();
    netd.dcb_pass();
    netd.handle(
        Op::DeleteUplink {
            bridge: "gxbr-up".into(),
            name: "gxup0".into(),
        },
        &peer(),
    )
    .unwrap();
    assert_eq!(netd.dcb_pass().errors, Vec::<String>::new());
    assert_eq!((nic.port("nic0").pfc, nic.port("nic1").pfc), (1, 1 << 5));
}

#[test]
fn a_member_left_down_comes_back_when_netd_starts() {
    let dir = TempDir::new().unwrap();
    let nic = bond_nic(false);
    let up_cmd = "ip link set dev nic0 up";
    nic.rest.set(up_cmd, Output::failed(1, "no"));
    let netd = up_netd(nic.clone(), &dir, Duration::from_secs(60));
    ensure(&netd, dcb_uplink(&[3], &[(26, 3)]), false).unwrap();
    let pass = netd.dcb_pass();
    assert!(pass.errors[0].contains("bringing it up failed"), "{pass:?}");
    assert!(nic.port("nic0").admin_down);
    assert_eq!(nic.port("nic1").pfc, 0, "the other member is left alone");
    drop(netd);

    nic.rest.set(up_cmd, Output::default());
    let netd = up_netd(nic.clone(), &dir, Duration::from_secs(60));
    let pass = netd.dcb_pass();
    assert_eq!(pass.done[0], up_cmd);
    assert!(!nic.port("nic0").admin_down);
    // nic0 isn't back in the bond at once, so nic1 may have to wait.
    while nic.port("nic0").down_for > 0 || nic.port("nic1").pfc == 0 {
        netd.dcb_pass();
    }
    assert_eq!(netd.dcb_pass(), Default::default());
    for p in ["nic0", "nic1"] {
        assert_eq!((nic.port(p).pfc, nic.port(p).stalls), (1 << 3, 0));
    }
}

#[test]
fn a_link_that_stays_down_stops_the_pass() {
    let dir = TempDir::new().unwrap();
    let nic = bond_nic(false);
    nic.change("nic0", |p| p.comes_back_after = u32::MAX);
    let netd = up_netd(nic.clone(), &dir, Duration::from_secs(60));
    ensure(&netd, dcb_uplink(&[3], &[(26, 3)]), false).unwrap();
    let pass = netd.dcb_pass();
    assert_eq!(pass.errors.len(), 1, "{:?}", pass.errors);
    assert!(pass.errors[0].starts_with("nic0: its link didn't come back"));
    assert_eq!(nic.port("nic1").flaps, 0);
    // The next pass leaves the only working member's link up as well.
    let pass = netd.dcb_pass();
    assert!(pass.errors[0].contains("only working member"), "{pass:?}");
    let up = only_uplink(&netd);
    assert!(
        up.live
            .warnings
            .iter()
            .any(|w| w.contains("nic1") && w.contains("only working member")),
        "{:?}",
        up.live.warnings
    );
    nic.change("nic0", |p| p.down_for = 0);
    assert_eq!(netd.dcb_pass().errors, Vec::<String>::new());
    assert_eq!(nic.port("nic1").pfc, 1 << 3);
}

#[test]
fn pfc_that_something_else_keeps_changing_does_not_flap_the_link_every_pass() {
    let dir = TempDir::new().unwrap();
    let nic = bond_nic(false);
    let netd = up_netd(nic.clone(), &dir, Duration::from_secs(60));
    ensure(&netd, dcb_uplink(&[3], &[(26, 3)]), false).unwrap();
    netd.dcb_pass();
    nic.change("nic0", |p| p.pfc = 0);
    let pass = netd.dcb_pass();
    assert!(
        pass.errors[0].contains("something else changed PFC"),
        "{pass:?}"
    );
    assert_eq!(nic.port("nic0").flaps, 1);
    // A new setting isn't held back.
    ensure(&netd, dcb_uplink(&[4], &[(26, 4)]), false).unwrap();
    assert_eq!(netd.dcb_pass().errors, Vec::<String>::new());
    assert_eq!((nic.port("nic0").pfc, nic.port("nic0").flaps), (1 << 4, 2));
}

#[test]
fn links_stay_up_while_an_uplink_waits_for_its_commit() {
    let dir = TempDir::new().unwrap();
    let nic = bond_nic(true);
    let netd = up_netd(nic.clone(), &dir, Duration::from_secs(60));
    let spec = UplinkSpec {
        migrate_ip: true,
        ..dcb_uplink(&[3], &[(26, 3)])
    };
    let up = ensure(&netd, spec, true).unwrap();
    assert_eq!(up.phase, UplinkPhase::PendingCommit);
    assert_eq!(netd.dcb_pass(), Default::default());
    assert_eq!(nic.changes(), Vec::<String>::new());
    netd.handle(
        Op::CommitUplink {
            bridge: "gxbr-up".into(),
            name: "gxup0".into(),
            token: up.record.pending.unwrap().token,
        },
        &peer(),
    )
    .unwrap();
    assert_eq!(netd.dcb_pass().errors, Vec::<String>::new());
    assert_eq!(nic.port("nic1").pfc, 1 << 3);
}

#[test]
fn uplinks_are_refused_on_nat_bridges() {
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec(), &dir);
    setup_nat(&netd);
    let spec = UplinkSpec {
        name: "gxup0".into(),
        bridge: "gxbr-nat".into(),
        kind: UplinkKind::Kernel {
            ifname: "gxup0".into(),
        },
        migrate_ip: false,
        roce: None,
    };
    assert_eq!(ensure(&netd, spec, false).unwrap_err().code(), "conflict");
}

#[test]
fn dpdk_uplink_binds_and_restores_the_driver() {
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(false, true);
    exec.set("ovs-vsctl --format=json --columns=name,datapath_type,external_ids,ports find Bridge name=gxbr-up",
        Output::ok(UP_BRIDGE.replace("\"system\"", "\"netdev\"")));
    exec.set("ovs-vsctl --format=json --columns=iface_types",
        Output::ok(r#"{"data":[[["set",["dpdk","dpdkvhostuserclient","tap"]],["set",["netdev","system"]],true]],"headings":["iface_types","datapath_types","dpdk_initialized"]}"#));
    exec.on("ovs-vsctl --format=json --columns=name,external_ids find Interface name=up0", Output::ok(r#"{"data":[["up0",["map",[["glidex-owner","glidex"]]]]],"headings":["name","external_ids"]}"#));
    exec.file("/sys/kernel/iommu_groups/0", "");
    exec.file("/sys/bus/pci/devices/0000:41:00.0", "");
    exec.file("/sys/bus/pci/devices/0000:41:00.0/uevent", "DRIVER=ixgbe\n");
    let sup = Arc::new(FakeSupervisor::default());
    let netd = Netd::new(
        exec.clone(),
        sup,
        Config {
            run_dir: dir.path().join("run"),
            state_path: dir.path().join("netd.db"),
            ..Config::default()
        },
    )
    .unwrap();
    netd.handle(
        Op::EnsureBridge(BridgeSpec {
            name: "gxbr-up".into(),
            datapath: Datapath::Netdev,
            mtu: None,
            adopt: false,
            isolated: false,
        }),
        &peer(),
    )
    .unwrap();

    let spec = UplinkSpec {
        name: "up0".into(),
        bridge: "gxbr-up".into(),
        kind: UplinkKind::Dpdk {
            pci: "0000:41:00.0".into(),
            n_rxq: 2,
        },
        migrate_ip: false,
        roce: None,
    };
    let res = ensure(&netd, spec, false).unwrap();
    assert_eq!(res.record.orig_driver.as_deref(), Some("ixgbe"));
    assert!(
        exec.writes()
            .iter()
            .any(|(p, d)| p.ends_with("driver_override") && d == b"vfio-pci")
    );
    netd.handle(
        Op::DeleteUplink {
            bridge: "gxbr-up".into(),
            name: "up0".into(),
        },
        &peer(),
    )
    .unwrap();
    assert!(
        exec.writes()
            .iter()
            .any(|(p, d)| p.ends_with("driver_override") && d == b"\n"),
        "driver restored"
    );
}

#[test]
fn committed_migrations_are_reapplied_at_start() {
    let dir = TempDir::new().unwrap();
    {
        let netd = up_netd(uplink_exec(true, true), &dir, Duration::from_secs(60));
        let res = ensure(&netd, kernel_uplink(true), true).unwrap();
        let token = res.record.pending.unwrap().token;
        netd.handle(
            Op::CommitUplink {
                bridge: "gxbr-up".into(),
                name: "gxup0".into(),
                token,
            },
            &peer(),
        )
        .unwrap();
    }
    // After a reboot the host puts the address back on the NIC; netd moves it again.
    let exec = uplink_exec(true, true);
    let netd = Netd::new(
        exec.clone(),
        Arc::new(FakeSupervisor::default()),
        Config {
            run_dir: dir.path().join("run"),
            state_path: dir.path().join("netd.db"),
            ..Config::default()
        },
    )
    .unwrap();
    let report = netd.reconcile_startup();
    assert!(report.errors.is_empty(), "{report:?}");
    let calls = exec.calls();
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("ovs-vsctl --may-exist add-port gxbr-up gxup0"))
    );
    assert!(calls.contains(&"ip addr replace 192.0.2.10/24 dev gxbr-up".to_string()));
}

fn restarted(exec: Arc<RecordingExec>, dir: &TempDir) -> Netd {
    Netd::new(
        exec,
        Arc::new(FakeSupervisor::default()),
        Config {
            run_dir: dir.path().join("run"),
            state_path: dir.path().join("netd.db"),
            gateway_check: Duration::from_millis(300),
            ..Config::default()
        },
    )
    .unwrap()
}

fn uplinks(netd: &Netd) -> Vec<UplinkResult> {
    serde_json::from_value(netd.handle(Op::ListUplinks, &peer()).unwrap()).unwrap()
}

/// A migration that fails when re-applied at start is rolled back so the host
/// keeps its address, held until re-applied, and re-applied with the first
/// setup's gateway check and commit window.
#[test]
fn a_migration_that_fails_at_start_is_rolled_back_held_and_reapplied() {
    let dir = TempDir::new().unwrap();
    {
        let netd = up_netd(uplink_exec(true, true), &dir, Duration::from_secs(60));
        let token = ensure(&netd, kernel_uplink(true), true)
            .unwrap()
            .record
            .pending
            .unwrap()
            .token;
        netd.handle(
            Op::CommitUplink {
                bridge: "gxbr-up".into(),
                name: "gxup0".into(),
                token,
            },
            &peer(),
        )
        .unwrap();
    }
    // The next boot: the gateway doesn't answer through the bridge.
    let exec = uplink_exec(true, false);
    let netd = restarted(exec.clone(), &dir);
    let report = netd.reconcile_startup();
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("gxup0") && e.contains("did not answer")),
        "{report:?}"
    );
    let calls = exec.calls();
    assert!(
        calls.contains(&"ip addr replace 192.0.2.10/24 dev gxup0".to_string()),
        "the NIC has its address back: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.contains("del-port") && c.contains("gxup0")),
        "off the bridge: {calls:?}"
    );
    let held = uplinks(&netd)
        .into_iter()
        .find(|u| u.record.spec.name == "gxup0")
        .expect("the record stays");
    assert!(
        held.record
            .boot_rollback
            .as_ref()
            .is_some_and(|b| b.reason.contains("did not answer")),
        "{:?}",
        held.record
    );
    drop(netd);

    // Another boot leaves it alone: held until someone re-applies it.
    let exec = uplink_exec(true, true);
    let netd = restarted(exec.clone(), &dir);
    let report = netd.reconcile_startup();
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("held off the bridge")),
        "{report:?}"
    );
    assert!(
        !exec
            .calls()
            .iter()
            .any(|c| c.starts_with("ovs-vsctl --may-exist add-port gxbr-up gxup0")),
        "not re-added"
    );

    // Re-applied: a fresh migration, pending a commit like the first time.
    let r: UplinkResult = serde_json::from_value(
        netd.handle(
            Op::ReapplyUplink {
                bridge: "gxbr-up".into(),
                name: "gxup0".into(),
            },
            &peer(),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(r.phase, UplinkPhase::PendingCommit);
    assert!(r.record.boot_rollback.is_none());
    let err = netd
        .handle(
            Op::ReapplyUplink {
                bridge: "gxbr-up".into(),
                name: "gxup0".into(),
            },
            &peer(),
        )
        .unwrap_err();
    assert_eq!(err.code(), "conflict", "only a held uplink is re-applied");
}

/// A DHCP-managed address is moved only when that is accepted explicitly.
#[test]
fn a_dhcp_managed_address_needs_an_explicit_yes() {
    let dir = TempDir::new().unwrap();
    let exec = uplink_exec(true, true);
    exec.file("/sys/class/net/gxup0/ifindex", "3\n");
    exec.file("/run/systemd/netif/leases/3", "ADDRESS=192.0.2.10\n");
    let netd = up_netd(exec, &dir, Duration::from_secs(60));
    let err = ensure(&netd, kernel_uplink(true), true).unwrap_err();
    assert!(err.to_string().contains("DHCP-managed"), "{err}");
    let r: UplinkResult = serde_json::from_value(
        netd.handle(
            Op::EnsureUplink(EnsureUplinkArgs {
                spec: kernel_uplink(true),
                confirm: true,
                accept_dhcp: true,
            }),
            &peer(),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(r.record.accept_dhcp);
    assert!(
        r.live.warnings.iter().any(|w| w.contains("DHCP")),
        "{:?}",
        r.live.warnings
    );
}

#[test]
fn uncommitted_migrations_are_rolled_back_at_start() {
    let dir = TempDir::new().unwrap();
    {
        let netd = up_netd(uplink_exec(true, true), &dir, Duration::from_secs(600));
        ensure(&netd, kernel_uplink(true), true).unwrap();
    }
    let exec = uplink_exec(true, true);
    let netd = Netd::new(
        exec.clone(),
        Arc::new(FakeSupervisor::default()),
        Config {
            run_dir: dir.path().join("run"),
            state_path: dir.path().join("netd.db"),
            ..Config::default()
        },
    )
    .unwrap();
    let report = netd.reconcile_startup();
    assert!(
        report
            .repaired
            .iter()
            .any(|r| r.contains("rolled back uncommitted uplink gxup0")),
        "{report:?}"
    );
    assert!(
        exec.calls()
            .contains(&"ip addr replace 192.0.2.10/24 dev gxup0".to_string())
    );
}

/// Isolated networks' bridges are fenced off from the host and from
/// forwarding (security spec §8.4): defense in depth, should their host
/// interface come up with an IPv6 link-local address.
#[test]
fn isolated_bridges_are_fenced_off_from_the_host() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _sup) = netd(exec.clone(), &dir);
    let bridge = |isolated: bool| {
        Op::EnsureBridge(BridgeSpec {
            name: "gxbr-nat".into(),
            datapath: Datapath::System,
            mtu: None,
            adopt: false,
            isolated,
        })
    };
    let last_nft = |exec: &RecordingExec| {
        exec.calls()
            .into_iter()
            .rfind(|c| c.starts_with("nft -f - <<< table inet glidex\n"))
    };
    const DELETE_ONLY: &str = "nft -f - <<< table inet glidex\ndelete table inet glidex\n";

    netd.handle(bridge(true), &peer()).unwrap();
    let script = last_nft(&exec).expect("the fence is applied");
    assert!(
        script.contains("    iifname { \"gxbr-nat\" } drop\n  }\n}\n"),
        "{script}"
    );
    assert!(
        script.contains("oifname { \"gxbr-nat\" } drop"),
        "nothing is forwarded to it: {script}"
    );
    assert!(
        !script.contains("masquerade") && !script.contains("dport 67"),
        "{script}"
    );

    // An isolated bridge takes neither NAT nor an uplink.
    let nat = netd.handle(
        Op::EnsureNat(NatSpec {
            bridge: "gxbr-nat".into(),
            subnet: None,
            dns: true,
            host_api_ports: vec![],
        }),
        &peer(),
    );
    assert_eq!(nat.unwrap_err().code(), "conflict");
    let up = UplinkSpec {
        name: "gxup0".into(),
        bridge: "gxbr-nat".into(),
        kind: UplinkKind::Kernel {
            ifname: "gxup0".into(),
        },
        migrate_ip: false,
        roce: None,
    };
    assert_eq!(ensure(&netd, up, false).unwrap_err().code(), "conflict");

    // A restarted netd fences it again, with no NAT network to rebuild the table.
    let calls_before = exec.calls().len();
    drop(netd);
    let (netd, _sup) = self::netd(exec.clone(), &dir);
    let report = netd.reconcile_startup();
    assert!(
        report
            .repaired
            .iter()
            .any(|r| r == "isolated bridges fenced"),
        "{report:?}"
    );
    assert!(
        exec.calls()[calls_before..]
            .iter()
            .any(|c| c.contains("iifname { \"gxbr-nat\" } drop"))
    );

    // No longer isolated: the fence goes.
    netd.handle(bridge(false), &peer()).unwrap();
    assert_eq!(last_nft(&exec).as_deref(), Some(DELETE_ONLY));
    // Deleting an isolated bridge removes its fence too.
    netd.handle(bridge(true), &peer()).unwrap();
    netd.handle(
        Op::DeleteBridge {
            name: "gxbr-nat".into(),
        },
        &peer(),
    )
    .unwrap();
    assert_eq!(last_nft(&exec).as_deref(), Some(DELETE_ONLY));
}

#[test]
fn ct_external_counters_turn_accounting_on_account_and_persist() {
    let dir = TempDir::new().unwrap();
    let ex = exec();
    let (netd, _) = netd(ex.clone(), &dir);
    ex.on(
        "conntrack -L -f ipv4 -o extended,id",
        Output::ok("ipv4 2 tcp 6 431999 ESTABLISHED src=10.89.0.5 dst=203.0.113.9 sport=1 dport=80 packets=2 bytes=200 src=203.0.113.9 dst=192.0.2.3 sport=80 dport=1 packets=2 bytes=400 [ASSURED] mark=0 zone=60001 use=1 id=5\nipv4 2 tcp 6 10 ESTABLISHED src=10.0.0.1 dst=10.0.0.2 sport=1 dport=2 packets=1 bytes=60 src=10.0.0.2 dst=10.0.0.1 sport=2 dport=1 packets=1 bytes=60 mark=0 zone=7 use=1 id=6"),
    );
    let c: glidex_ovs::ct_meter::CtCounters =
        serde_json::from_value(netd.handle(Op::CtExternalCounters, &peer()).unwrap()).unwrap();
    assert_eq!(c.counters.len(), 1, "only router zones are metered");
    assert_eq!(
        (c.counters[0].tx_bytes, c.counters[0].rx_bytes),
        (200 + 2 * 14, 400 + 2 * 14)
    );
    assert!(
        ex.calls()
            .iter()
            .any(|c| c == "sysctl -w net.netfilter.nf_conntrack_acct=1"),
        "{:?}",
        ex.calls()
    );
    assert!(!Op::CtExternalCounters.is_status() && !Op::CtExternalCounters.is_mutating());
}

#[test]
fn a_port_moves_between_bridges_without_recreating_its_tap() {
    let dir = TempDir::new().unwrap();
    let ex = exec();
    let (netd, _) = netd(ex.clone(), &dir);
    setup_nat(&netd);
    let mut spec = port_spec();
    netd.handle(Op::AttachVmPort(spec.clone()), &peer())
        .unwrap();
    let tap_adds = |ex: &RecordingExec| {
        ex.calls()
            .iter()
            .filter(|c| c.starts_with("ip tuntap add"))
            .count()
    };
    assert_eq!(tap_adds(&ex), 1);
    // The tap exists on the host now.
    ex.file("/sys/class/net/gx1a2b3c4d-0", "");
    // To br-int as an OVN port: the old OVS port goes, the new one comes, the tap stays.
    spec.bridge = "br-int".into();
    spec.ovn_lport = Some("gx1a2b3c4d-0".into());
    ex.on(
        "ovs-vsctl --format=json --columns=name,external_ids,type find Interface",
        Output::ok(OWNED_IF),
    );
    ex.on("ovs-vsctl --format=json --columns=name,datapath_type,external_ids,ports find Bridge", Output::ok(r#"{"data":[["br-int","system",["map",[["glidex-owner","glidex"],["glidex-role","bridge"]]],["set",[]]]],"headings":["name","datapath_type","external_ids","ports"]}"#));
    netd.handle(Op::MoveVmPort(spec), &peer()).unwrap();
    let calls = ex.calls();
    assert!(
        calls.iter().any(|c| c.contains("--if-exists del-port")),
        "{calls:?}"
    );
    assert_eq!(tap_adds(&ex), 1, "the tap was not recreated: {calls:?}");
    assert!(
        !calls.iter().any(|c| c.starts_with("ip link del")),
        "{calls:?}"
    );
}

/// spec/22-host-topology.md §5.3: a device's IOMMU group is bound to
/// vfio-pci, recorded, listed and put back; a device netd didn't prepare
/// can't be released.
#[test]
fn devices_are_prepared_for_passthrough_and_released() {
    let exec = exec();
    for (bdf, class, driver) in [
        ("0000:07:00.0", "0x030200", "nvidia"),
        ("0000:07:00.1", "0x040300", "snd_hda_intel"),
    ] {
        exec.file(&format!("/sys/bus/pci/devices/{bdf}"), "");
        exec.file(&format!("/sys/bus/pci/devices/{bdf}/class"), class);
        exec.file(
            &format!("/sys/bus/pci/devices/{bdf}/uevent"),
            &format!("DRIVER={driver}\n"),
        );
        exec.link(&format!("/sys/bus/pci/devices/{bdf}/iommu_group"), "30");
        exec.link(&format!("/sys/kernel/iommu_groups/30/devices/{bdf}"), bdf);
    }
    exec.file("/sys/bus/pci/drivers/vfio-pci", "");
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec.clone(), &dir);
    let p = netd
        .handle(
            Op::PrepareDevice {
                rescan: false,
                address: "0000:07:00.0".into(),
                bar_mib: None,
            },
            &peer(),
        )
        .unwrap();
    assert_eq!(p["iommu_group"], "30", "{p}");
    assert_eq!(p["members"].as_array().unwrap().len(), 2, "{p}");
    let listed = netd.handle(Op::ListPreparedDevices, &peer()).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    // Either function of the group releases it.
    netd.handle(
        Op::ReleaseDevice {
            address: "0000:07:00.1".into(),
        },
        &peer(),
    )
    .unwrap();
    let listed = netd.handle(Op::ListPreparedDevices, &peer()).unwrap();
    assert!(listed.as_array().unwrap().is_empty(), "{listed}");
    let e = netd
        .handle(
            Op::ReleaseDevice {
                address: "0000:07:00.0".into(),
            },
            &peer(),
        )
        .unwrap_err();
    assert!(e.to_string().contains("was not prepared"), "{e}");
}

/// spec/22-host-topology.md §10.1: a PF's VFs are set through `sriov_numvfs`,
/// and a prepared VF is forgotten once the change removes it.
#[test]
fn sriov_vfs_are_set_and_removed_vfs_forgotten() {
    let exec = exec();
    let pf = "/sys/bus/pci/devices/0000:61:00.0";
    exec.file(pf, "");
    exec.file(&format!("{pf}/sriov_totalvfs"), "8\n");
    exec.file(&format!("{pf}/sriov_numvfs"), "1\n");
    exec.link(&format!("{pf}/virtfn0"), "0000:61:00.2");
    let vf = "0000:61:00.2";
    exec.file(&format!("/sys/bus/pci/devices/{vf}"), "");
    exec.file(&format!("/sys/bus/pci/devices/{vf}/class"), "0x020000");
    exec.file(
        &format!("/sys/bus/pci/devices/{vf}/uevent"),
        "DRIVER=mlx5_core\n",
    );
    exec.link(&format!("/sys/bus/pci/devices/{vf}/iommu_group"), "40");
    exec.link(&format!("/sys/kernel/iommu_groups/40/devices/{vf}"), vf);
    exec.file("/sys/bus/pci/drivers/vfio-pci", "");
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec.clone(), &dir);
    netd.handle(
        Op::PrepareDevice {
            rescan: false,
            address: vf.into(),
            bar_mib: None,
        },
        &peer(),
    )
    .unwrap();
    let s = netd
        .handle(
            Op::SetSriovVfs {
                address: "0000:61:00.0".into(),
                vfs: 4,
            },
            &peer(),
        )
        .unwrap();
    assert_eq!(
        (s["total"].as_u64(), s["enabled"].as_u64()),
        (Some(8), Some(4)),
        "{s}"
    );
    let listed = netd.handle(Op::ListPreparedDevices, &peer()).unwrap();
    assert!(
        listed.as_array().unwrap().is_empty(),
        "the old VF went: {listed}"
    );
    assert!(
        exec.calls()
            .contains(&"rm /etc/udev/rules.d/90-glidex-vfio-40.rules".to_string())
    );
    let e = netd
        .handle(
            Op::SetSriovVfs {
                address: "0000:61:00.0".into(),
                vfs: 9,
            },
            &peer(),
        )
        .unwrap_err();
    assert!(e.to_string().contains("at most 8"), "{e}");
}

/// spec/22-host-topology.md §5.1: a device whose IOMMU group a process has
/// open (a VM, glidex's or libvirt's) isn't released, and its PF's VF count
/// isn't changed; device_holders says who holds it.
#[test]
fn held_devices_are_not_released_and_their_vf_counts_stay() {
    let exec = exec();
    let gpu = "0000:87:00.0";
    exec.file(&format!("/sys/bus/pci/devices/{gpu}"), "");
    exec.file(&format!("/sys/bus/pci/devices/{gpu}/class"), "0x030200\n");
    exec.file(
        &format!("/sys/bus/pci/devices/{gpu}/uevent"),
        "DRIVER=nvidia\n",
    );
    exec.link(&format!("/sys/bus/pci/devices/{gpu}/iommu_group"), "226");
    exec.link(&format!("/sys/kernel/iommu_groups/226/devices/{gpu}"), gpu);
    exec.file("/sys/bus/pci/drivers/vfio-pci", "");
    // A PF with one VF, in group 41.
    let pf = "/sys/bus/pci/devices/0000:61:00.0";
    exec.file(pf, "");
    exec.file(&format!("{pf}/sriov_totalvfs"), "8\n");
    exec.file(&format!("{pf}/sriov_numvfs"), "1\n");
    exec.link(&format!("{pf}/iommu_group"), "40");
    exec.link(&format!("{pf}/virtfn0"), "0000:61:00.2");
    exec.link("/sys/bus/pci/devices/0000:61:00.2/iommu_group", "41");
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec.clone(), &dir);
    netd.handle(
        Op::PrepareDevice {
            rescan: false,
            address: gpu.into(),
            bar_mib: None,
        },
        &peer(),
    )
    .unwrap();
    // A VM opens both groups.
    exec.file("/proc/37226/status", "Uid:\t9869\t9869\t9869\t9869\n");
    exec.file("/proc/37226/comm", "qemu-kvm-one\n");
    exec.link("/proc/37226/fd/30", "/dev/vfio/226");
    exec.link("/proc/37226/fd/31", "/dev/vfio/41");
    let e = netd
        .handle(
            Op::ReleaseDevice {
                address: gpu.into(),
            },
            &peer(),
        )
        .unwrap_err();
    assert!(
        e.to_string().contains("in use by qemu-kvm-one (pid 37226)"),
        "{e}"
    );
    let e = netd
        .handle(
            Op::SetSriovVfs {
                address: "0000:61:00.0".into(),
                vfs: 4,
            },
            &peer(),
        )
        .unwrap_err();
    assert!(e.to_string().contains("IOMMU group 41"), "{e}");
    // Asking for the count it has changes nothing, so it's allowed.
    netd.handle(
        Op::SetSriovVfs {
            address: "0000:61:00.0".into(),
            vfs: 1,
        },
        &peer(),
    )
    .unwrap();
    let h = netd
        .handle(
            Op::DeviceHolders {
                groups: vec!["226".into(), "236".into()],
            },
            &peer(),
        )
        .unwrap();
    assert_eq!(h["226"][0]["comm"], "qemu-kvm-one", "{h}");
    assert_eq!(h["226"][0]["uid"], 9869, "{h}");
    assert!(h.get("236").is_none(), "{h}");
}

/// spec/27-gpu-vms.md §10: boot settings bind the selected devices that aren't
/// on vfio-pci, never touch one that is, and (outside boot) leave a VF
/// count alone while one of its VFs is on vfio-pci.
#[test]
fn boot_devices_bind_what_is_free_and_leave_what_a_vm_may_hold() {
    use glidex_ovs::boot_devices::{BootDevices, Selector, SriovSetting};
    let exec = exec();
    for (bdf, group, driver) in [
        ("0000:87:00.0", "226", "nvidia"),
        ("0000:90:00.0", "236", "vfio-pci"),
    ] {
        let d = format!("/sys/bus/pci/devices/{bdf}");
        exec.file(&d, "");
        exec.file(&format!("{d}/vendor"), "0x10de\n");
        exec.file(&format!("{d}/device"), "0x20b0\n");
        exec.file(&format!("{d}/class"), "0x030200\n");
        exec.file(&format!("{d}/uevent"), &format!("DRIVER={driver}\n"));
        exec.link(&format!("{d}/driver"), driver);
        exec.link(&format!("{d}/iommu_group"), group);
        exec.link(
            &format!("/sys/kernel/iommu_groups/{group}/devices/{bdf}"),
            bdf,
        );
    }
    exec.file("/sys/bus/pci/drivers/vfio-pci", "");
    // A PF with 2 VFs, one of them on vfio-pci.
    let pf = "/sys/bus/pci/devices/0000:61:00.0";
    exec.file(pf, "");
    exec.file(&format!("{pf}/sriov_totalvfs"), "16\n");
    exec.file(&format!("{pf}/sriov_numvfs"), "2\n");
    exec.link(&format!("{pf}/virtfn0"), "0000:61:00.2");
    exec.link(&format!("{pf}/virtfn1"), "0000:61:00.3");
    exec.file("/sys/bus/pci/devices/0000:61:00.3", "");
    exec.link("/sys/bus/pci/devices/0000:61:00.3/driver", "vfio-pci");
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec.clone(), &dir);
    let cfg = BootDevices {
        exclude: vec![],
        sriov: vec![SriovSetting {
            pf: "0000:61:00.0".into(),
            vfs: 8,
        }],
        select: vec![Selector {
            vendor_id: Some("0x10de".into()),
            ..Default::default()
        }],
    };
    let r = netd.apply_boot_devices(&cfg, false);
    assert_eq!(r.bound, ["0000:87:00.0"], "{r:?}");
    assert!(r.failed.is_empty(), "{r:?}");
    assert!(
        r.skipped
            .iter()
            .any(|(a, why)| a == "0000:90:00.0" && why.contains("already on vfio-pci")),
        "{r:?}"
    );
    assert!(
        r.skipped
            .iter()
            .any(|(a, why)| a == "0000:61:00.0" && why.contains("0000:61:00.3")),
        "outside boot the VF count waits: {r:?}"
    );
    assert!(r.sriov.is_empty(), "{r:?}");
    let writes: Vec<String> = exec
        .writes()
        .into_iter()
        .map(|(p, _)| p.display().to_string())
        .collect();
    assert!(
        !writes.iter().any(|w| w.contains("0000:90:00.0")),
        "{writes:?}"
    );
    assert!(
        !writes.iter().any(|w| w.ends_with("sriov_numvfs")),
        "{writes:?}"
    );
    // Recorded like prepare_device, so release works.
    let listed = netd.handle(Op::ListPreparedDevices, &peer()).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    // At boot the VF count is set.
    let r = netd.apply_boot_devices(&cfg, true);
    assert_eq!(r.sriov, [("0000:61:00.0".to_string(), 8)], "{r:?}");
}

/// spec/29-workload-identity.md §7.1: a VM port on a NAT network gets a
/// metadata index; its OpenFlow rule marks its requests and `inet glidex`
/// maps the mark to its peer address; it keeps the index when attached
/// again, and the rule and the map entry go with the port.
#[test]
fn nat_ports_get_a_metadata_index_and_rule() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _sup) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    exec.clear_calls();

    let res: AttachResult =
        serde_json::from_value(netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap())
            .unwrap();
    assert_eq!(res.metadata_index, Some(1));
    let calls = exec.calls();
    // Behind the port's checks (spec/09-networking.md §9.1): only from
    // its own MAC and reservation.
    let mac = names::mac_address(VM, 0).unwrap();
    let want = format!(
        "ovs-ofctl add-flow gxbr-nat cookie=0x6d000001,priority=200,in_port=5,tcp,dl_src={mac},nw_src=10.88.0.2,nw_dst=169.254.169.254,tp_dst=80,actions=set_field:0x6d000001->pkt_mark,NORMAL"
    );
    assert!(calls.contains(&want), "{calls:#?}");
    assert!(
        calls
            .iter()
            .any(|c| c == "ip addr replace 169.254.169.254/32 dev lo"),
        "{calls:#?}"
    );
    let nft = calls.iter().rfind(|c| c.starts_with("nft -f -")).unwrap();
    assert!(nft.contains("0x6d000001 : 169.254.192.1"), "{nft}");
    let ports: Vec<VmPortRecord> =
        serde_json::from_value(netd.handle(Op::ListVmPorts, &peer()).unwrap()).unwrap();
    assert_eq!(ports[0].metadata_index, Some(1));

    // Attached again (a VM start after netd restarted, say): the same index.
    let again: AttachResult =
        serde_json::from_value(netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap())
            .unwrap();
    assert_eq!(again.metadata_index, Some(1));

    // Detached: its rule and its map entry go.
    exec.clear_calls();
    netd.handle(
        Op::DetachVmPort {
            vm_id: VM.into(),
            nic_index: 0,
        },
        &peer(),
    )
    .unwrap();
    let calls = exec.calls();
    assert!(
        calls
            .iter()
            .any(|c| c == "ovs-ofctl del-flows gxbr-nat cookie=0x6d000001/-1"),
        "{calls:#?}"
    );
    let nft = calls.iter().rfind(|c| c.starts_with("nft -f -")).unwrap();
    assert!(!nft.contains("metadata_peer"), "{nft}");
}

// --- Port security (spec/09-networking.md §9.1) ---

/// The checks cookie of `VM`'s NIC 0.
const PS_COOKIE: &str = "0x70731a2b3c4d0000";

fn setup_isolated(netd: &Netd) {
    netd.handle(
        Op::EnsureBridge(BridgeSpec {
            name: "gxbr-iso".into(),
            datapath: Datapath::System,
            mtu: None,
            adopt: false,
            isolated: true,
        }),
        &peer(),
    )
    .unwrap();
}

/// The `add-flows` call that put a port's checks on `bridge`.
fn checks_call(calls: &[String], bridge: &str) -> String {
    calls
        .iter()
        .find(|c| c.starts_with(&format!("ovs-ofctl add-flows {bridge} - <<< ")))
        .cloned()
        .unwrap_or_else(|| panic!("no checks on {bridge}: {calls:#?}"))
}

#[test]
fn a_nat_port_gets_its_checks_before_its_metadata_rule() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _sup) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    exec.clear_calls();
    netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap();
    let calls = exec.calls();
    let mac = names::mac_address(VM, 0).unwrap();
    let base =
        "ovs-ofctl add-flow gxbr-nat cookie=0x70731a2b3c4d0001,priority=100,in_port=5,actions=drop";
    let clear = format!("ovs-ofctl del-flows gxbr-nat cookie={PS_COOKIE}/-1");
    let checks = checks_call(&calls, "gxbr-nat");
    let pos = |c: &str| calls.iter().position(|x| x == c).unwrap();
    let meta = calls
        .iter()
        .position(|c| c.contains("cookie=0x6d000001"))
        .unwrap();
    assert!(pos(base) < pos(&clear) && pos(&clear) < pos(&checks) && pos(&checks) < meta);
    for want in [
        format!("priority=150,in_port=5,ip,dl_src={mac},nw_src=10.88.0.2,actions=NORMAL"),
        format!(
            "priority=150,in_port=5,arp,dl_src={mac},arp_spa=10.88.0.2,arp_sha={mac},actions=NORMAL"
        ),
        "priority=320,in_port=5,udp,tp_src=67,actions=drop".to_string(),
        "priority=320,in_port=5,icmp6,icmp_type=134,actions=drop".to_string(),
    ] {
        // The MAC stays out of the message (CodeQL reads a MAC as sensitive).
        assert!(checks.contains(&want), "a check is missing: {checks}");
    }

    // Detached: both cookies go.
    exec.clear_calls();
    netd.handle(
        Op::DetachVmPort {
            vm_id: VM.into(),
            nic_index: 0,
        },
        &peer(),
    )
    .unwrap();
    let want = format!("ovs-ofctl del-flows gxbr-nat cookie={PS_COOKIE}/0xffffffffffffff00");
    assert!(exec.calls().contains(&want), "{:#?}", exec.calls());
}

#[test]
fn an_isolated_port_is_checked_by_mac_and_a_bridged_one_too() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _sup) = netd(exec.clone(), &dir);
    setup_isolated(&netd);
    netd.handle(
        Op::EnsureBridge(BridgeSpec {
            name: "gxbr-lan".into(),
            datapath: Datapath::System,
            mtu: None,
            adopt: false,
            isolated: false,
        }),
        &peer(),
    )
    .unwrap();
    let mac = names::mac_address(VM, 0).unwrap();

    exec.clear_calls();
    let res: AttachResult = serde_json::from_value(
        netd.handle(
            Op::AttachVmPort(VmPortSpec {
                bridge: "gxbr-iso".into(),
                ..port_spec()
            }),
            &peer(),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.metadata_index, None);
    let checks = checks_call(&exec.calls(), "gxbr-iso");
    assert!(checks.contains("udp,tp_src=67,actions=drop"), "{checks}");
    assert!(
        checks.contains("icmp6,icmp_type=134,actions=drop"),
        "{checks}"
    );
    assert!(
        checks.contains(&format!(
            "priority=130,in_port=5,dl_src={mac},actions=NORMAL"
        )),
        "{checks}"
    );
    assert!(!checks.contains("nw_src"), "{checks}");

    // Bridged: the MAC only.
    let vm2 = "2b3c4d5e-5e6f-4a1b-9c2d-0123456789ab";
    exec.clear_calls();
    netd.handle(
        Op::AttachVmPort(VmPortSpec {
            bridge: "gxbr-lan".into(),
            vm_id: vm2.into(),
            mac: names::mac_address(vm2, 0).unwrap(),
            ..port_spec()
        }),
        &peer(),
    )
    .unwrap();
    let checks = checks_call(&exec.calls(), "gxbr-lan");
    assert_eq!(
        checks,
        format!(
            "ovs-ofctl add-flows gxbr-lan - <<< cookie=0x70732b3c4d5e0000,priority=130,in_port=5,dl_src={},actions=NORMAL\n",
            names::mac_address(vm2, 0).unwrap()
        )
    );
}

/// Decision 19: `port_security: false` takes every check off the port,
/// also when it had them; the metadata rule stays, without the source match.
#[test]
fn a_port_without_port_security_gets_no_checks() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _sup) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap();
    checks_call(&exec.calls(), "gxbr-nat");

    exec.clear_calls();
    netd.handle(
        Op::AttachVmPort(VmPortSpec {
            port_security: false,
            ..port_spec()
        }),
        &peer(),
    )
    .unwrap();
    let calls = exec.calls();
    assert!(
        !calls.iter().any(|c| c.starts_with("ovs-ofctl add-flows")),
        "{calls:#?}"
    );
    let off = format!("ovs-ofctl del-flows gxbr-nat cookie={PS_COOKIE}/0xffffffffffffff00");
    assert!(calls.contains(&off), "{calls:#?}");
    assert!(
        calls.iter().any(|c| c == "ovs-ofctl add-flow gxbr-nat cookie=0x6d000001,priority=200,in_port=5,tcp,nw_dst=169.254.169.254,tp_dst=80,actions=set_field:0x6d000001->pkt_mark,NORMAL"),
        "{calls:#?}"
    );
    let ports: Vec<VmPortRecord> =
        serde_json::from_value(netd.handle(Op::ListVmPorts, &peer()).unwrap()).unwrap();
    assert!(!ports[0].spec.port_security);

    // The repair pass looks for the metadata rule only.
    exec.on(
        "ovs-ofctl dump-flows gxbr-nat",
        Output::ok(" cookie=0x6d000001, priority=200\n"),
    );
    exec.clear_calls();
    let pass = netd.repair_rules();
    assert!(pass.applied.is_empty(), "{pass:?}");
}

/// Decision 20: `allowed_addresses` on a NAT bridge fit its subnet, cover
/// neither the gateway nor another port's reservation or list, and new
/// reservations pass over them; the checks carry them.
#[test]
fn allowed_addresses_on_a_nat_bridge() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _sup) = netd(exec.clone(), &dir);
    setup_nat(&netd);
    let with = |list: &[&str]| VmPortSpec {
        allowed_addresses: list.iter().map(|s| s.to_string()).collect(),
        ..port_spec()
    };
    let code = |r: Result<serde_json::Value, glidex_ovs::OvsError>| r.unwrap_err().code();
    // VM's NIC 0 holds 10.88.0.2 (its reservation); another VM attaches first.
    let vm2 = "2b3c4d5e-5e6f-4a1b-9c2d-0123456789ab";
    let other = |list: &[&str]| VmPortSpec {
        vm_id: vm2.into(),
        mac: names::mac_address(vm2, 0).unwrap(),
        allowed_addresses: list.iter().map(|s| s.to_string()).collect(),
        ..port_spec()
    };
    netd.handle(Op::AttachVmPort(other(&["10.88.0.2/31"])), &peer())
        .unwrap();
    // Its own list doesn't keep it from an address in it.
    let ports: Vec<VmPortRecord> =
        serde_json::from_value(netd.handle(Op::ListVmPorts, &peer()).unwrap()).unwrap();
    assert_eq!(ports[0].ipv4, Some("10.88.0.2".parse().unwrap()));

    assert_eq!(
        code(netd.handle(Op::AttachVmPort(with(&["10.99.0.5"])), &peer())),
        "invalid_argument"
    );
    assert_eq!(
        code(netd.handle(Op::AttachVmPort(with(&["10.88.0.1"])), &peer())),
        "conflict"
    );
    assert_eq!(
        code(netd.handle(Op::AttachVmPort(with(&["10.88.0.2"])), &peer())),
        "conflict"
    );
    assert_eq!(
        code(netd.handle(Op::AttachVmPort(with(&["10.88.0.3"])), &peer())),
        "conflict"
    );
    assert_eq!(
        code(netd.handle(Op::AttachVmPort(with(&["fd00::1"])), &peer())),
        "invalid_argument"
    );

    exec.clear_calls();
    let res: AttachResult = serde_json::from_value(
        netd.handle(
            Op::AttachVmPort(with(&["10.88.0.100", "10.88.0.128/28"])),
            &peer(),
        )
        .unwrap(),
    )
    .unwrap();
    // .2 is taken and .3 is in the other port's list.
    assert_eq!(res.ipv4, Some("10.88.0.4".parse().unwrap()));
    let checks = checks_call(&exec.calls(), "gxbr-nat");
    let mac = names::mac_address(VM, 0).unwrap();
    for a in ["10.88.0.4", "10.88.0.100", "10.88.0.128/28"] {
        assert!(
            checks.contains(&format!("ip,dl_src={mac},nw_src={a},actions=NORMAL")),
            "{a}: {checks}"
        );
    }
}

/// Decision 20 on an isolated bridge: the list is the only IP sources.
#[test]
fn allowed_addresses_on_an_isolated_bridge() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _sup) = netd(exec.clone(), &dir);
    setup_isolated(&netd);
    exec.clear_calls();
    netd.handle(
        Op::AttachVmPort(VmPortSpec {
            bridge: "gxbr-iso".into(),
            allowed_addresses: vec!["192.168.7.10".into(), "fd00:7::10".into()],
            ..port_spec()
        }),
        &peer(),
    )
    .unwrap();
    let checks = checks_call(&exec.calls(), "gxbr-iso");
    for want in [
        "nw_src=192.168.7.10,actions=NORMAL",
        "ipv6_src=fd00:7::10,actions=NORMAL",
        "nd_target=fd00:7::10,actions=NORMAL",
        "priority=140,in_port=5,ipv6,actions=drop",
    ] {
        assert!(checks.contains(want), "missing {want}: {checks}");
    }
    // A bad entry is refused before anything is done.
    exec.clear_calls();
    assert!(
        netd.handle(
            Op::AttachVmPort(VmPortSpec {
                bridge: "gxbr-iso".into(),
                allowed_addresses: vec!["192.168.7.9/24".into()],
                ..port_spec()
            }),
            &peer(),
        )
        .is_err()
    );
    assert!(!exec.calls().iter().any(|c| c.starts_with("ovs-ofctl")));
}

#[test]
fn an_ovn_port_gets_no_checks() {
    let dir = TempDir::new().unwrap();
    let exec = exec();
    let (netd, _sup) = netd(exec.clone(), &dir);
    exec.on(
        "ovs-vsctl --format=json --columns=name,datapath_type,external_ids,ports find Bridge name=br-int",
        Output::ok(r#"{"data":[["br-int","system",["map",[["glidex-owner","glidex"]]],["set",[]]]],"headings":["name","datapath_type","external_ids","ports"]}"#),
    );
    exec.clear_calls();
    netd.handle(
        Op::AttachVmPort(VmPortSpec {
            bridge: "br-int".into(),
            ovn_lport: Some("gx-1a2b3c4d-0".into()),
            ..port_spec()
        }),
        &peer(),
    )
    .unwrap();
    assert!(
        !exec.calls().iter().any(|c| c.starts_with("ovs-ofctl")),
        "{:#?}",
        exec.calls()
    );
}

#[test]
fn rules_come_back_at_start_and_after_an_ovs_restart() {
    let dir = TempDir::new().unwrap();
    {
        let (netd, _) = netd(exec(), &dir);
        setup_nat(&netd);
        netd.handle(Op::AttachVmPort(port_spec()), &peer()).unwrap();
    }
    // netd starts again.
    let exec = exec();
    let (netd, _sup) = netd(exec.clone(), &dir);
    let report = netd.reconcile_startup();
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(
        report
            .repaired
            .contains(&"rules of gx1a2b3c4d-0".to_string()),
        "{report:?}"
    );
    checks_call(&exec.calls(), "gxbr-nat");
    assert!(exec.calls().iter().any(|c| c.contains("cookie=0x6d000001")));

    // All there: the repair pass changes nothing.
    exec.on(
        "ovs-ofctl dump-flows gxbr-nat",
        Output::ok(format!(
            " cookie={PS_COOKIE}, priority=130\n cookie=0x70731a2b3c4d0001, priority=100\n cookie=0x6d000001, priority=200\n"
        )),
    );
    exec.clear_calls();
    let pass = netd.repair_rules();
    assert!(
        pass.applied.is_empty() && pass.errors.is_empty(),
        "{pass:?}"
    );
    assert_eq!(exec.calls(), ["ovs-ofctl dump-flows gxbr-nat"]);

    // ovs-vswitchd restarted: no rules. Both come back.
    exec.set(
        "ovs-ofctl dump-flows gxbr-nat",
        Output::ok(" priority=0 actions=NORMAL\n"),
    );
    exec.clear_calls();
    let pass = netd.repair_rules();
    assert_eq!(pass.applied, ["rules of gx1a2b3c4d-0"], "{pass:?}");
    checks_call(&exec.calls(), "gxbr-nat");
    assert!(exec.calls().iter().any(|c| c.contains("cookie=0x6d000001")));

    // OVS stopped: nothing to list, nothing done.
    exec.set(
        "ovs-ofctl dump-flows gxbr-nat",
        Output::failed(1, "connection refused"),
    );
    exec.clear_calls();
    let pass = netd.repair_rules();
    assert!(
        pass.applied.is_empty() && pass.errors.is_empty(),
        "{pass:?}"
    );
}

// --- Source routes (spec/09-networking.md §8.6) ---

/// A host with two IPoIB ports in 10.40.1.0/24, before any pass.
fn shared_subnet_host() -> Arc<RecordingExec> {
    let exec = exec();
    exec.on(
        "ip -j addr show",
        Output::ok(
            r#"[{"ifname":"ib0","addr_info":[{"local":"10.40.1.5","prefixlen":24,"scope":"global"}]},
                {"ifname":"ib1","addr_info":[{"local":"10.40.1.6","prefixlen":24,"scope":"global"}]}]"#,
        ),
    );
    exec.on(
        "ip -4 -j rule show",
        Output::ok(r#"[{"priority":0,"src":"all","table":"local"},{"priority":32766,"src":"all","table":"main"}]"#),
    );
    exec.on("ip -6 -j rule show", Output::ok("[]"));
    exec.on("ip -4 -j route show table all", Output::ok("[]"));
    exec.on("ip -6 -j route show table all", Output::ok("[]"));
    for port in ["ib0", "ib1"] {
        exec.file(&format!("/proc/sys/net/ipv4/conf/{port}/rp_filter"), "1\n");
        exec.file(&format!("/proc/sys/net/ipv4/conf/{port}/arp_ignore"), "0\n");
        exec.file(
            &format!("/proc/sys/net/ipv4/conf/{port}/arp_announce"),
            "0\n",
        );
    }
    exec
}

fn netd_managing(exec: Arc<RecordingExec>, dir: &TempDir, subnets: &[&str]) -> Netd {
    let config = Config {
        run_dir: dir.path().join("run"),
        state_path: dir.path().join("netd.db"),
        policy: test_policy(&["*"]),
        source_routes: glidex_ovs::srcroute::Config {
            subnets: subnets.iter().map(|s| s.parse().unwrap()).collect(),
            ..Default::default()
        },
        ..Config::default()
    };
    Netd::new(exec, Arc::new(FakeSupervisor::default()), config).unwrap()
}

#[test]
fn a_pass_adds_source_routes_and_keeps_the_tables() {
    let dir = TempDir::new().unwrap();
    let exec = shared_subnet_host();
    let netd = netd_managing(exec.clone(), &dir, &["10.40.0.0/16"]);
    let pass = netd.source_routes_pass();
    assert_eq!(pass.errors, Vec::<String>::new());
    assert_eq!(
        pass.applied,
        vec![
            "ip -4 route replace 10.40.1.0/24 dev ib0 src 10.40.1.5 table 4200 proto 77",
            "ip -4 route replace 10.40.1.0/24 dev ib1 src 10.40.1.6 table 4201 proto 77",
            "ip -4 rule add from 10.40.1.5 lookup 4200 priority 1000 protocol 77",
            "ip -4 rule add from 10.40.1.6 lookup 4201 priority 1000 protocol 77",
            "sysctl -w net/ipv4/conf/ib0/arp_ignore=1",
            "sysctl -w net/ipv4/conf/ib0/arp_announce=2",
            "sysctl -w net/ipv4/conf/ib1/arp_ignore=1",
            "sysctl -w net/ipv4/conf/ib1/arp_announce=2",
        ]
    );
    for c in &pass.applied {
        assert!(exec.calls().contains(c), "{c} didn't run");
    }
    drop(netd);

    // The numbers survive a restart: a new netd on the same database
    // reports the same tables.
    let netd = netd_managing(exec.clone(), &dir, &["10.40.0.0/16"]);
    let report: glidex_ovs::srcroute::Report =
        serde_json::from_value(netd.handle(Op::ListSourceRoutes, &peer()).unwrap()).unwrap();
    let ports = &report.subnets[0].ports;
    assert_eq!(
        ports
            .iter()
            .map(|p| (p.ifname.as_str(), p.table))
            .collect::<Vec<_>>(),
        vec![("ib0", Some(4200)), ("ib1", Some(4201))]
    );
    // Listing changes nothing: the host still has no rules, so `missing`.
    assert!(
        ports
            .iter()
            .all(|p| { p.addresses[0].state == glidex_ovs::srcroute::AddrState::Missing })
    );
}

#[test]
fn without_managed_subnets_netd_only_reports() {
    let dir = TempDir::new().unwrap();
    let exec = shared_subnet_host();
    let netd = netd_managing(exec.clone(), &dir, &[]);
    let pass = netd.source_routes_pass();
    assert!(
        pass.applied.is_empty() && pass.errors.is_empty(),
        "{pass:?}"
    );
    assert!(
        !exec
            .calls()
            .iter()
            .any(|c| c.contains("rule add") || c.starts_with("sysctl")),
        "{:?}",
        exec.calls()
    );
    let report = netd.list_source_routes().unwrap();
    assert!(!report.subnets[0].managed);
}

#[test]
fn startup_runs_a_pass_even_without_ovs() {
    let dir = TempDir::new().unwrap();
    let exec = shared_subnet_host();
    // `ovs-vsctl --version` failing: OVS isn't there.
    exec.set("ovs-vsctl --version", Output::failed(127, "not found"));
    let netd = netd_managing(exec, &dir, &["10.40.0.0/16"]);
    let report = netd.reconcile_startup();
    assert!(
        report.repaired.contains(
            &"source route: ip -4 rule add from 10.40.1.5 lookup 4200 priority 1000 protocol 77"
                .to_string()
        ),
        "{report:?}"
    );
}

#[test]
fn a_priority_the_host_uses_stops_netd() {
    let dir = TempDir::new().unwrap();
    let exec = shared_subnet_host();
    exec.set(
        "ip -4 -j rule show",
        Output::ok(r#"[{"priority":1000,"src":"all","table":"52"}]"#),
    );
    let netd = netd_managing(exec.clone(), &dir, &["10.40.0.0/16"]);
    let err = netd.check_source_routes().unwrap_err();
    assert!(err.to_string().contains("rule_priority 1000"), "{err}");
    // Without managed subnets the priority is never used.
    let dir = TempDir::new().unwrap();
    assert!(netd_managing(exec, &dir, &[]).check_source_routes().is_ok());
}

// ---- the DPU chassis (spec/31-dpu.md §8.3) ---------------------------------

const CERT: &str = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";

fn dpu_args(chassis: &str, cert_pem: &str) -> EnsureDpuChassisArgs {
    EnsureDpuChassisArgs {
        id: "dpu0".into(),
        chassis: chassis.into(),
        sb_remotes: vec!["ssl:192.0.2.11:6642".into()],
        certs: glidex_netd::dpu_chassis::DpuChassisCerts {
            cert_pem: cert_pem.into(),
            ca_pem: CERT.into(),
        },
    }
}

#[test]
fn dpu_chassis_ops_need_a_dpu() {
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec(), &dir);
    for op in [
        Op::EnsureDpuChassis(dpu_args("node:n1-dpu", CERT)),
        Op::DpuOvnStatus { id: "dpu0".into() },
        Op::DpuChassisCsr {
            id: "dpu0".into(),
            chassis: "node:n1-dpu".into(),
        },
    ] {
        let err = netd.handle(op, &root_peer()).unwrap_err();
        assert_eq!(
            err,
            glidex_ovs::OvsError::Unsupported {
                missing: vec!["dpu.json".into()]
            }
        );
    }
}

#[test]
fn dpu_chassis_ops_are_relayed_without_a_private_key() {
    let dir = TempDir::new().unwrap();
    let fake = Arc::new(glidex_netd::dpu_chassis::RecordingDpuChassis::new(&[
        "dpu0",
    ]));
    *fake.csr_pem.lock().unwrap() =
        "-----BEGIN CERTIFICATE REQUEST-----\nMIIB\n-----END CERTIFICATE REQUEST-----\n".into();
    let (netd, _) = netd(exec(), &dir);
    let netd = netd.with_dpu_chassis(fake.clone());

    let v = netd
        .handle(
            Op::DpuChassisCsr {
                id: "dpu0".into(),
                chassis: "node:n1-dpu".into(),
            },
            &root_peer(),
        )
        .unwrap();
    assert!(v["csr"].as_str().unwrap().contains("CERTIFICATE REQUEST"));

    let st = netd
        .handle(
            Op::EnsureDpuChassis(dpu_args("node:n1-dpu", CERT)),
            &root_peer(),
        )
        .unwrap();
    assert_eq!(st["chassis"], "node:n1-dpu");
    let ensured = fake.ensured.lock().unwrap().clone();
    assert_eq!(ensured.len(), 1);
    assert_eq!(ensured[0].chassis, "node:n1-dpu");
    assert_eq!(ensured[0].sb_remotes, ["ssl:192.0.2.11:6642"]);

    // A key in place of the certificate, the host's chassis name, a bad
    // remote or an unknown DPU: refused, nothing relayed.
    let key = "-----BEGIN PRIVATE KEY-----\nMIIB\n-----END PRIVATE KEY-----\n";
    for (args, code) in [
        (dpu_args("node:n1-dpu", key), "invalid_argument"),
        (dpu_args("node:n1", CERT), "invalid_argument"),
        (
            EnsureDpuChassisArgs {
                sb_remotes: vec!["tcp:192.0.2.11:6642".into()],
                ..dpu_args("node:n1-dpu", CERT)
            },
            "invalid_argument",
        ),
        (
            EnsureDpuChassisArgs {
                id: "dpu9".into(),
                ..dpu_args("node:n1-dpu", CERT)
            },
            "not_found",
        ),
    ] {
        let err = netd
            .handle(Op::EnsureDpuChassis(args), &root_peer())
            .unwrap_err();
        assert_eq!(err.code(), code, "{err}");
    }
    assert_eq!(fake.ensured.lock().unwrap().len(), 1);

    // A DPU answering with a key instead of a CSR is not passed on.
    *fake.csr_pem.lock().unwrap() = key.into();
    let err = netd
        .handle(
            Op::DpuChassisCsr {
                id: "dpu0".into(),
                chassis: "node:n1-dpu".into(),
            },
            &root_peer(),
        )
        .unwrap_err();
    assert_eq!(err.code(), "internal");

    // Leaving needs confirmation.
    let err = netd
        .handle(
            Op::LeaveDpuOvn {
                id: "dpu0".into(),
                confirm: false,
            },
            &root_peer(),
        )
        .unwrap_err();
    assert_eq!(err.code(), "confirmation_required");
    netd.handle(
        Op::LeaveDpuOvn {
            id: "dpu0".into(),
            confirm: true,
        },
        &root_peer(),
    )
    .unwrap();
    let st = netd
        .handle(Op::DpuOvnStatus { id: "dpu0".into() }, &root_peer())
        .unwrap();
    assert_eq!(st["chassis"], serde_json::Value::Null);
}

#[test]
fn dpu_chassis_ops_have_their_own_names() {
    let op = Op::EnsureDpuChassis(dpu_args("node:n1-dpu", CERT));
    assert_eq!(op.name(), "ensure_dpu_chassis");
    assert!(op.is_mutating() && !op.is_status());
    // The certificate isn't secret, but `_pem` fields never reach the log.
    assert!(!op.log_args().contains("MIIB"));
    let op = Op::DpuOvnStatus { id: "dpu0".into() };
    assert_eq!(op.name(), "dpu_ovn_status");
    assert!(!op.is_mutating() && !op.is_status());
    // The host's ops keep their wire form.
    let v: Op = serde_json::from_str(r#"{"op":"ovn_status"}"#).unwrap();
    assert_eq!(v, Op::OvnStatus);
}

/// spec/22-host-topology.md §5.3a: the set kept at D0 is written once,
/// its earlier values survive a restart of netd, and an empty set puts
/// them back; anything but a PCI address is refused.
#[test]
fn devices_are_kept_at_d0_and_given_back_their_values() {
    let exec = exec();
    let gpu = "0000:4e:00.0";
    for (bdf, link) in [
        (gpu, "../../../devices/pci0000:4a/0000:4a:00.0/0000:4e:00.0"),
        ("0000:4a:00.0", "../../../devices/pci0000:4a/0000:4a:00.0"),
    ] {
        let d = format!("/sys/bus/pci/devices/{bdf}");
        exec.file(&d, "");
        exec.link(&d, link);
        exec.file(&format!("{d}/power/control"), "auto\n");
        exec.file(&format!("{d}/d3cold_allowed"), "1\n");
    }
    let read = |p: &str| {
        glidex_ovs::Exec::read_file(exec.as_ref(), std::path::Path::new(p))
            .unwrap()
            .trim()
            .to_string()
    };
    let dir = TempDir::new().unwrap();
    {
        let (netd, _) = netd(exec.clone(), &dir);
        let r = netd
            .handle(
                Op::KeepDevicesOn {
                    addresses: vec![gpu.to_uppercase()],
                },
                &peer(),
            )
            .unwrap();
        assert_eq!(r["written"].as_array().unwrap().len(), 3, "{r}");
        assert_eq!(
            read("/sys/bus/pci/devices/0000:4e:00.0/power/control"),
            "on"
        );
        assert_eq!(
            read("/sys/bus/pci/devices/0000:4a:00.0/d3cold_allowed"),
            "0"
        );
        let err = netd
            .handle(
                Op::KeepDevicesOn {
                    addresses: vec!["../../power".into()],
                },
                &peer(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("not a PCI address"), "{err}");
    }
    let (netd, _) = netd(exec.clone(), &dir);
    let r = netd
        .handle(Op::KeepDevicesOn { addresses: vec![] }, &peer())
        .unwrap();
    assert_eq!(r["restored"].as_array().unwrap().len(), 3, "{r}");
    assert_eq!(
        read("/sys/bus/pci/devices/0000:4e:00.0/power/control"),
        "auto"
    );
    assert_eq!(
        read("/sys/bus/pci/devices/0000:4a:00.0/d3cold_allowed"),
        "1"
    );
}

/// spec/22-host-topology.md H30, H31: the root port above a device, with
/// Request and Completion Redirect supported and off, is reported, with
/// its Direct Translated P2P and the device's ATS; the op is read-only and
/// takes only PCI addresses.
#[test]
fn ports_above_a_device_with_acs_off_are_reported() {
    let exec = exec();
    let gpu = "0000:4e:00.0";
    // A root port: PCI Express capability at 0x40 (type 4), ACS at 0x100
    // supporting SV, RR, CR and UF with only SV and UF on.
    let mut root = vec![0u8; 4096];
    root[0x06] = 1 << 4;
    root[0x34] = 0x40;
    root[0x40] = 0x10;
    root[0x42] = 0x42;
    root[0x100..0x104].copy_from_slice(&0x0001_000du32.to_le_bytes());
    root[0x104..0x106].copy_from_slice(&0x1du16.to_le_bytes());
    root[0x106..0x108].copy_from_slice(&0x11u16.to_le_bytes());
    for (bdf, link) in [
        (gpu, "../../../devices/pci0000:4a/0000:4a:00.0/0000:4e:00.0"),
        ("0000:4a:00.0", "../../../devices/pci0000:4a/0000:4a:00.0"),
    ] {
        let d = format!("/sys/bus/pci/devices/{bdf}");
        exec.file(&d, "");
        exec.link(&d, link);
    }
    exec.bytes("/sys/bus/pci/devices/0000:4a:00.0/config", &root);
    // The device: ATS at 0x100, enabled.
    let mut dev = vec![0u8; 4096];
    dev[0x100..0x104].copy_from_slice(&0x0001_000fu32.to_le_bytes());
    dev[0x106..0x108].copy_from_slice(&0x8000u16.to_le_bytes());
    exec.bytes(&format!("/sys/bus/pci/devices/{gpu}/config"), &dev);
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec.clone(), &dir);
    let op = Op::AcsAbove {
        addresses: vec![gpu.to_uppercase()],
    };
    assert_eq!(op.name(), "acs_above");
    assert!(!op.is_mutating());
    let r = netd.handle(op, &peer()).unwrap();
    assert_eq!(
        r,
        serde_json::json!({
            "off": [{
                "address": "0000:4a:00.0",
                "off": ["request_redirect", "completion_redirect"],
            }],
            "ports": [{
                "address": "0000:4a:00.0",
                "direct_translated": "unsupported",
                "translation_blocking": false,
            }],
            "devices": [{"address": gpu, "ats": "on"}],
        })
    );
    assert!(exec.writes().is_empty());
    let err = netd
        .handle(
            Op::AcsAbove {
                addresses: vec!["../../config".into()],
            },
            &peer(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("not a PCI address"), "{err}");
}

/// A switch downstream port's configuration space: PCI Express capability
/// at 0x40 (type 6), ACS at 0x100 with `cap` and `ctrl`.
fn downstream_port(cap: u16, ctrl: u16) -> Vec<u8> {
    let mut c = vec![0u8; 4096];
    c[0x06] = 1 << 4;
    c[0x34] = 0x40;
    c[0x40] = 0x10;
    c[0x42] = 0x62;
    c[0x100..0x104].copy_from_slice(&0x0001_000du32.to_le_bytes());
    c[0x104..0x106].copy_from_slice(&cap.to_le_bytes());
    c[0x106..0x108].copy_from_slice(&ctrl.to_le_bytes());
    c
}

/// spec/22-host-topology.md H33, §5.3b: Direct Translated P2P is turned on
/// alone, its earlier value survives a restart of netd and comes back with
/// an empty set; a port with ACS off is left alone and reported; anything
/// but a PCI address is refused.
#[test]
fn direct_translated_p2p_is_set_on_ports_and_given_back() {
    let exec = exec();
    let port = "0000:4a:00.0";
    let off = "0000:4a:10.0";
    let config = |bdf: &str| format!("/sys/bus/pci/devices/{bdf}/config");
    // SV, TB, RR, CR, UF and DT supported; SV, RR, CR and UF on.
    exec.bytes(&config(port), &downstream_port(0x5f, 0x1d));
    exec.bytes(&config(off), &downstream_port(0x5f, 0));
    let control = |bdf: &str| {
        let c = glidex_ovs::Exec::read_bytes(exec.as_ref(), std::path::Path::new(&config(bdf)))
            .unwrap();
        u16::from_le_bytes([c[0x106], c[0x107]])
    };
    let dir = TempDir::new().unwrap();
    {
        let (netd, _) = netd(exec.clone(), &dir);
        let op = Op::SwitchP2p {
            ports: vec![port.to_uppercase(), off.into()],
        };
        assert_eq!(op.name(), "switch_p2p");
        assert!(op.is_mutating());
        let r = netd.handle(op, &peer()).unwrap();
        assert_eq!(r["set"], serde_json::json!([port]), "{r}");
        assert_eq!(r["failed"][0][0], off, "{r}");
        assert!(r["failed"][0][1].as_str().unwrap().contains("ACS is off"));
        assert_eq!(control(port), 0x5d);
        assert_eq!(control(off), 0, "a port with ACS off isn't written");
        let err = netd
            .handle(
                Op::SwitchP2p {
                    ports: vec!["../../config".into()],
                },
                &peer(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("not a PCI address"), "{err}");
    }
    let (netd, _) = netd(exec.clone(), &dir);
    let r = netd
        .handle(Op::SwitchP2p { ports: vec![] }, &peer())
        .unwrap();
    assert_eq!(r["restored"], serde_json::json!([port]), "{r}");
    assert_eq!(control(port), 0x1d);
    let r = netd
        .handle(Op::SwitchP2p { ports: vec![] }, &peer())
        .unwrap();
    assert_eq!(r, serde_json::json!({}), "nothing left to put back");
}

/// spec/22-host-topology.md §5.3 (`rescan`, H35): a device on vfio-pci is
/// removed, its bridge rescanned and the device prepared again; one on a
/// host driver is refused before anything is written.
#[test]
fn a_prepared_device_is_rescanned_and_bound_back() {
    let exec = exec();
    let nic = "0000:4b:00.0";
    let d = format!("/sys/bus/pci/devices/{nic}");
    exec.file(&d, "");
    exec.link(
        &d,
        "../../../devices/pci0000:40/0000:40:01.1/0000:4a:00.0/0000:4b:00.0",
    );
    exec.file("/sys/bus/pci/devices/0000:4a:00.0", "");
    exec.file(&format!("{d}/class"), "0x020700");
    exec.file(&format!("{d}/uevent"), "DRIVER=mlx5_core\n");
    exec.link(&format!("{d}/driver"), "mlx5_core");
    exec.link(&format!("{d}/iommu_group"), "42");
    exec.link(&format!("/sys/kernel/iommu_groups/42/devices/{nic}"), nic);
    exec.file("/sys/bus/pci/drivers/vfio-pci", "");
    let dir = TempDir::new().unwrap();
    let (netd, _) = netd(exec.clone(), &dir);
    let rescan = || {
        netd.handle(
            Op::PrepareDevice {
                address: nic.into(),
                bar_mib: None,
                rescan: true,
            },
            &peer(),
        )
    };
    let e = rescan().unwrap_err();
    assert!(
        e.to_string().contains("is on mlx5_core, not vfio-pci"),
        "{e}"
    );
    assert!(exec.writes().is_empty(), "{:?}", exec.writes());
    exec.link(&format!("{d}/driver"), "vfio-pci");
    let p = rescan().unwrap();
    assert_eq!(p["iommu_group"], "42", "{p}");
    let written: Vec<String> = exec
        .writes()
        .iter()
        .map(|(p, _)| p.display().to_string())
        .collect();
    let at = |f: &str| written.iter().position(|w| w == f);
    let removed = at(&format!("{d}/remove")).expect("removed");
    let rescanned = at("/sys/bus/pci/devices/0000:4a:00.0/rescan").expect("rescanned");
    let bound = at(&format!("{d}/driver_override")).expect("bound to vfio-pci");
    assert!(removed < rescanned && rescanned < bound, "{written:?}");
}
