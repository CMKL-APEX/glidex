# VM Networking with Open vSwitch (DPDK / AF_XDP)

**Status: implemented (M1–M9); M9 checked on the HGX host's eight IPoIB
ports (2026-11-04), loose and strict `rp_filter` (2026-11-05);
hyperstor's check with endpoints not run yet. M10, port security on
host bridges (§9.1): built (the default rules, `port_security: false`,
`allowed_addresses`); its OVS test passed on the single-A100 host
(2026-11-14, §0); netd with VMs on a host not run yet. M11, RoCE on
uplinks (§8.7): built; checked on two HGX hosts (2026-12-31, §0),
without `dcb`, a link drop or a reboot.** The design questions are decided (§1).
This document is the implementation spec: component boundaries, wire
protocol, data models, host commands, and milestones with acceptance
tests (§15). §0 records what was verified on a real host and what host
testing changed.

## 0. Implementation status

Crates: `crates/glidex-ovs` (library), `crates/glidex-netd` (daemon +
protocol/client library), control-plane `network.rs`; packaging in
`packaging/glidex-netd.service`.

| Milestone | Unit / API tests | Verified on a real host (Ubuntu 26.04, OVS 3.7.1) |
|---|---|---|
| M1 core, M2 distro install | yes | `gxctl ovs install` installed OVS 3.7.1 (kernel, then dpdk profile) |
| M3 netd | yes | root netd, both sockets, peer-group auth, restart + reconcile |
| M4 NAT | yes | `nat_network_e2e`: DHCP `10.88.0.2`, NAT to the host's gateway |
| M5 installer + UI | yes (installer command list, UI builds) | UI through the Vite proxy; full installer run not done |
| M6 bridged | yes | `bridged_uplink_e2e`: refused, rolled back, committed, VM on LAN, restored |
| M7 DPDK / vhost-user | yes | `vhost_user_e2e` on OVS-DPDK 25.11.0 (no DPDK *NIC* uplink: no IOMMU on the test host) |
| M8 AF_XDP + source build | yes | `afxdp_uplink_e2e` (generic mode, veth); the source build is unit-tested only |
| M9 source routes (§8.6) | `glidex-ovs` `srcroute.rs` (plan, apply, report; 17 unit tests); netd: `source_routes` config and start check, `source_tables`/`arp_saved`, the start pass (before the OVS check), the `ip monitor address` watcher and 60 s pass, `list_source_routes` (4 tests); the installer's `rt_protos.d` file; `GET /ovs/status` `source_routes` (API test) and the host page's **Ports that share a subnet** card (UI e2e, mocked) | `in_a_network_namespace` (ignored, root, Linux 6.8): two veth ports in one subnet with strict filtering, each address answers out of its own port, without its rule the second address's pings are dropped, ARP settings set and restored. The netd binary in a namespace (2026-11-03): rules at start, a new address's rule within a second, a removed address's rule deleted, `list_source_routes` over the socket. On the HGX host (2026-11-04, main at `3f9bdf0`; Linux 6.8, eight IPoIB ports in one /24, `rp_filter` 2): before, every address's traffic left by one port; with the subnet in `netd.json`, the start pass added eight tables (4200–4207) and rules, `ip route get` and pings to a peer (20 from each address, all answered) left by each address's own port, a rule deleted by hand was back within 30 s, and `list_source_routes` reported every address `ok`. hyperstor's `check` passes but has no endpoints there, so its rule check didn't run. Strict (2026-11-05, netd from main at `3f9bdf0`, `conf/all` 0 and the IPoIB ports 1 for the test, then back to 2): with the rules, 10 pings from each of the eight addresses all answered and no reverse-path drops; with an address's rule deleted (three addresses), 0 of 10 answered and 10 drops each |
| M10 port security (§9.1) | Task 1: `glidex-ovs` `port_security.rs` (the flows per mode, cookies, apply keeping the final drop, remove by cookie, the cookies in a dump; 9 unit tests), the metadata rule behind the checks (`metadata.rs`), the `static` DHCP range (`nat.rs`); netd: rules at attach, removed at detach and move, put back at start (`reconcile_startup`) and by the 5 s repair pass (`repair_rules`), none on OVN ports (5 tests in `netd_tests.rs`). Task 2: `port_security` on `VmPortSpec` (netd takes the checks off, the metadata rule stays without the source match; netd test), on `NetworkAttachment`, the proto's `NetworkAttachment`, `Nic` and `AttachNetworkRequest`; `setPortSecurity` and `setHostPortSecurity` (decision 22) in the schema and base policies (authz unit test `port_security_is_an_owners_and_the_networks`), asked at create, PATCH and attach (API test `port_security_off_needs_its_permission`); refused on cluster networks; `gxctl attach-network --no-port-security` and `get`; the VM form's per-network box and the VM page's badge (type-checked; UI e2e not run). Task 3: `AllowedAddress` and `parse_allowed`, the flows with a list per mode (3 unit tests); netd refuses a NAT entry outside the subnet or covering the gateway, another port's reservation or list, and new reservations pass over listed addresses (`allocate_excluding`; 2 netd tests); the API's checks (decision 23; API test `allowed_addresses_fit_the_network_and_dont_overlap`); `gxctl attach-network --allow`, `get`, the VM page | `port_security::tests::with_open_vswitch` (ignored; root and OVS): passed on the single-A100 host, 2026-11-14, at 913496f; netd on a host with running VMs not run yet |
| M11 RoCE on uplinks (§8.7) | Task 1: glidex-commons 0.4.0. Task 2, without `dcb`: `glidex-ovs` `roce.rs` (observe, plan, apply, report; 14 unit tests); §8.6's pass skips table `main`, and IP migrations leave netd's RoCE address and routes out (`srcroute.rs`, `nic.rs`, `ipmigrate.rs`); netd: `roce` on `UplinkSpec`, changed in place, `ensure_roce_peers`, the `roce` table, the start step, a pass after link events and every 60 s, `list_uplinks`' report with the GID from `glidex-topology` (4 tests in `netd_tests.rs`); the installer's `rt_addrprotos.d` file. Task 3: `status.roce` (`NodeRoce`, `node.rs`), peers sent on change (`controller/roce.rs`), `roce` in the API, `gxctl uplink-add --roce-…`, the host page's **RoCE…** form, docs; `roce_peers_follow_the_nodes` in `cluster_tests.rs` (join, new MAC, removal, an address taken), unit tests of the peers and the record, a UI e2e. Task 4: `dcb` (`dcb.rs`, over a model of mlx5's driver: 8 unit tests, one of them random settings, driver restarts and changes by others; 4 in `netd_tests.rs`), its pass, `dcb_saved`, `switch_pfc`, `gxctl uplink-add --roce-pfc`, the host page's form | `roce_in_a_network_namespace` (ignored, root; iproute2 6.19, Linux 6.8, 2026-12-28): IPv4 and IPv6 set up with nothing left to do after, a peer's new MAC, a departed peer, a link down and up, adoption of a `/24` and an unmarked entry, and off, leaving another manager's entry. **On two HGX hosts** (Ubuntu 24.04, a bond under a Linux bridge under OVS, OVN on; `299c95d5`, 2026-12-31), with netd pointed at NVIDIA's `ip` by hand: RoCE set and turned off on an uplink that was there, with nothing else on the host changed; peers in 10 s; RDMA write and read (4 KiB: 3.0 and 3.9 µs) and RDMA CM; RDMA at 2 Gb/s through a netd restart; a control plane restart; an entry deleted by hand back in 18 s; hyperstor moving its sessions to the RoCE addresses. A few packets were lost at 2 Gb/s, with PFC off. Not yet: `dcb` on a real NIC, a link drop, a reboot, a third host, full rate |

A NIC's MAC is unique on its network (§11), at create, edit and attach,
and in the cluster IPAM (14-clustering.md §11.4): unit tests in
`ipam.rs`, `store/mod.rs` and `state.rs`, API test
`a_mac_is_unique_on_its_network` in `network_tests.rs`. Not run on a
host yet.

End-to-end tests are `#[ignore]`d in
`crates/glidex-control-plane/tests/functional_tests.rs` and need a root
netd plus, for M6/M8, a fake LAN (two veth pairs into a netns with a
gateway and dnsmasq) — never real NICs.

### Findings from host testing

Each changed the implementation; the sections below already reflect them.

1. **No `set-name` in `network-config`** (§11.5). cloud-init can't rename
   an interface that is already up ("[busy] Error renaming … ens3 to
   eth0"); networkd then waits for an `eth0` that never appears. Matching
   by MAC alone is enough.
2. **Taps get `multi_queue` only with >1 queue pair** (§9). Cloud
   Hypervisor sets `IFF_MULTI_QUEUE` only when `num_queues > 2`, and
   `TUNSETIFF` fails if the flag differs from how the tap was created.
3. **dnsmasq drops privileges** to `nobody`; lease writing works, and its
   files/dirs are `0755`/`0644` so it can re-read the hosts file on
   `SIGHUP` (§7.1).
4. **Stale dnsmasq after an unclean netd exit** kept the gateway's port.
   netd now stops a dnsmasq named by its own pid file whose command line
   uses its own config before starting a new one; restarts back off
   exponentially (2 s … 60 s).
5. **Ubuntu 26.04's plain `openvswitch-switch` includes AF_XDP**
   (`afxdp`, `afxdp-nonpmd`), so combination D needs no source build there.
6. **AF_XDP over veth needs TX checksum offload off on the peer**
   (`ethtool -K <peer> tx off`). Veths leave checksums partial; AF_XDP in
   generic mode forwards the frame as is and guests drop it (`bad udp
   cksum`). Real NICs finish checksums before the wire. Same root cause as
   upstream's "TCP fails on veth in generic mode".
7. **DPDK port types appear only after `init_dpdk`.** The dpdk profile is
   detected from `ovs-vswitchd --version` (`DPDK …` line), not from
   `iface_types` (§6.1).
8. **Ubuntu ships DPDK's ring mempool driver separately**
   (`librte-mempool-ring<abi>`, only *recommended* by `dpdk`). Without it
   every OVS mempool fails with `EINVAL` and vhost-user ports never poll
   (guest: "TX timeout"). The dpdk profile installs with recommends, and
   installs the `librte-mempool-*` packages `dpdk` recommends by name
   (apt skips recommends of already-installed packages). `probe` reports
   `dpdk_mempool_driver`.
9. **DPDK socket memory ≥ 2048 MB.** OVS's default shared mempool is
   262144 mbufs (~600 MB at MTU 1500); size hugepages for OVS *plus*
   hugepage-backed guests. `init_dpdk` now applies changed settings to an
   already-initialized OVS (restart, with confirmation).
   **Jumbo frames:** at MTU 9000 OVS allocates a second fixed 262144-mbuf
   mempool (~2.5 GB) beside the MTU 1500 one, so the installer reserves
   12 GiB of hugepages (6144 2 MiB pages; capped at a third of RAM),
   `dpdk-socket-mem` up to 4096, and warns below 6 GiB. It counts in the
   host's default hugepage size, so a 64K-page aarch64 kernel gets 24
   512 MiB pages (spec/22-host-topology.md H39). With the old 4 GiB pool a second guest's
   vhost-user memory mapping failed (`SET_MEM_TABLE`, ENOMEM).
11. **Throughput tuning (`glidex_ovs::tuning`).** vhost-user VM-to-VM
    speed is decided by five things, all now automatic:
    - *PMD placement:* with no explicit `--pmd-cpu-mask`, one PMD per
      physical core (first hyperthread only) on every NUMA node that has
      hugepages, `ceil(cores/4)` per node (max 4); the first core of node 0
      is reserved for the OS and OVS's other threads (`dpdk-lcore-mask`);
      `isolcpus`/`nohz_full` cores are preferred. `dpdk-socket-mem` is split
      per node (`1024,1024`), so ports on node N get a local mempool.
    - *Userspace TSO:* `other_config:userspace-tso-enable=true` (needs the
      restart `init_dpdk` already does). Without it guests exchange
      MTU-sized frames (`tx_tcp_seg_offload=false` in the interface status).
    - *Queues:* a vhost-user NIC defaults to `min(vCPUs, 4)` queue pairs
      (tap stays 1); a single queue pins the NIC to one PMD.
    - *Ring size:* 1024 descriptors (CH `queue_size`, QEMU
      `rx/tx_queue_size`) instead of 256; 256 shows up as
      `ovs_tx_failure_drops`/`ovs_tx_retries`.
    - *Guest pages:* guests with a vhost-user NIC get hugepage-backed
      memory when the host has 2 MiB pages to spare (free − reserved ≥
      guest RAM + max(25%, 256 MiB)), even if `hugepages` wasn't set.
    Verify with `ovs-appctl dpif-netdev/pmd-rxq-show` (every queue on a PMD
    of its port's NUMA node) and `ovs-vsctl get Interface <port> status`
    (`n_rxq`, `vring_*_size`, `tx_tcp_seg_offload=true`).
10. **vhost-user guests were verified with hugepage-backed memory**
    (`hugepages: true`). memfd-only shared memory was not re-tested after
    fixing (8), so hugepages are the supported setup.
11. **`dhcp_managed` / `active_connections`** are detected from
    systemd-networkd lease files and `ss` (established TCP sessions on the
    NIC's addresses); see §8.4.

Written for Cloud Hypervisor first; QEMU uses the same netd ports (§3a). Facts are from the Cloud Hypervisor
v53 API schema and source (`../ch/cloud-hypervisor`), the Open vSwitch
documentation ([AF_XDP][ovs-afxdp], [DPDK vhost-user][ovs-vhost],
[userspace TSO][ovs-tso], [release FAQ][ovs-releases]) and the Ubuntu
26.04 archive. Items marked **(verify)** must be checked on a real host
during the milestone that uses them.

## 1. Decisions

| # | Topic | Decision |
|---|---|---|
| 1 | Privilege model | A root helper, **`glidex-netd`**, from the first milestone; the control plane runs unprivileged. |
| 2 | NIC IP migration | **In scope**, with confirmation (`confirm: true` / `--force`) and automatic rollback. |
| 3 | Hypervisors | **Cloud Hypervisor and QEMU**, on the same ports (§3, §3a). |
| 4 | Addressing | **DHCP, plus NAT through the host's existing route.** Static addressing is later. |
| 5 | DPDK `vfio-pci` binding | **Re-applied by netd at start**; no udev/`driverctl` rule. |
| 6 | Installing OVS | **`glidex-ovs` installs it**: distro packages by profile. |
| 7 | Read-only access | **Status (`probe`) is available to any local user**; listings and changes need the `glidex` group. |
| 8 | Default NAT subnet | **`10.88.0.0/24`**, or the next free `/24` in `10.88.0.0/16` on collision. |
| 9 | Tap capability | **`cap_net_admin+ep` on `cloud-hypervisor` is acceptable.** |
| 10 | Missing OVS features | **Offer a pinned source build** (OVS 3.7.1 LTS + DPDK 25.11.2, §6.3). |
| 11 | Ports that share a subnet (issue #256) | **netd adds per-port source routes** (a table and a `from` rule per address) for the subnets it is told to (§8.6). Linux picks the outgoing port by destination alone, so without them every reply in the subnet leaves by one port; hyperstor's D216 leaves the rules to the host network's owner, which on a glidex host is netd. |
| 12 | Owning routing rules | **netd marks its rules and routes with its own routing protocol number** and changes or deletes only those (§8.6.3). The host's own addresses aren't glidex's, so a marker on the rule, not on the address, is what keeps the §8.1 invariant. |
| 13 | Keeping them current | **netd re-plans on address changes and at start**, not only when asked (§8.6.4): addresses come and go with links, DHCP and reboots, and a stale rule sends traffic out of a port that has lost its address. |
| 14 | Which subnets (#256) | **Only the subnets named in `netd.json`** (`source_routes.subnets`); every other shared subnet is reported, never changed (§8.6.2). netd changes only what glidex owns (§8.1), and a host may already manage these rules with netplan. |
| 15 | Table numbers (#256) | **A configurable range** (`source_routes.table_range`, default `[4200, 4299]`), one number per interface name, kept in the state database (§8.6.3). A host that already uses those numbers moves the range. |
| 16 | IPv6 (#256) | **In M9 with IPv4**, the same code with `-6` (§8.6.1). The pilot's IPoIB subnets are IPv4, so IPv6 is unit-tested until a host has it. |
| 17 | ARP settings (#256) | **netd sets `arp_ignore=1` and `arp_announce=2` on the ports of managed subnets**, records the values it replaced, and puts them back when a port stops being managed (§8.6.6). `rp_filter` is left as it is: the rules make strict filtering pass. |
| 18 | Port security on host bridges | **Each VM port on a glidex host bridge (`gxbr-*`, node-scoped networks) gets OpenFlow source rules by default** (§9.1). In every mode, the source MAC must be the NIC's MAC. On NAT networks, the source IPv4 address and the ARP sender address must also be the NIC's DHCP reservation; DHCP discovery and requests from `0.0.0.0` pass before the lease. On NAT and isolated networks, a guest can't send from UDP port 67 (act as a DHCP server) or send IPv6 router advertisements. Bridged networks check the MAC only: the LAN's DHCP assigns their addresses, and glidex never learns them. Isolated networks check the MAC only by default. | OVN networks already set `port_security` on each port (14-clustering.md §11.4); host bridges had only the metadata flow (§9). With MACs unique on a network (§11), a port that sends only from its own MAC and address keeps each VM's traffic its own. |
| 19 | Opting a NIC out | **A per-NIC `port_security: false` removes every rule of decision 18 (and 20) from that port**, for router or firewall VMs that forward other hosts' traffic. Setting it is its own Cedar action, `setPortSecurity` (§9.1), separate from `updateVm`. | Such VMs must send from addresses that aren't theirs. Lifting the checks changes what a port may put on a network that other VMs share, so it is a separate permission from editing a VM. |
| 20 | Allowed addresses | **An optional per-NIC `allowed_addresses` list** (IPv4 and IPv6 addresses or CIDRs). Absent, decision 18 applies. Present: on NAT networks, the reservation plus the listed addresses; on isolated and bridged networks, the source IP, the ARP sender and the IPv6 neighbour-discovery target must be in the list. Each entry must fit the network's subnet when it has one, and two VMs' lists may not overlap on one network (as for MACs, §11). Changing the list is part of editing the VM's networks; it needs no `setPortSecurity`. A per-network switch that requires every NIC to have a list is not built; it could be added later. | Gives bridged and isolated networks address checks where glidex knows the addresses, and lets a VM carry a second address (a virtual IP) without lifting all checks. |
| 21 | NAT DHCP range | **`static`**: dnsmasq answers only MACs with a reservation in its hosts file (§10), so it leases nothing to anything else on the bridge. | Every VM port has a reservation from attach; nothing else on a NAT bridge needs an address. Settled from §9.1's open question. |
| 22 | Who lifts port security (decision 19) | **Two actions.** `setPortSecurity` (`network.manage`, tenant-scoped) on the VM (the project, at create) and, for a project network, on the network; `setHostPortSecurity` (`host.network`, host-scoped) on a host network. A base policy refuses `setPortSecurity` on a host network and `setHostPortSecurity` on a project network. A create or attach asks for them when a NIC has `false`; a PATCH when a NIC's value differs from the VM's (the same NIC: same network and MAC; a new NIC: from `true`), so restoring the checks asks too. Cluster networks refuse `false` (`400`): OVN keeps its own port security there. | Every action sits in one marker group (11-security.md §7), so the host side can't share the project side's action. Refusing on cluster networks keeps `false` from looking set where nothing is lifted. |
| 23 | Checking `allowed_addresses` (decision 20) | **On isolated and bridged networks with a list**, IP and ARP sources must be listed; DHCP from `0.0.0.0` passes (a bridged LAN's DHCP); IPv6 sources must be listed, link-local (`fe80::/10`) or `::` (duplicate address detection), and a neighbour advertisement's target listed or link-local. **On NAT networks** entries are IPv4 only and inside the subnet; netd also refuses an entry covering the gateway or another MAC's reservation, and a new reservation passes over addresses another port lists. The API refuses (`422 address_refused`) an entry that overlaps another VM's list on the network or covers another VM's current address there, and checks the NAT subnet where this host's netd has the network (netd checks it again at attach). An empty list is the same as none. Cluster networks refuse a list. | ND and DHCP need link-local and unspecified sources before a guest has its address; a list that could cover another NIC's reservation would let one port send as another. OVN networks have OVN's port security, which these fields don't change. |
| 24 | Which interface carries RoCE (#975) | **The uplink's own interface**, the device netd added to OVS: a Linux bridge, a bond or a NIC (§8.7). `roce` is for `Kernel` uplinks only; `Dpdk` is refused, and `Afxdp` is accepted with a warning. | It is the highest device the RDMA device has GIDs for, and it has the same ARP problem in each of the three layouts, so one rule covers them. A DPDK uplink binds the NIC to `vfio-pci`, which takes away RoCE. AF_XDP hasn't been tried. |
| 25 | Where the RoCE address comes from (#975) | **Configured per host on the uplink** (`roce.address`, `roce.subnet`), not allocated from a range. | The untagged network is the site's, and glidex doesn't manage its addresses: allocating from it risks clashing with addresses the site gave out. hyperstor's endpoints need stable addresses anyway. |
| 26 | Host routes, not a prefix (#975) | **The RoCE address is a `/32` (`/128`) with `noprefixroute`, plus a host route to each peer through the uplink's interface** (§8.7.2). | A prefix shared with the host address on the OVS internal interface gives the subnet two routes. TCP could then leave by the Linux bridge, and OVS would take the replies (§8.6's problem). Host routes send RDMA's route lookup to the GID's netdev and leave all other traffic as it is. |
| 27 | Permanent neighbour entries kept by netd (#975) | **One permanent entry per peer on the uplink's interface**, marked with protocol `glidex` and recorded in `roce`, kept from the peer list (§8.7.3) and restored at start. The kernel's dynamic entries there are replaced; another manager's permanent entries are a conflict unless `roce.adopt`. | ARP replies to that interface go to OVS, so dynamic entries stay `FAILED`. Entries kept by hand in netplan break silently when a MAC changes or a host joins. |
| 28 | Who knows the peers (#975) | **The control plane.** Each node publishes its RoCE address and MAC in `status.roce`, and each node's control plane sends its netd the peers in the same subnet (`ensure_roce_peers`). netd applies the list as the whole set. | netd is a per-host daemon with no cluster view. The node records already replicate, and per node, what each host reports about itself. |
| 29 | The NIC's PFC and trust (#975) | **Optional `roce.dcb`, applied with iproute2's `dcb`** to each physical port under the uplink, set to DCBX host mode first and changed one bond member at a time, with the previous values recorded in `dcb_saved` and put back when cleared (§8.7.4). Only giving DCBX back to the NIC's firmware needs NVIDIA's `mlnx_qos`. | netplan can't set them, and they must match the switch's policy, so glidex applies only what it is given. `dcb` avoids a vendor tool, and recording the values follows §8.6.6. |
| 30 | RoCE on an untagged network at all (#975) | **Supported, as an opt-in uplink setting.** A tagged VLAN remains the preferred layout and needs nothing from glidex. | Some sites carry RoCE only on the hosts' untagged network, and the layout was measured to work with these settings (§8.7). |

## 2. Background

Open vSwitch has two datapaths: **kernel** (`datapath_type=system`, the
`openvswitch` module switches packets between kernel interfaces) and
**userspace** (`datapath_type=netdev`, `ovs-vswitchd` switches packets in
PMD threads; DPDK and AF_XDP live here).

| Side | Port type | What it is |
|---|---|---|
| Host (uplink) | kernel NIC | Plain interface on a `system` bridge. |
| | `afxdp` | NIC keeps its kernel driver; XDP redirects frames to an AF_XDP socket read by OVS. Linux ≥ 5.4, libbpf/libxdp, OVS built `--enable-afxdp`. *Experimental* upstream. `netdev` only. |
| | `dpdk` | NIC rebound to `vfio-pci`, driven by a DPDK PMD. Highest throughput; the NIC leaves the kernel. `netdev` only. |
| VM | `dpdkvhostuserclient` | vhost-user: OVS maps the guest's virtio rings in shared guest memory. Needs OVS with DPDK and a `netdev` bridge. |
| | tap | Kernel tap. Native on `system`; on `netdev` OVS uses syscalls (works without DPDK, much slower). |

AF_XDP is an uplink technology; VMs on an AF_XDP bridge still attach via
tap or vhost-user.

| # | Datapath | Uplink | VM port | OVS needs | Perf |
|---|---|---|---|---|---|
| A | `system` | none (NAT/isolated) or kernel NIC | tap | kernel profile | baseline |
| B | `netdev` | `dpdk` | vhost-user | `dpdk` + `dpdkvhostuserclient` | highest |
| C | `netdev` | `afxdp` | vhost-user | `dpdk`, `dpdkvhostuserclient` **and** `afxdp` | high |
| D | `netdev` | `afxdp` | tap | `afxdp` | low–medium |

Everything else is rejected with `unsupported`.

## 3. Cloud Hypervisor requirements

- **`NetConfig`** (v53): `tap`, `mac`, `mtu`, `num_queues` (2 × queue
  pairs), `queue_size`, `vhost_user`, `vhost_socket`, `vhost_mode`
  (`"Client"` default / `"Server"`), `id`, `offload_tso|ufo|csum`.
- **vhost-user roles are crossed.** With `dpdkvhostuserclient` (the
  non-deprecated type) OVS is the client, so CH must use
  `vhost_mode: "Server"`. OVS reconnects on its own, so port creation
  and VM boot may happen in either order.
- **Shared guest memory** for vhost-user: `MemoryConfig.shared = true`,
  or `hugepages = true` (implies shared).
- **Tap mode needs `CAP_NET_ADMIN` in CH.** `open_tap_rx_q_0` always
  calls `tap.enable()` (`SIOCSIFFLAGS`) and sets MAC/MTU, even on a
  pre-created tap. Per decision 9, `glidex-install` sets
  `cap_net_admin+ep` on the installed binary; replacing the binary drops
  the capability, so the installer re-applies it and `probe` reports it
  missing (`getcap`).
- Hotplug (`vm.add-net`, `vm.remove-device` by `id`) is not used yet.

## 3a. QEMU requirements

`hypervisor/qemu.rs::nic_args` turns each `NicBinding` into a
`-netdev` / `-device` pair (`id = "net<i>"`, device `dev-net<i>`):

- **tap:** `-netdev tap,id=net0,ifname=<tap>,script=no,downscript=no,vhost=on[,queues=<pairs>]`.
  `vhost=on` (in-kernel vhost-net) when `/dev/vhost-net` opens (usually
  the `kvm` group), otherwise `vhost=off` with a warning. QEMU opens the
  tap as its owner (`user <uid>` at creation) and needs no capability:
  netd sets the MTU (`mtu_request`) and brings the tap up (§9).
- **vhost-user:** `-chardev socket,id=chr-net0,path=<sock>,server=on,wait=off`
  plus `-netdev vhost-user,id=net0,chardev=chr-net0[,queues=<pairs>]`. QEMU
  serves the socket, like CH's `vhost_mode: "Server"`; `wait=off` is safe
  because the guest is held with `-S` until `start`.
- **device:** `virtio-net-pci,netdev=net0,id=dev-net0,mac=<mac>[,host_mtu=<mtu>][,mq=on,vectors=<2·pairs+2>]`.
- **Shared guest memory** (any vhost-user NIC, or `hugepages`):
  `-object memory-backend-memfd,id=mem,size=<M>M,share=on[,hugetlb=on]`
  and `-machine q35,memory-backend=mem`.
- `-nodefaults` keeps QEMU from adding its default user-mode NIC: a VM
  with no networks has no NIC, as under CH.

## 4. Components

```
 gxctl / web UI
       │ REST
       ▼
 glidex-control-plane (unprivileged, group "glidex")
       │ NDJSON over /run/glidex/netd.sock     (0660 root:glidex, all ops)
       │           or /run/glidex/netd-ro.sock  (0666, status only; any local user)
       ▼
 glidex-netd (root, systemd)  ──uses──▶  glidex-ovs (library)
       ▼
 ovs-vsctl · ip · nft · sysctl · dnsmasq · sysfs · apt/dnf · source build
```

Repository changes:

| Path | What |
|---|---|
| `crates/glidex-ovs/` | **New library.** All host-network logic; no dependency on other glidex crates. |
| `crates/glidex-netd/` | **New crate** (lib + bin). Daemon: sockets, auth, protocol, state DB, reconciliation, dnsmasq supervision. Depends on `glidex-ovs`. |
| `crates/glidex-netd/src/proto.rs` | Wire types, exported from the `glidex_netd` library target so the control plane shares them. |
| `crates/glidex-control-plane/src/network.rs` | **New.** Networks, attachments, netd client, REST handlers. |
| `crates/glidex-control-plane/src/…` | `models.rs`, `state.rs`, `api.rs`, `cloud_init.rs`, `hypervisor/cloud_hypervisor.rs`, `bin/gxctl.rs` changes (§11–§12). |
| `crates/glidex-install/src/main.rs` | OVS install step, netd unit, group, `setcap` (§13). |
| `crates/glidex-ui/ui/src/pages/Networking.tsx` | **New** page; network picker in `CreateVmForm`. |
| `packaging/glidex-netd.service` | systemd unit (§7.6). |

## 5. `glidex-ovs` library

### 5.1 Modules

| Module | Responsibility |
|---|---|
| `exec.rs` | `Exec` trait, `SystemExec`, `SudoExec` (installer), `RecordingExec` (tests). |
| `vsctl.rs` | Typed `ovs-vsctl` builders; parse `--format=json` table output. |
| `host.rs` | `probe()` → `HostCapabilities`. |
| `install.rs` | Distro detection, package profiles, pinned source build. |
| `bridge.rs` | Bridges. |
| `nic.rs` | ifname ↔ BDF, driver bind/restore, NIC classification. |
| `uplink.rs` | Kernel / AF_XDP / DPDK uplinks. |
| `ipmigrate.rs` | Snapshot, move, verify, roll back host IP config. |
| `nat.rs` | Gateway address, sysctl, nftables table, dnsmasq config files, subnet selection. |
| `vm_port.rs` | Tap and vhost-user VM ports. |
| `reconcile.rs` | Diff desired vs actual, produce and apply a plan. |
| `names.rs` | Deterministic MAC/port/socket names and length checks. |

### 5.2 `Exec`

```rust
pub struct Cmd { pub program: Program, pub args: Vec<String>, pub stdin: Option<Vec<u8>>, pub timeout: Duration }
pub struct Output { pub status: i32, pub stdout: Vec<u8>, pub stderr: Vec<u8> }

pub trait Exec: Send + Sync {
    fn run(&self, cmd: &Cmd) -> Result<Output, OvsError>;                   // never via a shell
    fn read_file(&self, path: &Path) -> Result<String, OvsError>;            // sysfs, /etc/os-release
    fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), OvsError>;  // sysfs, config files
}
```

`Program` is an enum of the only programs netd ever runs (`OvsVsctl`,
`OvsAppctl`, `Ip`, `Nft`, `Sysctl`, `AptGet`, `Dnf`,
`UpdateAlternatives`, `Getcap`, `Systemctl`, `Tar`, `Meson`, `Ninja`,
`Make`, `Configure`), so no request can name a program. Arguments are a
vector, never a shell string. `OvsVsctl` resolves to `ovs_bin_dir`
(`/usr/bin`, or the source-build prefix, §6.3).

### 5.3 Core types

```rust
pub enum Datapath { System, Netdev }
pub struct BridgeSpec { pub name: String, pub datapath: Datapath, pub mtu: Option<u16>, pub adopt: bool,
                       pub isolated: bool } // isolated network: fenced off from the host (11-security.md §8.4)

pub enum UplinkKind {
    Kernel { ifname: String },
    Afxdp  { ifname: String, xdp_mode: XdpMode, n_rxq: u16 },
    Dpdk   { pci: String, n_rxq: u16 },
}
pub enum XdpMode { BestEffort, Native, NativeWithZerocopy, Generic }
pub struct UplinkSpec { pub name: String, pub bridge: String, pub kind: UplinkKind, pub migrate_ip: bool,
                       pub roce: Option<RoceSpec> } // §8.7.1; Kernel only

pub struct NatSpec {
    pub bridge: String,
    pub subnet: Option<Ipv4Net>,         // None: pick per decision 8
    pub dns: bool,                       // default true
}
pub struct NatState { pub subnet: Ipv4Net, pub gateway: Ipv4Addr, pub pool: (Ipv4Addr, Ipv4Addr), pub dnsmasq_running: bool }

pub enum VmPortKind { Tap, VhostUser }
pub struct VmPortSpec {
    pub bridge: String, pub vm_id: String, pub nic_index: u8,
    pub kind: VmPortKind, pub mac: String,
    pub vlan: Option<u16>, pub mtu: Option<u16>, pub queue_pairs: u8,
}
pub enum VmPortBinding {
    Tap { ifname: String },
    VhostUser { socket: PathBuf },       // CH is the vhost-user server
}
```

All types are `serde` (de)serializable and double as protocol payloads
(§7.3). Validation (lengths, ranges, names `[a-z0-9-]`, MAC unicast,
`queue_pairs` 1–8, VLAN 1–4094) happens in netd before any command runs.
The tap owner uid is **not** in `VmPortSpec`: netd takes it from the
connection's `SO_PEERCRED`.

### 5.4 `HostCapabilities` (`probe`)

| Field | Source |
|---|---|
| `ovs_installed`, `ovs_version`, `install_method` (`distro`/`source`) | `ovs-vsctl --version`; netd install record |
| `ovs_running` | `ovs-vsctl --timeout=2 show` succeeds |
| `iface_types`, `datapath_types`, `dpdk_initialized` | `ovs-vsctl get Open_vSwitch . <column>` |
| `hugepages` (per size: total/free) | `/sys/kernel/mm/hugepages/*/` |
| `iommu` | `/sys/kernel/iommu_groups` non-empty |
| `ch_net_admin` | `getcap <cloud-hypervisor>` contains `cap_net_admin` |
| `dnsmasq`, `nft` | binary present |
| `firewall` | `ufw` / `firewalld` active |
| `network_manager` | `systemd-networkd` / `NetworkManager` active |
| `combinations` | which of A–D are possible now, and what's missing for the rest |

`probe` returns host facts only, no glidex objects, which is why it is
safe to expose to every local user (decision 7).

### 5.5 Errors

```rust
pub enum OvsError {
    InvalidArgument(String),
    NotFound(String),
    NotOwned(String),                              // exists but not tagged by glidex
    Conflict(String),                              // in use / name taken
    ConfirmationRequired { impact: String },       // re-send with confirm
    Unsupported { missing: Vec<String> },          // e.g. ["afxdp"]
    HostInterfaceInUse { ifname: String, reasons: Vec<String> },
    MigrationRolledBack { reason: String },
    CommandFailed { program: String, status: i32, stderr_tail: String },
    Io(String),
}
```

Each variant maps to a protocol error code (§7.3) and REST status
(§11.3).

## 6. Installing Open vSwitch

### 6.1 Profiles (distro packages)

| Profile | Ubuntu / Debian | Fedora / RHEL family |
|---|---|---|
| `kernel` | `openvswitch-switch` | `openvswitch` **(verify)** |
| `dpdk` | `openvswitch-switch-dpdk`; `update-alternatives --set ovs-vswitchd /usr/lib/openvswitch-switch-dpdk/ovs-vswitchd-dpdk` | `openvswitch` with DPDK **(verify)** |

Both also install `dnsmasq-base` (Fedora: `dnsmasq`) and `nftables`.
Distro detection reads `ID`/`ID_LIKE` from `/etc/os-release`; other
distros get `Unsupported { missing: ["distro:<id>"] }` for packages and
may use the source build.

On Ubuntu 26.04 (this host) both packages are OVS 3.7.1;
`openvswitch-switch` depends on `libbpf1` and `libxdp1`, suggesting
AF_XDP is built in, and `-dpdk` depends on the DPDK 26 libraries. After
installing, `install_ovs` re-runs `probe` and fails with `Unsupported`
if the features the profile promises aren't in `iface_types`.

### 6.2 Policy

- **Minimum OVS 3.0.** Older versions are reported, not worked around.
- **Idempotent, no downgrades.** If OVS already meets the minimum and
  has the needed features, `install_ovs` changes nothing and returns
  `{"changed": false}`. `kernel` → `dpdk` adds the package and flips the
  alternative; nothing is ever removed.
- **Restart impact.** If `ovs-vswitchd` is running with any bridges,
  installing, switching profile, `init_dpdk` or `deinit_dpdk` returns
  `ConfirmationRequired` listing every bridge (glidex-owned or not).
- **Back to the kernel profile.** The packages stay, but the `kernel`
  profile runs no DPDK: `deinit_dpdk` removes what `init_dpdk` set
  (`dpdk-init`, `dpdk-socket-mem`, `dpdk-lcore-mask`, `pmd-cpu-mask`,
  `pmd-auto-lb`, `userspace-tso-enable`) and restarts `ovs-vswitchd`,
  since DPDK can't be stopped in a running one. It is refused while a
  DPDK port exists (`dpdk`, `dpdkvhostuser`, `dpdkvhostuserclient`: a
  vhost-user VM NIC or DPDK uplink would stop working). With DPDK off,
  `br-int`'s `auto` datapath is `system` again (14-clustering.md §11.6),
  and glidex moves it at its next OVN round (not while VM ports are on
  it). `glidex-install` with the
  kernel profile (the default) does this when it finds DPDK on, once
  allowed to restart OVS (`--allow-ovs-restart`); the hugepages the dpdk
  profile reserved are kept unless `--release-hugepages`, which puts
  `vm.nr_hugepages` back to its value before glidex (else 0).
- Non-interactive (`DEBIAN_FRONTEND=noninteractive apt-get -y`), 30 min
  timeout; stdout/stderr tails returned in `InstallReport`.

### 6.3 Pinned source build (decision 10)

Offered when the distro package lacks a feature a requested combination
needs (typically `afxdp`, or `dpdkvhostuserclient` without a DPDK
package), or the distro is unsupported. Always requires `confirm: true`.

Pinned in `install.rs`. OVS 3.7.x is the current LTS, and the OVS
release FAQ pairs it with DPDK 25.11.2:

| Component | Version | URL | sha256 |
|---|---|---|---|
| Open vSwitch | 3.7.1 | `https://www.openvswitch.org/releases/openvswitch-3.7.1.tar.gz` | `b8936c2e95a024d37123536ca843648bc2f1d2520921f991dd3d06248859b70f` |
| DPDK | 25.11.2 | `https://fast.dpdk.org/rel/dpdk-25.11.2.tar.xz` | `418bfe3212640ee95a1cb10af6ed360cad2387686fe2721f8a3a9cd02d5ef4f2` |

The checksums were computed from the published tarballs; a mismatch
aborts before anything is extracted. The DPDK tarball unpacks to
`dpdk-stable-25.11.2/`.

Steps (in `/var/lib/glidex/build/`, removed on success):

1. Install build dependencies (Ubuntu: `build-essential autoconf
   automake libtool pkg-config python3 python3-pyelftools meson
   ninja-build libnuma-dev libssl-dev libcap-ng-dev libbpf-dev
   libxdp-dev`).
2. DPDK: `meson setup build --prefix=/opt/glidex/dpdk-25.11.2` →
   `ninja -C build` → `ninja -C build install`.
3. OVS: `./configure --prefix=/opt/glidex/ovs-3.7.1 --localstatedir=/var
   --sysconfdir=/etc --enable-afxdp --with-dpdk=shared`, with
   `PKG_CONFIG_PATH` at the DPDK prefix → `make -j$(nproc)` →
   `make install`.
4. Install glidex-owned units `glidex-ovsdb-server.service` and
   `glidex-ovs-vswitchd.service` (running `ovs-ctl` from the prefix, with
   `LD_LIBRARY_PATH` for DPDK); enable and start them.
5. Record `{method: source, ovs: 3.7.1, dpdk: 25.11.2, prefix}`; set
   `ovs_bin_dir` to `/opt/glidex/ovs-3.7.1/bin`.

A distro OVS and the source build can't run at once (same OVSDB and
sockets under `/var/run/openvswitch`). If the distro service is active,
the confirmation impact says it will be **stopped and disabled** (not
uninstalled), and `install_ovs` does that before step 4. Bumping the
pins means updating both versions and checksums together, following the
release FAQ's pairing.

## 7. `glidex-netd`

### 7.1 Files and paths

| Path | Owner / mode | Content |
|---|---|---|
| `/run/glidex/netd.sock` | `root:glidex 0660` | full socket |
| `/run/glidex/netd-admin.sock` | `root:glidex-admin 0660` | full socket for the admin group; bound only if that group exists, removed otherwise |
| `/run/glidex/netd-ro.sock` | `root:root 0666` | status-only socket (decision 7) |
| `/run/glidex/vhost/` | `root:glidex 2770` | vhost-user sockets, created by CH |
| `/run/glidex/dnsmasq/` | `root:root 0755` | per-NAT `*.conf`, `*.hosts`, `*.pid` (readable by dnsmasq after it drops to `nobody`) |
| `/var/lib/glidex/netd.db` | `root:root 0600` | ReDB state (§7.4) |
| `/var/lib/glidex/dnsmasq/` | `root:root 0755` | lease files |
| `/etc/glidex/netd.json` | `root:root 0644` | optional config (§7.5) |

### 7.2 Authorization

- The **full socket** is reachable only by `root` and `glidex` members
  (filesystem permissions). On accept netd also reads `SO_PEERCRED` and
  checks the uid is 0 or its groups (`getgrouplist`) include `glidex`;
  otherwise it closes the connection. The uid becomes the tap owner for
  VM ports created on that connection.
- The **admin socket** (`netd-admin.sock`) is the same for the admin
  group (`admin_group`, default `glidex-admin`), so break-glass
  administrators reach netd without joining `glidex` (11-security.md §4).
  It is bound only when the group exists.
- **Per-op policy** (11-security.md §8.1), on both full sockets after the
  accept check: `policy` in `netd.json` maps a group name to the ops its
  members may send: op wire names (`release_vm`), `*`, or a prefix glob
  with a trailing `*` (`list_*`; a `*` anywhere else matches nothing and
  is warned about at startup). A request is allowed if the peer is root,
  or any policy group it belongs to (primary or supplementary, resolved
  once per connection) has a matching entry; otherwise it gets
  `permission_denied`. `hello` and `probe` are always allowed (the
  status socket serves them to anyone). Default:
  `{"glidex": ["*"], "glidex-admin": ["*"]}` (with `group` and
  `admin_group` substituted when renamed). Groups that don't exist
  grant nothing.
- **Ownership:** `detach_vm_port` and `release_vm` compare each stored
  port's `owner_uid` with the peer uid and return `not_owned` on a
  mismatch; root is exempt. `release_vm` checks every port before
  detaching any. A port with no record has no owner to check (detach
  stays idempotent). `sync_vms` is not owner-scoped: it reconciles the
  host, and is how ports left by an earlier control-plane uid are
  removed. NAT reservations carry no owner.
- The **status socket** accepts any local user but only `hello` and
  `probe`; anything else returns `permission_denied`.
- Every mutating request is logged to the journal: peer uid, op,
  arguments, and the request's `on_behalf_of` (or `-`). Arguments that
  are secrets are written as `[REDACTED]`: the OVN chassis and central
  ops carry the node's private key (`*_pem` fields), and fields named
  `token`, `password`, `secret` or `private_key` are left out too.
  Denied requests are logged with uid and op.

### 7.3 Protocol

Newline-delimited JSON, UTF-8, max 1 MiB per line, one request in flight
per connection. The first message must be `hello`.

```json
{"id": 1, "op": "hello", "args": {"protocol": 1}}
{"id": 1, "ok": {"protocol": 1, "netd_version": "0.0.8"}}

{"id": 2, "op": "attach_vm_port", "args": {"bridge": "gxbr-nat", "vm_id": "…", "nic_index": 0, "kind": "tap", "mac": "02:5a:1c:9e:44:00", "queue_pairs": 1}}
{"id": 2, "ok": {"binding": {"tap": {"ifname": "gx1a2b3c4d-0"}}, "ipv4": "10.88.0.2"}}

{"id": 3, "op": "install_ovs", "args": {"profile": "dpdk", "confirm": false}}
{"id": 3, "error": {"code": "confirmation_required", "message": "…", "details": {"impact": "ovs-vswitchd will restart; bridges affected: br-int, gxbr-nat"}}}

{"id": 4, "op": "release_vm", "args": {"vm_id": "…"}, "on_behalf_of": {"user": "alice", "project": "default", "request_id": "…"}}
{"id": 4, "ok": null}
```

Any request may carry a top-level `on_behalf_of`: `user` (required
when present), `project` and `request_id` (optional). It is the
caller's claim about who it acts for (11-security.md §8.3): netd logs it
and never uses it for authorization. Absent fields are omitted, so old
clients and old netds are unaffected. `glidex_netd::client::Client`
sends it with `call_as` / `call_value_as`; `call` sends none.

| Op | Socket | Args → result |
|---|---|---|
| `hello` | all | `{protocol}` → versions |
| `probe` | all | – → `HostCapabilities` |
| `list_bridges` · `list_uplinks` · `list_nat` · `list_vm_ports` | full | – → records with live state |
| `nat_counters` | full (never the status socket) | – → the `inet glidex_meter` counters for the current NAT state: per network and per reserved MAC, `dir` `in`/`out`, bytes (L2-normalized: + 14 × packets), packets and object `handle`. Read-only. netd keeps the table in line with reservations on `ensure_nat`, `delete_nat`, attach and `release_vm`, always incrementally ([13-metering.md §5.5](13-metering.md#55-nat-external-counters-inet-glidex_meter), D14). A failure there is logged and never fails the networking operation. |
| `port_stats` | full (never the status socket) | – → per glidex bridge, every port's `role` (`vm`/`uplink`/`gateway`/`other`), VLAN `tag`, VM id and NIC, and OVS `rx`/`tx` bytes, packets and drops as OVS reports them. The `gateway` (internal) port is in the host's view ([13-metering.md §5.4](13-metering.md#54-network-bridge-port-counters)). Read-only. |
| `install_ovs` | full | `{profile, source_build, confirm}` → `InstallReport` |
| `init_dpdk` | full | `{socket_mem, pmd_cpu_mask, confirm}` → – |
| `ensure_bridge` · `delete_bridge` | full | `BridgeSpec` · `{name}` |
| `ensure_uplink` | full | `{spec: UplinkSpec, confirm}` → `UplinkResult {record, phase: active\|pending_commit, live, classification}` |
| `commit_uplink` | full | `{bridge, name, token}` → `UplinkResult` |
| `delete_uplink` | full | `{bridge, name}` |
| `ensure_nat` · `delete_nat` | full | `NatSpec` · `{bridge}` → `NatState` |
| `attach_vm_port` · `detach_vm_port` | full | `VmPortSpec` · `{vm_id, nic_index}` → binding (+ `ipv4` on NAT) |
| `device_holders` | full, read-only | `{groups}` → for each IOMMU group some process has open, the processes (`pid`, `uid`, `comm`), from every process's open files (22-host-topology.md §5.1) |
| `acs_above` | full, read-only | `{addresses}` → `{off: [{address, off}], failed}`: the root ports and switch downstream ports above these devices whose ACS supports and has off any of `source_validation`, `request_redirect`, `completion_redirect`, `upstream_forwarding`, read from their configuration space (22-host-topology.md H30) |
| `prepare_device` · `release_device` · `list_prepared_devices` | full | `{address}` → the IOMMU group bound to vfio-pci, with the drivers it had · `{address}` · the prepared groups (22-host-topology.md §5.3) |
| `set_sriov_vfs` | full | `{address, vfs}` → `{address, total, enabled, vfs, changed}`: the PF's `sriov_numvfs` set (through 0 when it had some); refused for an OVS-DPDK uplink or more than `sriov_totalvfs`; prepared groups of the VFs a change removes are forgotten (22-host-topology.md §10.1) |
| `release_vm` | full | `{vm_id}` → – (VM deleted: detach ports, free NAT reservations) |
| `list_source_routes` | full, read-only | – → per shared subnet: its ports, addresses, the table and rule of each, whether it is managed, conflicts, and each port's ARP and `rp_filter` settings (§8.6.5) |
| `sync_vms` | full | `{running: [vm_id]}` → `ReconcileReport` |
| `ensure_roce_peers` | full | `{bridge, uplink, peers: [{node, address, mac}]}` → the uplink's `UplinkResult`, with its RoCE report (§8.7.3, §8.7.6); the list replaces the set |

"full" means both full sockets (`netd.sock`, `netd-admin.sock`), subject
to the policy (§7.2).

Error codes: `invalid_argument`, `not_found`, `not_owned`, `conflict`,
`confirmation_required`, `unsupported`, `host_interface_in_use`,
`migration_rolled_back`, `command_failed`, `permission_denied`,
`protocol_error`, `internal`.

Client timeouts: `install_ovs` 45 min, `ensure_uplink` 90 s (covers the
commit window), everything else 30 s.

### 7.4 State database

ReDB tables with JSON values:

| Table | Key | Value |
|---|---|---|
| `meta` | `install` | `{method, profile, ovs, dpdk?, prefix?, at}` |
| `meta` | `ip_forward_set_by_glidex` | bool |
| `bridges` | name | `BridgeSpec` |
| `uplinks` | `bridge/name` | `UplinkSpec` + `orig_driver?`, `ip_snapshot?`, `pending: {token, deadline}?` |
| `nat` | bridge | `NatState` + `dns` + `reservations: {mac → ip}` |
| `vm_ports` | `vm_id/nic` | `VmPortSpec` + port name, binding, `ipv4?`, owner uid |
| `source_tables` | ifname | the routing table number given to the port (§8.6.3) |
| `arp_saved` | ifname | the `arp_ignore` and `arp_announce` the port had before netd set them (§8.6.6) |
| `roce` | `bridge/uplink` | the address netd added, the peers it was given (node, address, MAC), and the routes and neighbour entries it made for them (§8.7.2, §8.7.3) |
| `dcb_saved` | physical port | the uplink it was set for, and the DCBX mode, PFC, trust, DSCP mappings and link pause; whether netd may have set the port down for a change the port had before netd set them (§8.7.4) |

### 7.5 Configuration (`/etc/glidex/netd.json`, optional)

```json
{ "group": "glidex", "commit_window_secs": 60, "gateway_check_secs": 20,
  "nat_supernet": "10.88.0.0/16", "log_level": "info",
  "admin_group": "glidex-admin",
  "policy": { "glidex": ["*"], "glidex-admin": ["*"] } }
```

All keys are optional; the values above are the defaults. `policy`
replaces the default as a whole (§7.2), e.g. to stop the control plane
from installing packages:
`{"glidex": ["list_*", "ensure_*", "delete_*", "commit_uplink", "attach_vm_port", "detach_vm_port", "release_vm", "sync_vms"], "glidex-admin": ["*"]}`.
A missing file means defaults; a file that can't be read or parsed stops
netd at startup, so a typo never silently restores the default policy.
The effective policy is logged at startup.

### 7.6 systemd units (`packaging/`)

`glidex-netd.service` (root):

```ini
[Unit]
Wants=network-online.target openvswitch-switch.service openvswitch.service glidex-ovs-vswitchd.service
After=network-online.target openvswitch-switch.service openvswitch.service ovs-vswitchd.service glidex-ovs-vswitchd.service
Before=glidex-control-plane.service

[Service]
Type=notify              # READY=1 after reconciliation + sockets bound (glidex_netd::sd)
ExecStart=/usr/local/bin/glidex-netd
RuntimeDirectory=glidex
RuntimeDirectoryMode=0755
# vhost-user sockets of running VMs live under /run/glidex/vhost. They
# must survive a netd restart, or OVS can never reconnect to those VMs.
RuntimeDirectoryPreserve=yes
StateDirectory=glidex
Restart=on-failure
TimeoutStartSec=180
ProtectHome=yes
# No CapabilityBoundingSet: install_ovs runs apt/dnf maintainer scripts.

[Install]
WantedBy=multi-user.target
```

`glidex-control-plane.service.in` is rendered by `glidex-install` for the
installing user (`User=`, `HOME`, `SupplementaryGroups=kvm glidex`,
`Wants=`/`After=glidex-netd.service`). Boot order and rationale:
[05-installer.md](05-installer.md#boot-sequence-systemd).

### 7.7 Startup and reconciliation

At start netd loads config and state, creates the socket and runtime
directories, runs `probe`, then **reconciles**:

1. **Bridges/uplinks:** re-create missing glidex bridges and uplinks;
   repair `datapath_type`, `n_rxq`, `mtu`; **re-bind DPDK NICs to
   `vfio-pci`** (decision 5); **re-apply IP migrations** from the stored
   snapshot (a reboot puts the host's own config back on the NIC).
2. **NAT:** gateway address, `ip_forward`, the `inet glidex` table
   (replaced atomically with `nft -f`), `GLIDEX-FORWARD` where iptables
   drops forwarded traffic, dnsmasq processes.
3. **Source routes** (§8.6): plan from the addresses as they are now,
   add what is missing, remove netd's rules for addresses that are gone.
   **RoCE** (§8.7.5): restore each `roce` uplink's address, peer routes,
   neighbour entries and DCB settings from the state database.
4. **VM ports:** kept until the control plane calls `sync_vms`; then
   ports whose VM isn't in `running` are detached (port, tap, socket).
   `running` is every VM that **owns ports** — whose `status.nics` is
   non-empty — not every VM that is running right now (D16,
   [12-reconciliation.md](12-reconciliation.md#94-startup-order)): a VM keeps
   its tap and NAT address while it crash-restarts, and an adopted VM is
   never cut off.
5. **Orphans:** glidex-tagged objects with no record are reported in
   `ReconcileReport`, never deleted.

**Invariant.** The control plane sends `sync_vms` only after it has
observed (and adopted) every VM at startup (`controller/startup.rs`),
and again whenever netd has restarted, always with the same set
(`sync_netd_ports`). A restart is noticed on the resync tick: the
identity (device, inode) of `netd.sock` changed since the last sync.
The call holds the VM controller's ports lock, so it never races a
reconcile that is recording and attaching a port. It is not sent at all
while no VM of this control plane uses networks (no `networks` in any
spec, no `status.nics`): netd's sync is host-wide, and a control plane
with nothing to keep must not drop another's ports (a scratch instance
next to the real one). Why: a `sync_vms` sent before adoption would
detach the ports of VMs that kept running through a control-plane
restart.

## 8. Bridges, uplinks and IP migration

### 8.1 Ownership

| Object | Marker |
|---|---|
| OVS bridge / port / interface | `external_ids:glidex-owner=glidex` plus `glidex-role` (`bridge`/`uplink`/`vm`), `glidex-vm-id`, `glidex-nic`, `glidex-uplink`, `glidex-orig-driver` |
| nftables | only table `inet glidex` |
| iptables | only chain `GLIDEX-FORWARD` and its jump from `DOCKER-USER`/`FORWARD` |
| dnsmasq | only processes whose pid files are in `/run/glidex/dnsmasq/` |
| taps | `gx` prefix **and** a `vm_ports` record |
| routing rules and routes | protocol `glidex` (§8.6.3) |
| RoCE addresses and neighbour entries | protocol `glidex` **and** a `roce` record (§8.7.2) |

**Invariant:** netd modifies or deletes only marked objects. An untagged
existing bridge name → `not_owned`, unless `adopt: true` (adds tags,
changes nothing else).

### 8.2 Bridges

- `ensure_bridge`: `ovs-vsctl --may-exist add-br <n> -- set Bridge <n>
  datapath_type=<system|netdev> external_ids:glidex-owner=glidex
  external_ids:glidex-role=bridge` (+ `mtu_request` on the internal
  interface). `Netdev` requires `dpdk_initialized` or `afxdp` in
  `iface_types`.
- Names: `[a-z0-9-]`, ≤ 15 chars (the bridge is also a kernel interface).
- `delete_bridge`: `conflict` while it has uplinks, NAT, or VM ports.

### 8.3 Uplinks

| Kind | Commands |
|---|---|
| `Kernel` | `add-port <br> <ifname>` + tags |
| `Afxdp` | `add-port <br> <ifname> -- set Interface <ifname> type=afxdp options:xdp-mode=<mode> options:n_rxq=<n>` + tags |
| `Dpdk` | read `/sys/bus/pci/devices/<bdf>/driver` → record; write `vfio-pci` to `driver_override`; write `<bdf>` to `driver/unbind`, then to `/sys/bus/pci/drivers_probe`; `add-port <br> <name> -- set Interface <name> type=dpdk options:dpdk-devargs=<bdf> options:n_rxq=<n>` + tags |

`delete_uplink` reverses; for DPDK it clears `driver_override` (writes
`\n`) and re-probes so the recorded driver binds again. `UplinkState`
reports `Interface.error`, `link_state`, and for AF_XDP the effective
XDP mode **(verify** which `ovs-appctl` command reports it**)**, since
`best-effort` may fall back to generic.

**VFIO conflict:** the control plane asks `list_uplinks` for DPDK BDFs
and refuses `attach_device` for them (`409`); `GET /pci-devices` marks
them `in_use: "ovs uplink <name>"`.

### 8.4 NIC classification

Before any uplink, `nic.rs` classifies the NIC:

| Reason | Check |
|---|---|
| `has_addresses` | `ip -j addr show dev <if>` lists global addresses |
| `default_route` | `ip -j route show default` uses `<if>` |
| `active_connections` | an established TCP connection (`ss -Htn state established`) uses one of the NIC's addresses — e.g. the SSH session running the CLI |
| `dhcp_managed` | systemd-networkd has a lease file for the NIC (`/run/systemd/netif/leases/<ifindex>`); NetworkManager is not detected **(verify)** |

No reasons → proceed. Any reason → `host_interface_in_use` with the
list, unless `migrate_ip: true` **and** `confirm: true`.

### 8.5 IP migration (decision 2)

1. Snapshot addresses and routes of `<if>` (`ip -j addr`, `ip -j route
   show dev <if>`, plus the default route) into the uplink record.
2. Add the port (§8.3). Move each address to the bridge's internal
   interface (`ip addr del … dev <if>`, `ip addr add … dev <br>`), bring
   `<br>` up, and re-add routes with `dev <br>`.
3. **Gateway check:** if there was a default gateway, a neighbour probe
   on `<br>` must succeed within `gateway_check_secs` (20 s) **(verify**
   the exact `ip neigh` probe mechanism**)**. Failure → roll back,
   return `migration_rolled_back`.
4. Return `UplinkState { state: pending_commit, token, deadline }`. The
   caller must `commit_uplink` with the token within
   `commit_window_secs` (60 s). `gxctl` and the UI do this automatically
   once a fresh `GET /health` through the API succeeds. No commit →
   roll back.
5. **Rollback** restores exactly the snapshot, deletes the port, and for
   DPDK re-binds the recorded driver.

Limits, returned in `UplinkState.warnings`:

- **Runtime only.** netplan/networkd or NetworkManager re-applies the
  NIC's config at boot; netd re-runs the migration at start (§7.7).
  Persistent netplan/NetworkManager changes are out of scope.
- **DHCP-managed NICs:** the lease client stays on the NIC, so the
  migrated address lasts only until lease expiry **(verify)**. Refused
  unless the request also says `accept_dhcp: true` (CLI `--accept-dhcp`,
  a checkbox in the UI); then allowed with a warning.

**Re-applying at start, safely.** netd's start-up (§7.7) moves a
committed migration again with the first setup's check: if moving the
address fails, or the default gateway doesn't answer through the bridge
within `gateway_check_secs`, it restores the NIC's snapshot (address,
routes), takes the NIC off the bridge, and keeps the record with
`boot_rollback: {at, reason}`. The host stays reachable on its own
address; what used the bridge (bridged and provider networks, an OVN
edge there) is out until an administrator re-applies it
(`POST /ovs/bridges/{b}/uplinks/{u}/reapply`, op
`ensure_uplink_reapply`: a fresh snapshot, the gateway check and a commit
window, as when first added) or deletes it. Later starts leave a held
uplink alone. Verified end to end on the nested cluster: a host's only
NIC moved onto a bridge through the agent's web UI, the host rebooted,
and came back reachable with the address re-applied.

### 8.6 Source routes for ports that share a subnet (decisions 11–17)

**The problem** (issue #256). When several ports of a host have
addresses in one subnet (an HGX host's eight IPoIB ports, say), the main
table has one route to the subnet per port, and the kernel uses the
first. Traffic from any of those addresses leaves by that one port, so
the others carry nothing outbound. With strict reverse-path filtering
(`rp_filter` 1), a packet arriving on another port fails the check and
the connection fails. hyperstor's storage endpoints bind these addresses
(its `spec/26-networks.md` §29.5); `hyperstor-install check` warns about
an endpoint without a rule, and its D216 leaves the rules to netd.
On the HGX host's IPoIB ports (Linux 6.8) made strict, a ping from an address
without its rule left by the main table's port and every reply, arriving
on the address's own port, was dropped (the kernel's
`IPReversePathFilter` counter rose by one per reply); with the rules,
none was (§0). The kernel filters by the higher of `conf/all` and the
port's own value: a port at 2 stays loose even with `all` at 1, which is
why the namespace test first saw no drop (`all` 1, ports inheriting the
host's 2). It now sets `all` 0 and its ports 1, and checks the drop.
Any service that binds one of those addresses has the same problem.

These ports aren't OVS uplinks: netd adds nothing to OVS here. It
writes routing tables and rules, through `ip`, and two ARP settings per
port (§8.6.6).

#### 8.6.1 What netd adds

For each **managed subnet** (§8.6.2), each port with an address in it,
and each such address `A` on port `P`:

```
ip route replace <subnet> dev P src A table T(P) proto glidex
ip rule add from A lookup T(P) priority <rule_priority> protocol glidex
```

IPv6 addresses get the same with `ip -6` (decision 16).

`T(P)` is the port's table (§8.6.3). The table has only the subnet's
route: traffic from `A` to anywhere else falls through to the main
table, as it does today. The rule's `from A` also makes the reverse-path
check pass: the kernel checks a packet arriving on `P` for `A` against
`T(P)`, which routes the sender back out of `P`.

A subnet with a single port needs nothing and gets nothing. An address
that moves to a bridge (IP migration, §8.5) is planned on the bridge,
since netd plans from the addresses as they are.

#### 8.6.2 Which subnets

`netd.json` (§7.5) gets `source_routes`:

```json
{ "source_routes": { "subnets": ["10.40.0.0/16"], "rule_priority": 1000,
                     "table_range": [4200, 4299] } }
```

- `subnets`: the subnets netd manages, IPv4 or IPv6 (decision 14). Empty,
  the default, means none: netd only reports (§8.6.5).
- `rule_priority`: the rules' priority, before `main` (32766); default
  1000, which is ahead of Tailscale's (5210–5270). It must
  not be a priority the host's own rules use; netd refuses to start
  with one in use by a rule that isn't its own.
- `table_range`: the routing table numbers netd may give ports,
  inclusive (decision 15). Default `[4200, 4299]`. It must stay clear
  of 253–255 (`default`, `main`, `local`); netd refuses to start
  otherwise. A port whose table falls outside a changed range gets a
  new number on the next pass.

#### 8.6.3 Ownership and table numbers

- **Marker.** Every route and rule netd adds carries protocol `glidex`.
  This is a fixed number the installer names in
  `/etc/iproute2/rt_protos.d/glidex.conf`, chosen from those iproute2
  doesn't assign; the task picks it. netd changes and deletes only
  routes and rules with that protocol (the §8.1 invariant). `ip rule`
  has carried a protocol since Linux 4.17.
- **Tables.** Each port gets a number from `table_range`, kept by
  interface name in `source_tables` (§7.4) so it survives reboots.
  Interface indexes can change across a reboot, so they aren't used. A
  number already holding routes that aren't netd's is skipped. A full
  range is reported, and the ports left over get no rules.
- **Conflicts.** If an address already has a `from` rule that isn't
  netd's (netplan's `routing-policy`, NetworkManager, a hand-made one),
  netd leaves the address alone and reports the conflict. It doesn't
  fight another manager.

#### 8.6.4 Keeping them current

- **At start**, as a reconcile step (§7.7 step 3).
- **On address changes:** netd listens for rtnetlink address events
  (`RTMGRP_IPV4_IFADDR` and `RTMGRP_IPV6_IFADDR`) and
  re-plans. A short debounce (1 s) makes a burst of changes one pass.
- **Every 60 s** as well, to catch an event missed while netd was busy.

A pass computes the wanted rules and routes from the current addresses,
then adds what is missing and deletes netd's own that aren't wanted:
those whose address is gone or whose subnet is no longer managed.
Removing a subnet from `source_routes.subnets` and restarting netd
therefore removes its rules.

#### 8.6.5 Reporting

`list_source_routes` (§7.3, full socket, read-only) returns each subnet
that two or more ports share, managed or not. For each one it lists the
ports, addresses, tables and rules, and for each address one of:
`ok`, `missing` (managed, not yet applied), `unmanaged` (not in
`subnets`), or `conflict` (another manager's rule; that rule is shown).
It also gives each port's `rp_filter`, `arp_ignore` and `arp_announce`.
The control plane shows this in `GET /ovs/status`'s host
part, and the host page shows a warning for `missing`, `unmanaged` and
`conflict`.

#### 8.6.6 ARP settings (decision 17)

On each port of a managed subnet, netd sets
`net.ipv4.conf.<port>.arp_ignore=1` (answer ARP only for addresses on
the port asked) and `arp_announce=2` (use the port's own address as
the ARP source). Without them, a host with several ports in one subnet
answers ARP for every address from every port, and peers send traffic
for one address to whichever port answered first.

- netd writes them with `sysctl -w`, per port, never `all` or `default`:
  other ports keep the host's policy.
- Before the first change it records the port's values in `arp_saved`
  (§7.4). When the port stops being managed (its subnet is removed from
  `subnets`, or it no longer has an address there), netd puts them back
  and forgets them. A port that disappears is simply forgotten.
- Each pass sets them again if something else changed them, and reports
  that it did.
- `rp_filter` is not changed: the rules make strict reverse-path
  filtering pass (§8.6.1), and loose or off filtering already passes.
- IPv6 has no equivalent: neighbour discovery already answers per
  interface.

### 8.7 RoCE on uplinks (decisions 24–30)

**The problem** (issue #975). hyperstor uses RoCE v2 between storage
hosts (hyperstor#678). On a host whose uplink was moved onto an OVS
bridge with IP migration (§8.5), RoCE fails when the network carries
RoCE only on the hosts' untagged network. The layout:

```
bond (802.3ad; one RDMA device for both ports)
 └─ Linux bridge            ← the uplink: an OVS port
     └─ OVS bridge's internal interface   ← the host address (§8.5)
```

What was measured on two hosts with dual-port 100 GbE ConnectX cards
(issue #975):

1. **No GID for the moved address.** The RDMA device has GIDs only for
   addresses on the bond and its upper devices: its bridge and VLANs.
   The OVS internal interface isn't one of those, so once §8.5 moves the
   address there it has no RoCE v2 GID.
2. **No working neighbours on the bridge.** With an address on the
   Linux bridge, connection setup fails ("Failed to modify QP to RTR").
   The kernel resolves the peer through the GID's netdev, and since that
   netdev is an OVS port, OVS takes the ARP replies. Its neighbour
   entries stay `FAILED`.
3. **What works.** An address on the Linux bridge, plus one permanent
   neighbour entry per peer there. Incoming RoCE is taken by the NIC
   before OVS sees it: 1.58 µs write latency, 81 Gb/s on one queue pair
   and 189 Gb/s on four, with TCP, OVS and OVN unaffected.
4. **It doesn't last.** netplan puts the host address back on the Linux
   bridge at boot, and netd's start-up moves it again (§8.5).

A tagged VLAN for RoCE avoids all of this, because the kernel removes
the tag before the bridge sees the frame. When the network offers one,
that is the preferred layout. It needs nothing from glidex: netplan
declares the VLAN interface. This section is for networks that carry
RoCE untagged only.

#### 8.7.1 The uplink's `roce`

`UplinkSpec` (§5.3) gets an optional `roce`:

```rust
pub struct RoceSpec {
    pub address: IpAddr,           // this host's RoCE address
    pub subnet: IpNet,             // the RoCE peers' subnet; holds `address`
    pub dcb: Option<DcbSpec>,      // §8.7.4; None: the NIC's settings are left alone
    pub adopt: bool,               // take over the stopgap's address and entries (§8.7.1)
}
pub struct DcbSpec {
    pub trust: Trust,              // Dscp | Pcp; an untagged network needs Dscp
    pub pfc: BTreeSet<u8>,         // the lossless priorities, 0–7
    pub dscp: BTreeSet<(u8, u8)>,  // (DSCP, priority) mappings, for Trust::Dscp
}
```

The address is configured per host on the uplink (decision 25):
`gxctl uplink-add … --roce-address A --roce-subnet S`, and the host
page's uplink form. netd validates the spec:
- the kind must be `Kernel`; `Dpdk` is refused with `unsupported`, and
  `Afxdp` is accepted with a warning (decision 24);
- the address must be inside `subnet`;
- the address must not be in the uplink's IP snapshot (§8.5), and must
  not be on any other interface.

`roce` can be set on an existing uplink without re-adding it:
`ensure_uplink` with a spec that differs only in `roce` changes just
that. Clearing it removes everything §8.7.2–§8.7.4 added. So a caller
that repeats `ensure_uplink` without `roce` turns it off.
- It is refused (`conflict`) while an IP migration waits for its commit,
  and on an uplink held since a rollback at start.
- Two uplinks can't have overlapping RoCE subnets: a peer has one route.
- A field of `roce` that netd doesn't know is refused, not dropped.
- When netd can't set it up (an iproute2 that can't mark addresses), the
  setting stays, `live.warnings` says why, and the 60 s pass tries
  again.

`roce.adopt` (default `false`) is for hosts moving from the stopgap
(issue #975): a netplan address on `<if>` and neighbour entries kept by
hand. With `adopt`, netd takes over an unmarked address equal to
`address`, and unmarked permanent entries for listed peers. It replaces
each one with its own marked object (`/32`, `noprefixroute`, `proto`).
Without `adopt` they are conflicts (§8.7.2). This follows `adopt` on
bridges (§8.1): it is asked for, never assumed.
- It works only when asked: on `ensure_uplink` and, for the peers'
  entries, on `ensure_roce_peers`. The start step and the 60 s pass never
  adopt, so netd doesn't fight a manager that puts its own back.
- The old address is deleted before netd's is added. With the other
  order, deleting one of two entries for the address might take its GID
  away **(verify** on a RoCE host**)**. If netd's can't be added, the old
  one goes back.
- Adopting the address doesn't change netplan, which puts its version
  back at the next boot. netd then reports a conflict again. The docs
  give the move: remove the netplan entry first, then set
  `roce.adopt`.

#### 8.7.2 What netd adds

Each item applies to the uplink's own interface `<if>`, the device netd
added to OVS: a Linux bridge, a bond or a NIC (decision 24).

```
ip addr replace A/32 dev <if> noprefixroute proto 77            # /128 for IPv6; address names are a separate file
ip route replace P/32 dev <if> src A proto glidex               # each peer P, main table
ip neigh replace P lladdr M dev <if> nud permanent proto glidex # each peer P with MAC M
```

- **IPv6 addresses get `nodad`.** The kernel refuses a route from an
  address until its duplicate check ends (found by the namespace test),
  and OVS takes the answers that check waits for.
- **A host address, not a prefix** (decision 26). A prefix would give
  the subnet a second route next to the one on the OVS internal
  interface. That is §8.6's problem: TCP to peers could leave by the
  Linux bridge, and OVS would take the replies. With host routes, the
  route lookup RDMA makes for a peer lands on `<if>`, the GID's netdev,
  where the neighbour entry is. Traffic to other addresses of the subnet
  still goes by the main address.
- **Permanent neighbour entries** (decision 27). They don't rely on ARP
  through OVS. They also don't rely on the OVS internal interface, which
  with the default `arp_ignore` answers ARP for the RoCE address with
  its own MAC. That only works while the two MACs happen to be the same.
- **Markers.** Addresses, routes and neighbour entries carry protocol
  `glidex`, number 77 (§8.6.3). The addresses use `IFA_PROTO` (Linux
  5.18) and the neighbour entries `NDA_PROTOCOL` (Linux 5.2). netd also
  records each object in `roce` (§7.4). It changes or deletes only
  objects that carry the marker and are in its record (§8.1). Checked
  with iproute2 6.19 (Ubuntu 26.04's) on Linux 6.8, in a throwaway
  network namespace (2026-12-26):
  - **Addresses.** `ip addr add … proto 77` sets the marker, and
    `ip -j addr` gives it as `"protocol"`.
    - It shows as `0x4d`, not `glidex`. Address protocols have their own
      names file, so the installer adds
      `/etc/iproute2/rt_addrprotos.d/glidex.conf` beside the routes'
      `rt_protos.d` one, and netd passes the number either way.
    - `ip addr show proto 77` doesn't filter: an address with no
      protocol passes the filter. netd reads all addresses and checks
      `protocol` itself.
    - **`ip addr flush … proto 77` deleted an unmarked address too.**
      netd never flushes. It deletes each address by name.
    - `ip addr replace` without `proto` clears the marker, so netd
      always passes it.
  - **Neighbour entries.**
    - `ip neigh replace … nud permanent proto glidex` sets the marker,
      with the name from `rt_protos.d`.
    - `ip neigh show proto glidex` filters correctly.
    - A later `replace` without `proto` keeps the marker.
    - `ip neigh flush` skips permanent entries unless given
      `nud permanent`. netd deletes each entry by name in any case.
  - **Routes.** `ip route … proto 77` behaves as in §8.6.
  - Ubuntu 24.04's iproute2 6.1 refuses `proto` on addresses and doesn't
    show it. NVIDIA's drivers bring their own iproute2 (`mlnx-iproute2`,
    7.0 on the hosts checked), in `/opt/mellanox/iproute2/sbin`, outside
    `PATH`. For RoCE commands (`Program::IpAddrProto`) netd runs the
    first of the two whose `ip address help` names `ADDRPROTO`, `PATH`'s
    first. Every other command keeps `PATH`'s `ip`. With neither, `PATH`'s
    refusal is reported with what to install.
- **Conflicts.** If the address is already on `<if>` without the marker
  (netplan's stopgap address, for example), netd leaves it alone and
  reports `conflict`, unless `roce.adopt` is set (§8.7.1). It doesn't
  fight another manager: the administrator removes the netplan entry.
  The peers are still set up: their routes work with it as their source.
  An address that is on another interface too is different: netd then
  sets up nothing. A host route to a peer that isn't netd's, and an
  unmarked **permanent** neighbour entry for a peer, are conflicts too,
  and netd sets up nothing for that peer.
  - **Dynamic entries aren't conflicts.** On `<if>` there are usually
    `FAILED`, `STALE` or `INCOMPLETE` entries for the peers, left by
    resolutions that failed through OVS (§8.7, finding 2). They are the
    kernel's, not another manager's, so netd replaces them with its
    permanent entries.
- **The §8.6 pass must not delete these routes.** Today it deletes
  every protocol-`glidex` route it didn't plan, in any table
  (`srcroute.rs`). M11 makes it skip table `main` (254), where §8.6
  never puts a route and where the RoCE routes are.
  - It doesn't limit the pass to `table_range` instead. When the range
    changes, a port gets a new number (§8.6.2), and its routes in the
    old table outside the range must still be deleted.
- **TCP to a RoCE address is unreliable.** The host routes send all
  traffic for a peer's RoCE address out of `<if>`, not only RDMA.
  - A reply comes back up the bond, and OVS takes it. It reaches the
    host's stack only if OVS delivers it to the internal interface: the
    frame's MAC must be the internal interface's, and `rp_filter` must
    be loose, since the route back is by `<if>`.
  - So RoCE addresses carry RDMA (with its connection manager) only.
    TCP and ICMP go to the hosts' main addresses, and `ping` to a RoCE
    address is no check.
  - hyperstor's endpoints that use these addresses must open their
    sessions over RDMA alone. That is for hyperstor's spec to say.
- **§8.5 is unchanged.** Re-applying a migration at start moves only the
  snapshot's addresses, and validation (§8.7.1) keeps the RoCE address
  out of the snapshot.

#### 8.7.3 Peers (decision 28)

netd has no cluster view, so it doesn't choose the peers. It is given
them:

1. **Each node publishes its RoCE side** in `nodes/<id>.status.roce`, a
   replicated list with one entry per uplink that has `roce`. An entry
   has `bridge`, `uplink`, `address`, `subnet`, `mac` (the MAC of
   `<if>`, from the GID table's `ndev_mac`, 22-host-topology.md H40), `gid_v2` (whether
   the address has a RoCE v2 GID) and `mtu` (`<if>`'s MTU, which RoCE's
   path MTU follows).
   - **Kept current.** The node's control plane refreshes the entry from
     netd's `list_uplinks` report (§8.7.6) on its status tick, and
     writes its status only when the entry changed. The tick is every two
     minutes, and right after a change to an uplink through the API. When
     netd can't read the interface, the MAC published before stands.
   - A bond's MAC can change on failover (`fail_over_mac`), and a
     bridge's when its ports change. The new MAC reaches peers on the
     next tick, and RoCE to the node fails until then.
2. **Each node's control plane computes its peers.** For each of its
   uplinks with `roce`, the peers are every other node's entry in the
   same `subnet`. It sends them with
   `ensure_roce_peers {bridge, uplink, peers: [{node, address, mac}]}`
   whenever that set changes: a node joins or leaves, or a MAC or
   address changes. It looks for a change every 5 s, in its own store. It
   sends them again after netd restarts, as with `sync_vms` (§7.7), and
   after any change to an uplink through the API.
   - **An address two nodes publish** is left out of the peers and logged,
     since netd refuses a list with one. Setting an address that another
     node publishes is refused (`conflict`).
   - **Only in a cluster.** A control plane on its own sends nothing, so
     that a scratch instance can't empty the list. A node that leaves its
     cluster keeps its last peers until RoCE is turned off.
   - **Agents see every node's record.** `nodes` is in the tables
     `cluster::sync::SHARED` sends every agent in its list and watch
     (14-clustering.md, "C3 Node role over the network"), so an agent reads other nodes'
     `status.roce` from its mirror, as a server does from the store.
   - **A node may write `status.roce`.** A node writes its own record's
     `status` (`sync::check_status_write`, 14-clustering.md §8.3), except `phase`,
     `departed_ids`, `raft_id` and `advertise`.
   - **Older servers.** A server of an older version that rewrites a
     node record drops the field it doesn't know. The node publishes it
     again with its next status write, as with other fields added to
     node status.
3. **netd applies the list as the whole set.** It adds the missing
   routes and entries, changes an entry whose MAC changed, deletes
   those of peers no longer listed, and records the set in `roce`.

A node that departs is dropped from every other node's list on their
next change. A node of an older version publishes no `status.roce` and
gets no entries. That is safe: RoCE to it fails as it does today.

#### 8.7.4 The NIC's PFC and trust (decision 29)

When `dcb` is set, netd applies it with iproute2's `dcb` on each
physical port under `<if>`: both members of a bond, but no VF
(`glidex-ovs`, `dcb.rs`).

```
dcb dcbx set dev <port> host cee ieee            # only when it isn't in host mode
dcb app add dev <port> dscp-prio <dscp>:<prio> … # Trust::Dscp; on mlx5 this also sets the trust
dcb app del dev <port> dscp-prio <dscp>:<prio> … # what is still there and not wanted
dcb pfc set dev <port> prio-pfc 0:off … 3:on …   # all eight; last, as it takes the link down
```

netd runs only the commands whose values differ, then reads the port
again and reports what didn't stay.

**Trust on mlx5 (ConnectX).** mlx5 doesn't implement
`dcbnl_setapptrust`, either in Linux 6.8 or upstream, so
`dcb apptrust` fails there with `EOPNOTSUPP`. The trust follows the DSCP
mappings instead (`en_dcbnl.c`, `mlx5e_dcbnl_ieee_setapp` and
`…_delapp`):
- The first `dscp-prio` entry switches the port to DSCP trust.
- Deleting the last entry switches it back to PCP trust.
- A new entry for a DSCP replaces its old one in the driver, and
  deleting the old one again fails with `ENOENT`. So netd uses `add`,
  reads the port again, and deletes only what is still there.
- When the driver starts on a port that trusts DSCP, it lists all 64
  DSCP entries; before that, only the ones that were added. netd takes
  an entry at priority 0 that nobody asked for as no entry.

So on mlx5, netd sets `Trust::Dscp` by writing the mappings, and reads
the trust from `dcb app show dev <port> dscp-prio`: any entry means
DSCP. It uses `dcb apptrust` only on a driver that implements it.
`Trust::Pcp` on mlx5 means having no DSCP entries.
`Trust::Dscp` therefore needs at least one mapping, and `Trust::Pcp`
takes none; netd refuses anything else.

**The mappings a port had before** stay, except for the DSCPs in `dscp`.
A DSCP taken out of `dscp` goes back to what the port had for it.

**DCBX mode.** A ConnectX port is either in host mode or controlled by
the NIC's firmware DCBX agent. When that agent receives LLDP and is
willing, it takes the switch's PFC settings and overwrites the host's.
Setting PFC or a DSCP mapping does **not** move a port to host mode on
mlx5: only an explicit DCBX change does (`mlx5e_dcbnl_setdcbx`, the one
caller of `mlx5e_dcbnl_switch_to_host_mode`). So, before setting
anything, netd reads `dcb dcbx show dev <port>`. When `host` is
missing, it runs `dcb dcbx set dev <port> host <versions>`, keeping the
`cee` and `ieee` the port reported, since mlx5 keeps exactly the bits it
is given.
Checked on a ConnectX-6 host: with the firmware's LLDP agent off
(`mlxconfig`'s `LLDP_NB_RX_MODE` and `LLDP_NB_TX_MODE` `OFF`), the
driver reports host mode and nothing overrides host-set PFC.

**Changing PFC flaps the link.** When a port's set of PFC priorities
changes, mlx5 takes the link down and up (`mlx5e_dcbnl_ieee_setpfc`
calls `mlx5_toggle_port_link`). On a ConnectX-6 bond (NVIDIA driver 2607)
each change stopped that link's traffic for 1 to 2 s. The bond didn't see
the link go down in time, so it didn't move the traffic to the other
member. That is long enough for a storage cluster to mark a node down.
So netd:
- sets a bond member down (`ip link set dev <port> down`) before it changes
  PFC or the trust, waits up to 2 s for the bond to see that, and sets it
  up afterwards. All of the port's changes are made in between. It does
  this only when another member works and the bond watches its links
  (`miimon` isn't 0). `dcb_saved` says that a member may be down, written
  before it is, so netd sets it up again when it starts after stopping in
  the middle;
- writes PFC only on a port whose values differ;
- changes one bond member at a time, and waits up to 30 s for it to
  carry traffic again before the next: its link is up and, with LACP, it
  collects and distributes in the bond's active aggregator
  (`/sys/class/net/<port>/bonding_slave`). When it doesn't come back,
  netd reports it and leaves the other ports alone;
- doesn't change PFC on a bond's only working member. It sets the rest,
  reports why, and tries again on each pass;
- when something else changes PFC back, sets it again at most every 10
  minutes, so two managers don't keep the link flapping. A new setting
  isn't held back;
- does nothing while the uplink waits for its commit or is held off the
  bridge since a rollback at start (§8.5);
- restores the same way.

A NIC that isn't in a bond loses its traffic for that time; that can't be
avoided. How short the interruption on a bond is when the member is set
down first is still to be measured on a host.

**Its own pass.** Waiting for links would hold up every other change,
so DCB has its own thread and lock. `ensure_uplink` saves the setting
and returns with the ports reported as being set. The pass runs then,
after a commit or a deletion, at start, and every 60 s.

**Restoring.** Before the first change, netd records each port's values
in `dcb_saved` (§7.4). It puts them back when `dcb` or `roce` is cleared,
or the uplink is deleted, as §8.6.6 does with `arp_saved`.
- When the port trusted PCP before, that means deleting every DSCP entry,
  including the ones the driver listed itself.
- A port that was under firmware control goes back to it with
  `mlnx_qos -i <port> -d fw`, from NVIDIA's drivers. mlx5 takes only DCBX
  mode 0 for this, which `dcb` can't send. Without `mlnx_qos` the port
  stays in host mode, and netd reports the failure in its log.
- A port that is gone, or that left a bond whose uplink still has `dcb`,
  keeps its record: the bond may only be being set up again.
- The uninstaller restores the ports too.
- **Link pause** (`ethtool -a`) is recorded too. Turning PFC on turns it
  off on ConnectX, and turning PFC off again leaves it off. So once no
  priority has PFC, netd sets it back with `ethtool -A`. The NIC then
  also puts back its receive buffers, which PFC had split. Checked on a
  ConnectX-6 bond carrying traffic. On a port that had link pause off
  before, the buffers stay split until it is turned on and off again;
  netd doesn't do that. When link pause can't be
  read, netd reports that and leaves the port alone.

**PFC replaces link pause.** With PFC on, only its priorities are
lossless. Where the NIC had link pause on, the host's other traffic loses
it, and the receive buffer is split between the two.

**The switch.** The values must match the switch's policy. PFC set only
on the host does nothing: the switch must enable PFC on the same
priorities. When `lldpd` runs on the host, netd reads the switch's IEEE
DCBX TLVs from `lldpctl -f json` (`unknown-tlvs`, OUI 00-80-C2 subtype
11, PFC configuration, whose second byte is the enabled priorities; one
TLV is an object, more are a list) and reports `switch_pfc` as the
switch's enabled priorities, with a warning when a priority in `pfc` is
missing there. Without `lldpd` it reports `switch_pfc` as unknown; netd
doesn't run an LLDP agent itself.

**Also:**
- On an untagged network the trust must be DSCP, because there is no
  tag to carry a PCP. netd warns about PCP trust there, and about a
  priority in `pfc` that no DSCP maps to.
- The DSCP that hyperstor's sessions use must map to a lossless
  priority. That is hyperstor's setting, not netd's.
- Two uplinks can't both set `dcb` on one physical port (two VLANs on a
  NIC): the second is refused (`conflict`).
- A driver with neither `dcbnl_setapptrust` nor mlx5's DSCP mappings
  gets `unsupported` for `dcb`, and netd applies the rest.

#### 8.7.5 Keeping it current

- **At start**, as a reconcile step after the uplinks (§7.7 step 1).
  netd restores the address, routes and entries from `roce`, without
  waiting for the control plane. The DCB settings follow in their own
  pass (§8.7.4).
- **On `ensure_roce_peers`.**
- **1 s after a link event** on the uplink's interface or a port of it
  (`ip monitor link`). A link going down takes the peers' routes and
  neighbour entries and an IPv6 address along; they are back a second or
  two after it comes up. RoCE to the peers fails until then.
- **Every 60 s**, in a pass of its own, for what was deleted by hand and
  anything missed.
- **When an uplink goes** (deleted, rolled back, or held at start), so
  does its RoCE side. What can't be taken off stays in `roce`, and the
  pass tries again; it never stops the host getting its address back.

#### 8.7.6 Reporting

`list_uplinks` reports, for an uplink with `roce`:
- the address, and whether it has a RoCE v2 GID on `<if>` (from
  22-host-topology.md H40);
- `<if>`'s MAC and MTU;
- the peers, each `ok`, `missing` or `conflict`;
- for `dcb`, each port's DCBX mode and values, whether they match, and
  `switch_pfc` (§8.7.4).

The host page and `gxctl uplinks` show a warning when there is no
GID, a peer is missing or conflicting, the DCB settings don't match, a
port isn't in host mode, or the switch doesn't enable PFC on a priority
in `pfc`.
hyperstor's `neighbour` readiness check (hyperstor#758) reads the same
host state on its own, and agrees with this report.

## 9. VM ports

- **Names** (`names.rs`) for VM id `U` (UUID) and NIC `i`:
  - port/tap `gx<first 8 hex of U>-<i>` (≤ 15 chars);
  - MAC `02:` + 5 bytes of `sha256(U ‖ i)`: locally administered
    unicast, stable across restarts; the lowest `i` whose MAC neither
    another NIC of the VM nor another VM on the network has (§11);
  - vhost socket `/run/glidex/vhost/<U>.net<i>.sock` (< 108 bytes).
- **Tap:** `ip tuntap add dev <port> mode tap [multi_queue] user <uid>`
  (`multi_queue` only when `queue_pairs > 1`, matching what the
  hypervisor asks for);
  `ovs-vsctl --may-exist add-port <br> <port> -- set Interface <port>
  [mtu_request=<mtu>] external_ids:…` (+ `set Port <port> tag=<vlan>`);
  then `ip link set dev <port> up`. OVS doesn't bring a tap up, and QEMU,
  unlike CH (decision 9), has no `CAP_NET_ADMIN` to do it itself.
- **VhostUser:** `ovs-vsctl --may-exist add-port <br> <port> -- set
  Interface <port> type=dpdkvhostuserclient
  options:vhost-server-path=<sock> [mtu_request=<mtu>] external_ids:…` (+ tag). Requires a
  `netdev` bridge and `dpdkvhostuserclient`.
- On a NAT bridge, attach allocates the lowest free pool address for the
  MAC (kept for the VM's lifetime, freed when the VM is deleted) and
  rewrites the dnsmasq hosts file (`SIGHUP`).
- `detach_vm_port`: `--if-exists del-port`, `ip link del <tap>`, remove
  the socket. Idempotent.

- **Metadata.** `169.254.169.254` is served on node NAT networks by
  netd's mark and DNAT to `glidex-metad` (29-workload-identity.md §7.1).
  On other networks (OVN, isolated, bridged, DPDK) a guest reaches it
  over vsock through `glidex-meta` (§7.2), which no network rule
  touches: the address is local in the guest.

### 9.1 Port security (decisions 18–20)

Task 1 of M10 (§15) is built: the default checks below. netd installs,
with each VM port on a glidex host bridge, OpenFlow rules that check
what the port sends. OVN networks are unaffected: they have OVN's
`port_security`.

| Mode | Default checks | With `allowed_addresses` |
|---|---|---|
| NAT | source MAC = the NIC's MAC; IPv4 source and ARP sender = the NIC's reservation (DHCP from `0.0.0.0` to UDP port 67 passes); no UDP source port 67; no IPv6 router advertisements | as default, with the listed addresses besides the reservation |
| Isolated | source MAC; no UDP source port 67; no IPv6 router advertisements | as default, and the IP source, ARP sender and IPv6 ND target must be in the list |
| Bridged | source MAC | as default, and the IP source, ARP sender and IPv6 ND target must be in the list |

- **Rules** (`glidex-ovs` `port_security.rs`). On the port's `in_port`,
  in table 0, above the bridge's own `priority=0` `NORMAL`:

  | Priority | Rule | Modes |
  |---|---|---|
  | 320 | drop `udp,tp_src=67` and `icmp6,icmp_type=134` | NAT, isolated |
  | 200 | the metadata mark rule (§9), with `dl_src` and `nw_src` of the port | NAT |
  | 150 | `NORMAL` for `ip` from the MAC and reservation, `udp` from the MAC and `0.0.0.0` to port 67, `arp` with `arp_spa` the reservation and `arp_sha` the MAC | NAT |
  | 140 | drop the rest of `ip` and `arp` | NAT |
  | 130 | `NORMAL` from the MAC (`dl_src`) | all |
  | 100 | drop | all |

  The ARP rule also checks the sender hardware address against the MAC.
  Other traffic from the NIC's MAC (IPv6 but router advertisements, on a
  NAT network too) passes at 130. The metadata rule matches only traffic
  that passes the checks, so a request from another address isn't
  marked and is dropped at 140.
- **Cookies.** A port's rules carry one cookie, `0x7073` (16 bits), the
  32 bits of the VM id in its port name (`gx<8 hex>-<nic>`), the NIC
  index (8 bits) and a last byte that is `0` for the checks and `1` for
  the final drop. Port names are unique on a host, so the cookies are.
  `apply` adds the final drop first, then replaces the checks (`del-flows
  cookie=<c>/-1`, then `add-flows -`), so while they change the port's
  traffic is dropped, not switched unchecked. Detach and move remove both
  (`cookie=<c>/0xffffffffffffff00`). Idempotent.
- **Putting them back.** OpenFlow rules aren't kept in the OVS
  database: netd puts every port's rules back at start, and every 5 s
  reads `ovs-ofctl dump-flows` of each bridge with ports and puts back
  the rules of a port whose cookies (checks, final drop, metadata) are
  missing, as after a restart of `ovs-vswitchd`. A bridge it can't read
  (OVS stopped) is skipped; a failure is logged when it first shows. Tap
  and vhost-user ports get the same rules.
- **The NAT address.** netd already reserves one pool address per MAC at
  attach and writes it to dnsmasq's hosts file (`<mac>,<ip>`, §10), so
  dnsmasq hands out the reservation to that MAC, and the rule uses the
  same address. The `dhcp-range` is `static` (decision 21): dnsmasq
  answers only MACs with a reservation.
- **`port_security: false`** (on `NetworkAttachment`, default `true`;
  built, task 2): no rules on that port; netd removes any it had, and
  keeps the metadata rule without its source match. Cluster networks
  refuse it (decision 22). Setting or clearing it is `setPortSecurity`,
  on the VM, in the `network.manage` group (a project owner), and is
  checked again on the network: for a project network, `network.manage`
  on the network's project; for a host network, `host.network`
  (`setHostPortSecurity`, decision 22). A
  project can't lift the checks on a network another project owns. The
  create and edit calls that carry it ask for `setPortSecurity` when
  the value is `false` or changes.
- **`allowed_addresses`** (on `NetworkAttachment`, default absent;
  built, task 3, decision 23):
  IPv4 and IPv6 addresses or CIDRs, at most 16. Refused with `422` when
  an entry is outside the network's subnet (NAT, and any network that
  has one) or overlaps another VM's list on the same network; the
  cluster IPAM checks overlap as it checks MACs (14-clustering.md
  §11.4).
- `VmResponse.networks[]` shows `port_security` and `allowed_addresses`.

## 10. NAT networks (decisions 4, 8)

`ensure_nat` on a glidex bridge with no uplink:

1. **Subnet:** the requested one, or the first free `/24` in
   `nat_supernet` (`10.88.0.0/16`) that overlaps no host route (`ip -j
   route`) or existing NAT. Gateway `.1`, pool `.2–.254`.
2. **Address:** `ip addr replace <gw>/24 dev <br>`; `ip link set <br> up`.
3. **Forwarding:** if `net.ipv4.ip_forward` is 0, set it to 1 and record
   `ip_forward_set_by_glidex` (never reset automatically; other services
   may depend on it).
4. **nftables:** regenerate the whole table from all NAT records and
   apply it atomically with `nft -f -`:
   ```
   table inet glidex {
     chain postrouting {
       type nat hook postrouting priority srcnat;
       ip saddr 10.88.0.0/24 ip daddr != 10.88.0.0/24 masquerade
     }
     chain forward {
       type filter hook forward priority filter;
       iifname "gxbr-nat" oifname { "gxbr-p1" } drop      # one per NAT bridge, when there are several
       iifname "gxbr-nat" ip saddr 10.88.0.0/24 accept
       oifname "gxbr-nat" ct state established,related accept
     }
     chain input {
       type filter hook input priority filter;
       iifname { "gxbr-nat", … } ct state established,related accept
       iifname { "gxbr-nat", … } udp dport 67 accept                 # DHCP
       iifname "gxbr-nat" ip daddr 10.88.0.1 udp dport 53 accept    # DNS, when dns = true
       iifname "gxbr-nat" ip daddr 10.88.0.1 tcp dport 53 accept
       iifname "gxbr-nat" ip daddr 10.88.0.1 icmp type echo-request accept
       iifname { "gxbr-nat", … } drop
     }
   }
   ```
   No outgoing interface is named, so traffic follows the host's
   existing route (decision 4). NAT networks are isolated from each
   other and from the host (11-security.md §8.4): the per-bridge drops come
   before the accepts, and from a NAT bridge the host answers only DHCP,
   DNS on the gateway, ping to the gateway, and replies to connections it
   opened. Every other packet to any host address is dropped (IPv6 too;
   NAT networks are IPv4-only). Other interfaces are untouched (both
   chains are `policy accept`).
   **iptables FORWARD drop:** an accept in `inet glidex` can't overrule a
   drop in another table at the same hook, so when iptables' `filter`
   table drops forwarded traffic netd also maintains chain
   `GLIDEX-FORWARD` (the same two accepts per network, via `iptables
   -w`) and one jump to it at the top of `DOCKER-USER` when that chain
   exists (Docker sets FORWARD to DROP and leaves `DOCKER-USER` to
   admins), else of `FORWARD` when its policy is DROP. Rebuilt with the
   nftables table; removed with the last NAT network or when nothing
   drops. The unit is ordered `After=docker.service` so the chain exists
   at boot.
   **iptables INPUT drop:** likewise for traffic to the host. When
   iptables' `INPUT` policy is DROP (ufw's default-deny), netd maintains
   chain `GLIDEX-INPUT` with the same accepts as the `inet glidex` input
   chain (DHCP, DNS when served, ping on the gateway) and one jump to it
   at the top of `INPUT`. Nothing broader is accepted; the nftables drop
   still covers the rest from the bridges. Rebuilt and removed together
   with `GLIDEX-FORWARD`. The unit is also ordered `After=ufw.service`.
5. **dnsmasq**, a supervised child of netd (restarted if it exits):
   `dnsmasq --keep-in-foreground --conf-file=/run/glidex/dnsmasq/<br>.conf`
   with:
   ```
   interface=<br>
   bind-interfaces
   except-interface=lo
   dhcp-range=<pool-start>,static,<netmask>,12h   # decision 21
   dhcp-option=option:router,<gw>
   dhcp-hostsfile=/run/glidex/dnsmasq/<br>.hosts
   dhcp-leasefile=/var/lib/glidex/dnsmasq/<br>.leases
   pid-file=/run/glidex/dnsmasq/<br>.pid
   # dns = true:
   listen-address=<gw>
   resolv-file=/run/systemd/resolve/resolv.conf   # when systemd-resolved is active
   # dns = false:
   # port=0
   ```
   `<br>.hosts` holds one `<mac>,<ip>` line per attached VM port; the
   range is `static`, so dnsmasq answers only those MACs.

**No default network:** neither the installer nor the control plane
creates a network; the administrator creates the ones they want. A
network named `default` is only a convention: the VM form preselects it
(else a project's only network), and `gxctl create` offers it. Hosts set
up by older versions keep the `default` network (`gxbr-nat`) they made.

**Firewalls:** `probe` reports active `ufw`/`firewalld`; a drop in their
forward chains still wins over `inet glidex`. (A plain iptables FORWARD
DROP, Docker's included, is handled by `GLIDEX-FORWARD`, and an
`INPUT` DROP such as ufw's default-deny by `GLIDEX-INPUT`, above.) `GET /ovs/status` shows
the command needed to allow the NAT subnet **(verify)**.

## 11. Control plane

### 11.1 Models

```rust
pub enum NetworkMode { Nat, Bridged, Isolated }

/// Control-plane `networks` table: the VM-facing view only.
/// Host state lives in netd.
pub struct Network {
    pub name: String,              // [a-z0-9-], ≤ 32
    pub bridge: String,            // a glidex bridge in netd
    pub mode: NetworkMode,
    pub port_type: VmPortKind,     // Tap | VhostUser
    pub vlan: Option<u16>,
    pub mtu: Option<u16>,
    pub owns_bridge: bool,         // created its bridge (and NAT); removes them on delete
    pub created_at: u64,
    // project, all_projects, grants, shares, share_offers: 11-security.md §6.2
    // Written by the network controller only (§11.2a); defaulted, so
    // older records load as `Ready`:
    pub phase: NetworkPhase,       // Ready | Degraded | NetdUnavailable
    pub conditions: Vec<Condition>,
    pub deletion_requested_at: Option<u64>, // set by DELETE (§11.3); absent otherwise
}

pub struct NetworkAttachment {
    pub network: String,
    #[serde(default)] pub mac: Option<String>,        // default: names.rs
    #[serde(default)] pub queue_pairs: Option<u8>,    // default 1, max 8
}

// VmConfig additions (serde defaults keep old records loadable):
pub networks: Vec<NetworkAttachment>,   // max 8
pub hugepages: bool,
```

`VmResponse` gains `networks: [{network, mac, ipv4?}]`, with `ipv4` from
netd's reservation on NAT networks.

### 11.2 netd client (`network.rs`)

- A blocking `UnixStream` client run in `spawn_blocking`. Each call
  opens a short connection (`hello` + request), so a netd restart needs
  no reconnect logic. It uses `netd.sock`; for `probe` it falls back to
  `netd-ro.sock` when the full socket isn't accessible. `sync_vms`
  follows a netd restart as in §7.7.
- No socket or connection refused → `NetdUnavailable`.

### 11.2a Network controller

`controller/network.rs` ([12-reconciliation.md §10.3](12-reconciliation.md#103-network))
keeps netd's records in line with the `networks` table; netd reconciles
the host from its own records. Each round (on create, and every resync)
calls `list_bridges` (and `list_nat` for NAT networks) and records a
`phase` and a `Ready` condition on the network:

| `phase` | When |
|---|---|
| `pending` | created for another node (clustering D23); that node's controller hasn't made it yet |
| `ready` | the bridge is in netd and live on the host; for NAT, netd has its NAT and, with `dns`, its dnsmasq is running |
| `degraded` | something is missing; `Ready=False/Degraded` names it, event `Degraded` |
| `netd_unavailable` | netd could not be reached (`Ready=Unknown`) |

- A bridge the network owns (`owns_bridge`, NAT and isolated networks)
  that netd lost, as a record or on the host, is re-created with
  `ensure_bridge` (event `BridgeRestored`). An isolated network's bridge
  whose netd record lacks `isolated` (from before the flag) is ensured
  again with it (event `BridgeUpdated`), so netd fences it
  ([11-security.md §8.4](11-security.md)).
- A `pending` network (made for this node by another, clustering D23)
  gets its bridge and NAT the same way, events `BridgeCreated` and
  `NatCreated`, even with VMs on it: none has an address yet.
- A lost NAT is re-created with `ensure_nat` (new subnet; event
  `NatRestored`) **only while no VM uses the network**. With VMs on it it
  is reported, not re-created: its subnet lives only in netd, and a new
  one would renumber them. A dnsmasq that is not running is reported (netd restarts it in its own reconcile).
- A bridged network whose bridge is no longer a glidex bridge is
  reported; glidex never takes over a bridge on its own.

**Deletion.** A network with `deletion_requested_at` is torn down
instead. While a VM still uses it: `Ready=False/InUse`, phase
`degraded`, retried every 10 s. Then, for a network glidex created (`owns_bridge`): netd
`delete_nat` (NAT mode), then `delete_bridge` if netd still has the
bridge; a bridged network only drops its record. With netd unreachable
it waits (`netd_unavailable`, `Ready=Unknown/NetdUnavailable`); a netd
error gives `Ready=False/DeleteFailed` (phase `degraded`, event
`DeleteFailed`); both are
retried every 30 s. Finally the record is removed (event `Deleted`).

Only `phase` and `conditions` are written by the controller; grants and
shares written meanwhile are kept. `GET /networks/{id}/events` returns
the network's event ring.

### 11.3 REST

| Method + path | netd op | Success |
|---|---|---|
| `GET /ovs/status` | `probe` + reachability | 200 |
| `POST /ovs/install` `{profile, source_build?, confirm?}` | `install_ovs` | 200 `InstallReport` |
| `POST /ovs/dpdk-init` `{socket_mem, pmd_cpu_mask, confirm?}` | `init_dpdk` | 204 |
| `GET` · `POST /ovs/bridges`, `DELETE /ovs/bridges/{name}` | `list_bridges` · `ensure_bridge` · `delete_bridge` | 200 · 201 · 204 |
| `GET` · `POST /ovs/bridges/{b}/uplinks`, `DELETE …/{u}`, `POST …/{u}/commit {token}` | uplink ops | 200 · 201 or 202 (pending) · 204 · 200 |
| `GET` · `POST /networks` | control-plane store (+ `ensure_bridge`/`ensure_nat` for NAT); `GET` takes `?project=` and `?usable=true`, and marks each network `usable` ([11-security.md](11-security.md) decisions 25, 26) | 200 · 201 |
| `DELETE /networks/{id}[?wait=N]` | records `deletion_requested_at`; the controller calls `delete_nat`/`delete_bridge` (§11.2a) | 204 when gone (at once, or within `wait`), else 202 with the network |
| `POST /vms` with `networks` | validation only | 201 |

Error mapping:

| netd / local error | HTTP | `error` |
|---|---|---|
| `invalid_argument` | 400 | `invalid_network` |
| `not_found` | 404 | `not_found` |
| `not_owned`, `conflict` | 409 | `conflict` |
| `host_interface_in_use` | 409 | `host_interface_in_use` (+ `details.reasons`) |
| `confirmation_required` | 409 | `confirmation_required` (+ `details.impact`) |
| `migration_rolled_back` | 409 | `migration_rolled_back` |
| `unsupported` | 422 | `unsupported_on_host` (+ `details.missing`) |
| `command_failed`, `internal`, `protocol_error` | 502 | `netd_error` |
| netd unreachable | 503 | `netd_unavailable` |
| `permission_denied` | 503 | `netd_permission_denied` (control plane not in `glidex`) |

`create_vm` validation: unknown network (400); a network the project may not use is `403`, naming the network ([11-security.md](11-security.md) decision 27); ≤ 8 attachments; a custom MAC must be unicast;
a MAC is unique on its network: a NIC whose MAC another VM's NIC has on
the same network (in its spec, or on its port while it runs) is `409`,
at create, at an edit of `networks` and at `AttachNetwork`. It is
checked under the VM write lock on the leader, which sees every VM of the
cluster, so two writes can't both take one. A generated MAC another VM
has there is passed over for the next one derived from the VM id. A NIC
the VM already has is not checked again, so a VM stored with a taken MAC
before this check still saves. The same MAC on another network is
another NIC;
VhostUser forces `memory.shared = true`. Deleting a network used by any
VM (spec or live NICs) → `409` (`deleteNetwork`, or `deleteProjectNetwork`
for a project network). While a network is being deleted, attaching a VM
to it is `400` ("network 'x' is being deleted") and creating one with
the same name is `409` ("is being deleted; try again once it is gone").

### 11.4 VM lifecycle

VM ports belong to the VM controller
([12-reconciliation.md §9.1](12-reconciliation.md#91-reconcile)); no API
handler calls netd for them.

- **Launch** (desired running, no live instance): for each attachment,
  first add `{network, nic_index, mac}` to `status.nics` (a store
  write), then `attach_vm_port`; record `port` and `ipv4`. The bindings
  become `--net` / `-netdev` arguments (§3, §3a) with `id = "net<i>"`
  and `num_queues = 2 × queue_pairs`; vhost-user sets shared memory.
  Ports of a NIC the spec no longer has are detached first. If the
  launch fails before the instance is recorded, the VM's ports are
  detached again (`launch_round`).
- **Ports survive crash-restarts** (D16): between an unexpected exit and
  the relaunch the ports stay attached, and `attach_vm_port` on a port
  whose tap still exists reuses it (`vm_port::attach` skips `ip tuntap
  add` and uses `--may-exist`), so the VM keeps its tap and NAT address.
- **Stop** (desired stopped, no live instance any more):
  `detach_vm_port` per `status.nics` entry, removing each entry only
  after netd confirmed; with netd unavailable the entry stays and the
  next reconcile or netd's own `sync_vms` finishes it.
- **Delete:** the `vm.ports` finalizer calls `release_vm` (ports and NAT
  reservations).
- A guest that powers itself off takes its hypervisor with it; the shim
  records the exit, the controller notices through its exit watch
  (`pidfd`) or the periodic resync, sets the desired state to stopped
  and detaches the ports as above.
- **Port drift** ([12-reconciliation.md §10.3](12-reconciliation.md#103-network)):
  each round of a running VM compares its `status.nics` ports with the
  live bridge (`list_bridges`). An OVS port that is gone while its tap
  remains, or a missing vhost-user port, is re-added with
  `attach_vm_port` (event `PortRestored`). A tap that is gone is not
  re-created, because the hypervisor holds an fd to the old device:
  `NetworkReady=False/PortLost` and `RestartRequired=True/PortLost`
  until the VM is restarted. With netd away nothing is compared.

### 11.5 Guest `network-config`

With attachments, `cloud_init::SeedConfig` takes the NIC list and
writes one entry per NIC matched by MAC:

```yaml
version: 2
ethernets:
  net0:
    match: { macaddress: "02:5a:1c:9e:44:00" }
    dhcp4: true
```

No `set-name`: see §0 finding 1.

Without attachments the current "DHCP on `en*`" stays.

## 12. `gxctl` and UI

`gxctl` commands (Tab-completion `COMMANDS` updated):

| Command | Calls |
|---|---|
| `ovs status` | `GET /ovs/status` |
| `ovs install [--profile kernel\|dpdk] [--source] [--force]` | `POST /ovs/install` |
| `ovs dpdk-init --socket-mem 2048 --pmd-cpu-mask 0x4 [--force]` | `POST /ovs/dpdk-init` |
| `bridges` · `bridge-add <name> [--netdev]` · `bridge-rm <name>` | bridges |
| `uplink-add <bridge> <name> (--kernel <if> \| --afxdp <if> [--xdp-mode m] \| --dpdk <bdf>) [--migrate-ip] [--force] [--accept-dhcp]` · `uplink-reapply <bridge> <name>` · `uplink-rm <bridge> <name>` | uplinks; auto-commit after a successful `health` |
| `networks` · `network-add <name> (--nat [--subnet s] \| --bridged <bridge> \| --isolated) [--vhost-user] [--vlan n]` · `network-rm <name>` | networks |
| `create` | new prompt: networks (comma list, default `default`) |

On `confirmation_required`, `gxctl` prints `details.impact` and asks for
a re-run with `--force`.

UI: a **Networking** page (status panel with missing-capability hints
and an Install OVS button; bridges with uplinks; networks), a
confirmation dialog for `confirmation_required`, a networks multi-select
in `CreateVmForm`, and NICs/IPs in `VmDetail`. The page also creates
project networks ("Network for"), and without host rights lists the
networks the selected project can use
([07-web-ui.md](07-web-ui.md#images-and-disks-pages)).

## 13. `glidex-install`

New step after Cloud-Hypervisor, every part prompted:

1. **Group:** create `glidex` and add the invoking user.
2. **OVS:** `install_ovs` through `SudoExec`, `kernel` profile by
   default or `dpdk`; offers the pinned source build if `probe` shows a
   missing feature.
3. **netd:** install `glidex-netd` to `/usr/local/bin` and
   `packaging/glidex-netd.service`, then `systemctl enable --now`. This
   is an explicit exception to [05-installer.md](05-installer.md)'s "does not
   write systemd units".
4. **CH capability:** `setcap cap_net_admin+ep` on the installed
   `cloud-hypervisor` (decision 9), after printing what it grants.

## 14. Security

> Superseded for authentication, authorization and NAT isolation by
> [11-security.md](11-security.md) (§4, §8). The notes below describe netd's
> own invariants.

- Only netd is privileged. It runs only the `Program` allow-list with
  vector arguments, validates every field, enforces the ownership
  invariant and host-NIC guard itself, and takes the tap owner from
  `SO_PEERCRED`, never from requests.
- `glidex` group membership = network-admin rights on the host (with
  confirmations). Only host status is public (decision 7).
- **The REST API is unauthenticated**, so anyone reaching port 8841
  gets the control plane's netd rights. M4 therefore changes the
  control plane's default bind from `0.0.0.0:8841` to `127.0.0.1:8841`
  (configurable). Superseded: with authentication and TLS in place
  (11-security.md §5.1), the default is HTTPS on every address again.
- `cap_net_admin+ep` on `cloud-hypervisor` applies to anyone who can run
  it (decision 9).
- vhost-user: OVS maps all guest RAM and is fully trusted by its VMs.
- Source builds verify the pinned sha256 before extracting.

## 15. Milestones

Each milestone is one PR (or a short series), mergeable on its own, with
its tests passing in CI.

| # | Scope | Acceptance |
|---|---|---|
| **M1** `glidex-ovs` core | `exec`, `vsctl` (+ JSON parsing), `names`, `host::probe`, ownership tags, `bridge` (`system`), `vm_port` (tap) | Unit tests with `RecordingExec`: exact commands, idempotency flags, `not_owned` on an untagged bridge, name/MAC length and stability, probe parsing from canned output. |
| **M2** distro install | `install.rs` profiles, version policy, confirmation impact | Unit tests: package choice per `/etc/os-release` fixture and profile, no-op when satisfied, `confirmation_required` when bridges exist, post-install feature check. |
| **M3** `glidex-netd` | both sockets + permissions, `SO_PEERCRED` auth, protocol, state DB, reconciliation skeleton, systemd unit | Protocol round-trip tests; status socket rejects everything but `hello`/`probe`; non-group peer rejected; `/run/glidex/vhost` survives a netd restart. |
| **M4** NAT networking (first user-visible) | `nat.rs`, dnsmasq supervision, reservations, subnet choice; control-plane `network.rs`, models, REST, lifecycle, `network-config`, default network, `127.0.0.1` bind; `gxctl` network commands | Unit + API tests against a fake netd; ignored e2e (root, OVS): a VM on `default` gets `10.88.0.x` by DHCP and reaches an address outside the test namespace; detach cleans tap, port and reservation. |
| **M5** installer + UI | §13 steps, Networking page, create-form picker | Installer test with `RecordingExec`; UI type-checks and builds; manual run on a fresh VM. |
| **M6** bridged networks | `Kernel` uplinks, classification, IP migration with gateway check, commit/rollback, re-apply at start | Unit tests for classification and every rollback path (gateway check fails, no commit, wrong token); ignored e2e in a netns with a veth "NIC" carrying an address: migrate, commit, flush + reconcile, rollback. |
| **M7** DPDK | `dpdk` profile, `init_dpdk`, `netdev` bridges, `Dpdk` uplinks (bind/restore, re-bind at start), vhost-user ports, `MemoryConfig.shared/hugepages`, VFIO conflict | Unit tests for sysfs writes and restore; ignored e2e with `GLIDEX_TEST_OVS_DPDK=1`: two VMs over vhost-user ping each other. |
| **M8** AF_XDP + source build | `Afxdp` uplinks, effective-mode reporting, pinned source build | Unit tests for build steps and checksum failure; ignored e2e: AF_XDP generic mode over a veth pair. |
| **M9** source routes (§8.6) | `glidex-ovs` `srcroute.rs`: plan (addresses → wanted rules and routes), diff against `ip -j rule`/`ip -j route show table all` filtered to protocol `glidex`, apply; netd: `source_routes` config (`subnets`, `rule_priority`, `table_range`), `source_tables` and `arp_saved`, the ARP settings (§8.6.6), IPv4 and IPv6, the reconcile step, the address watcher and 60 s pass, `list_source_routes`; the installer's `rt_protos.d` file; the host status in the control plane and a warning on the host page | Unit tests with `RecordingExec` and canned `ip -j` output: one port gets nothing; two ports get two tables and rules; a removed address loses its rule; another manager's rule is a `conflict` and left alone; a non-glidex route in a candidate table skips that number; a priority in use by others, or a range touching 253–255, stops netd; IPv6 gets `ip -6` rules; ARP settings are saved, set on managed ports only, and restored when a port stops being managed. Ignored e2e in a netns: two veth ports in one subnet towards a peer namespace with `rp_filter=1`, traffic from each address leaves by its own port and a connection to the second address succeeds, then delete the address and see its rule removed. On a pilot GPU host: hyperstor's `check` passes. |
| **M10** port security on host bridges (§9.1) | Three tasks, one PR each. **1.** Decision 18: the rules per mode in `glidex-ovs`, netd adding them at attach, removing them at detach and putting them back at start and after an `ovs-vswitchd` restart; the metadata flow behind them. **2.** Decision 19: `port_security` on `NetworkAttachment`, the `setPortSecurity` action (schema, policies, `ui_capabilities.rs`, 11-security.md's action list), the API, `gxctl` and the VM form, and netd leaving the port without rules. **3.** Decision 20: `allowed_addresses`, its validation in the API and the cluster IPAM, and the rules for each mode | Unit tests with `RecordingExec`: the exact flows per mode, with and without a list, with `port_security: false`, removed by cookie; API tests: `setPortSecurity` refused without the permission and on another project's network, `allowed_addresses` outside the subnet or overlapping another VM's refused. Ignored e2e in a netns, per mode: a guest sending from another MAC (and, on NAT, another address) is dropped and from its own passes; DHCP works; a DHCP server and a router advertisement from a guest are dropped; with `port_security: false` all pass |
| **M11** RoCE on uplinks (§8.7) | Decisions 24–30. **1.** glidex-commons 0.4.0 (22-host-topology.md HT13) pinned; it is released with hyperstor's PR adapting its literals (glidex-commons AGENTS.md, "Compatibility"). **2.** netd: `roce` on `UplinkSpec` with its validation and `adopt`; the address, peer routes and neighbour entries with their markers, dynamic entries replaced; the `roce` and `dcb_saved` tables; `ensure_roce_peers`; the start step and the 60 s pass; §8.6's pass skipping table `main`; `dcb`, with mlx5's trust through DSCP mappings, the DCBX mode set to host, and PFC changed one bond member at a time; `switch_pfc` from `lldpd`; the installer's `rt_addrprotos.d/glidex.conf`; the report in `list_uplinks` (GID, MAC, MTU, peers, DCB, `switch_pfc`). **3.** Control plane: `status.roce` refreshed from `list_uplinks` on the status tick and written on change; peers computed per node and sent on change and after a netd restart; REST, `gxctl uplink-add --roce-address --roce-subnet [--roce-pfc P,… (--roce-dscp D:P,… \| --roce-trust-pcp)] [--roce-adopt]`, the host page's form and warnings; docs, with the move from the stopgap and the TCP limit (§8.7.2). | **netd unit tests** with `RecordingExec`: exact commands; `Dpdk` refused; an address in the snapshot refused; a netplan address left alone as `conflict`, and taken over with `adopt`; an unmarked permanent entry a `conflict`, a `FAILED` one replaced; peers added, a MAC changed, a peer removed; an unmarked address on `<if>` never deleted (no `flush`); §8.6's pass leaving the RoCE routes in `main` and still deleting its routes in a table left outside a changed `table_range`; `dcb` values recorded and restored; a port not in host mode set to `host` first and put back on restore; PFC written only on a port whose values differ, one bond member at a time, the next waiting until the first is back in the bond; `switch_pfc` read from a recorded `lldpctl -f json`, and `unknown` without `lldpd`; IPv6 (`/128`, `ip -6 route`, `ip -6 neigh`). **Control-plane tests:** a third node joining adds an entry on both others; a departing node is removed from both; a node with no `status.roce` (an older version) gets none; a MAC change in `list_uplinks` reaches the peers; `check_status_write` accepts a node's own `status.roce`. **Ignored e2e** in a netns with a veth "bond" under a Linux bridge on OVS: the address, routes and entries kept across a netd restart and the 60 s pass. **Host check** on the RoCE hosts: RoCE between two hosts survives a glidex restart and a reboot; a third host joining gets entries on both; latency and bandwidth near issue #975's (1.58 µs write, 81 Gb/s on one queue pair, 189 Gb/s on four); TCP, OVS and OVN unaffected; on each RoCE host, the firmware's LLDP settings (`mlxconfig` query) and the DCBX mode netd reports; with PFC enabled on the switch, PFC set from the host still in place after a day, `switch_pfc` matching, and the bond staying up while netd changes PFC (§8.7.4). |

Every ignored e2e test runs in a throwaway network namespace, uses veth
pairs instead of real NICs, and tears down its bridges, the `inet
glidex` table and dnsmasq even on failure. CI runs only unit and API
tests.

### Future work: DHCP, DNS and network boot

Not planned yet (2026-11-07); recorded so the discussion isn't lost. A
spec section with decisions comes first when it is taken up.

- **Replace dnsmasq on NAT networks** with a small glidex daemon in
  Rust: DHCP on `dhcproto`, DNS forwarding on `hickory-server`'s
  forwarder. The preferred shape is its own systemd service, not a part
  of netd: it parses guests' packets, so it should run as its own user
  with only the capabilities to bind ports 53 and 67, away from netd's
  root and its control of OVS and nftables. A crash then costs DHCP and
  DNS only, and systemd restarts it. netd tells it the bridges, pools
  and reservations over a local socket. Each socket is bound to its
  bridge (`SO_BINDTODEVICE`), so it never answers on an uplink. It runs
  beside dnsmasq behind a switch until it has run on the hosts.
  - Considered and not chosen: the same code inside netd (guest-facing
    parsing in the most privileged daemon); rDHCP (a separate program,
    young, its interface binding on Linux undocumented); dora (a
    standalone server, likely to need vendoring).
  - Open: how dnsmasq's leases move over.
- **Cluster (OVN) networks keep OVN's DHCP.** ovn-controller answers
  on each host from the port's address and `DHCP_Options`: no process,
  no lease store, no guest packets parsed by glidex. Replacing it would
  need a local port in a namespace for every network on every host.
- **Network boot.** DHCP replies carry the boot server and file, chosen
  by client architecture (option 93) and vendor or user class (PXE,
  UEFI HTTP boot, iPXE chain-loading). OVN can already send these
  (`next_server`, `tftp_server`, `bootfile_name`, `bootfile_name_alt`
  for iPXE). The files are served by TFTP from the same daemon,
  read-only, or by HTTP from glidex's image store. Open:
  - whether Cloud Hypervisor's firmware can boot from the network at
    all (QEMU with OVMF or SeaBIOS and iPXE can);
  - the API for which networks or VMs boot from the network, and from
    which images;
  - HTTP boot only, or classic PXE (TFTP) too.

## Appendix A: QEMU

Implemented; see §3a. Verified on the host below with the ignored
`qemu_nat_network_e2e`, `qemu_vhost_user_e2e` and
`mixed_hypervisors_share_a_network` tests (QEMU 10.2.1).

## Appendix B: OVS notes

- Userspace TSO is off by default (`other_config:userspace-tso-enable`),
  applies to vhost-user ports, and needs an OVS restart plus a guest
  reconnect.
- Don't set `n_rxq` on vhost-user ports; it follows the guest's queues.
  Multiqueue needs ≥ 2 PMD threads.
- AF_XDP upstream limitations: no QoS (bypasses tc), no VLAN offload on
  veth, TCP over generic-mode veth is unreliable.
- Host tuning stays manual: hugepages (kernel command line for
  persistence), IOMMU (`intel_iommu=on` / `amd_iommu=on`), `isolcpus`,
  NUMA locality. `probe` reports the gaps.

## Host observed while writing this

Ubuntu 26.04, `systemd-networkd` via netplan, nftables,
`net.ipv4.ip_forward=1`. Open vSwitch is not installed (archive: 3.7.1
for `openvswitch-switch` and `-dpdk`), nor is `dnsmasq` (archive:
`dnsmasq-base` 2.92). `grout` (a DPDK router) is installed; it could
implement the VM-port operations as an alternative vhost-user backend.

[ovs-afxdp]: https://docs.openvswitch.org/en/latest/intro/install/afxdp/
[ovs-vhost]: https://docs.openvswitch.org/en/latest/topics/dpdk/vhost-user/
[ovs-tso]: https://docs.openvswitch.org/en/latest/topics/userspace-tso/
[ovs-releases]: https://docs.openvswitch.org/en/latest/faq/releases/
