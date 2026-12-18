# Networks

A network connects VM NICs. Glidex creates no network by itself: an
administrator creates host networks and offers them to projects, and a
project's owner can create networks of the project's own. A VM gets one
NIC per network it attaches to.

This page is the user's view. Setting up the host side (Open vSwitch,
bridges, uplinks, OVN) is in
[Host networking](../operator-guide/host-networking.md).

## Network modes

| Mode | What VMs get | Addresses |
|---|---|---|
| **NAT** | A private IPv4 subnet behind the host. VMs reach the outside through the host (masquerade); nothing outside can open a connection to them. | DHCP from Glidex. |
| **Isolated** | VMs on the network reach each other and nothing else, not even the host. | None on a single host (configure them in the guest); DHCP on a cluster network. |
| **Bridged** | VMs sit on an existing LAN through one of the host's bridges, as if plugged into it. | From the LAN (its own DHCP). |

NAT networks can't reach each other, and a guest reaches the host only
for DHCP, DNS and ping on its gateway. Glidex has no port forwarding: to
reach a VM from outside, put it on a bridged (or, on a cluster, provider)
network.

A VM's NIC is a **tap** device (the default) or a **vhost-user** port,
which needs OVS-DPDK on the host. The network decides which.

## Where a network lives

On a single host, a network is an Open vSwitch bridge on that host.

On a cluster, a network is either:

- a **cluster network** (on OVN), which spans every node: VMs on any
  node can use it, and traffic between nodes goes through tunnels. Needs
  OVN turned on for the cluster. A NAT cluster network reaches the
  outside through the cluster's shared **edge**, which an administrator
  sets up first;
- a **node network**, a bridge on one node: only VMs placed on that node
  can use it, and the scheduler places them there. `--node <name>` picks
  the node; by default it is the node that serves the request, which on
  a cluster is the leader. On another node the network is `pending`
  until that node has made its bridge and NAT, within a resync (30 s by
  default); netd there picks its subnet.

On a cluster with OVN on, new networks span the cluster unless you ask
for a node network. The cluster's bridged networks are **provider**
networks: they sit on a named physical network that the nodes map,
optionally on a VLAN.

## Who can use a network

- A **host network** has no project. An administrator (`net-admin`)
  creates it and grants it to projects, to whole tenants, or to every
  project.
- A **project network** belongs to a project. Its owner creates it (NAT
  or isolated only) and can share it with other projects. It counts
  against the project's network quota.

To attach a VM to a network you need the `editor` role in the VM's
project, and the network must be usable by that project. A network you
can list isn't always usable: when it isn't, the request is refused with
the network's id and why, such as `not allowed: useNetwork on network
<id>: project <project> has no grant on it; an operator can grant it`.
Ask an administrator for a grant on a host network, or the owner of
another project's network to share it. `GET /networks?project=<project>`
marks each network `usable` or not for that project (your default
project without `?project=`), and `&usable=true` lists only the usable
ones.

Of a host network, you see only the grants of projects you can see, and
not its bridge or physical network, unless you may grant it.

```
gxctl> networks                     # host networks, and project networks you can see
gxctl> networks --project lab --usable   # only those lab's VMs may attach to
gxctl> network show lab             # id, mode, scope, bridge, phase, grants or shares
```

`gxctl networks` marks each network `usable` (`yes` or `no`) for the
project.

In the web UI, the **Networking** page lists the networks the selected
project can attach VMs to (with host rights, every network and the
host's bridges). Its **Status** column shows **ready**, or what the
network is waiting for.

A network is **pending**, **ready**, **degraded** (part of it is missing
on the host; Glidex restores it), or reports that the host's network
helper is unavailable.

## Create a project network

You need the `owner` role in the project.

### Web UI

On the project's page, under **Project networks**, click **Create a
project network**, or click **Add Network** on the **Networking** page
and pick **Project &lt;name&gt;** under **Network for**. Then:

- **Spans** (clusters with OVN on): **Every node (cluster network on
  OVN)** or **This node only (a bridge here)**.
- **Name**: lowercase letters, digits and `-`, at most 32 characters.
- **Mode**: **NAT (DHCP + masquerade)** or **Isolated (VM-to-VM)**.
- **VM port**: **tap** or **vhost-user (DPDK)**.
- **Subnet (optional)**: for NAT (and isolated cluster networks). On a
  single host, the default is the first free `/24` in `10.88.0.0/16`;
  on a cluster, a free range from the cluster's pool.
- **Leaves through** / **Routed through**: a router of the project, for
  a cluster network. See [Project routers](#project-routers-clusters).

### gxctl

```
gxctl> network create lab --project my-project                 # NAT
gxctl> network create backend --project my-project --isolated
gxctl> network create lab2 --project my-project --subnet 10.88.42.0/24 --mtu 1450
```

`--vhost-user` makes its NICs vhost-user ports.

### API

```bash
curl -H "Authorization: Bearer $GLIDEX_TOKEN" -H 'Content-Type: application/json' \
  -X POST https://host.example.org:8841/projects/my-project/networks \
  -d '{"name": "lab", "mode": "NETWORK_MODE_NAT"}'
```

See [REST API](../api/rest.md#networks).

## Create a host network

Host networks need the `net-admin` role. In the web UI, click **Add
Network** on the **Networking** page and pick **Host network**; in
`gxctl`:

```
gxctl> network-add lab                       # NAT, default subnet
gxctl> network-add lab --subnet 10.88.7.0/24
gxctl> network-add backend --isolated
gxctl> network-add lan --bridged br-lan      # on an existing glidex bridge with an uplink
gxctl> network-add lab --cluster             # or --node, on a cluster
gxctl> network-add lab --node gpu-1          # a node network on node gpu-1
```

`--vlan <n>` puts a network on a VLAN, `--vhost-user` makes its NICs
vhost-user ports, and `--bridge <name>` names the bridge of a NAT or
isolated network. A bridged network needs a glidex bridge with an
uplink first, and a cluster provider network a physical network the
nodes map: see [Host networking](../operator-guide/host-networking.md).
Provider networks are created from the web UI (**Provider (a physical
network)**, with its **Physical network** and **VLAN**) or the API.

On a cluster, the web UI's form picks a host network's **Node** (when
the network doesn't span every node); it starts at the node serving the
page. For a node other than the leader, the form leaves out the subnet
and bridged mode, which only the leader can set: that node picks the
subnet.

Then grant it. The lists replace the current grants:

```
gxctl> network grant lab --project my-project --project other-project
gxctl> network grant lab --tenant acme
gxctl> network grant lab --all-projects
```

A project is named by its id, as `<tenant>/<project>`, or by a bare name
only one project has; a name that projects of several tenants have is
refused (`409 ambiguous`). A tenant is named by its id or by its slug in
the `local` directory.

## Share a project network

A project's owner offers a share to another project, whose owner
accepts it within 7 days. Then the other project's VMs can attach to the
network.

```
gxctl> network share lab <other-project-id>        # offer
gxctl> network shares other-project                # offers and shares of a project
gxctl> network accept other-project lab            # accept, as the other project's owner
gxctl> network leave other-project lab             # stop using it
gxctl> network unshare lab <other-project-id>      # withdraw an offer or a share
```

In the web UI, the network's row on the project page has **Offer
share**; the other project's page lists it under **Networks shared with
this project**, with **Accept** and **Leave**.

## Attach VMs

Pick the networks when you create the VM: the **Networks** checkboxes
in the web UI, the `Networks` prompt in `gxctl create`, or `networks` in
the API. One NIC per network, in order, at most 8. A network named
`default`, if the project can use one, is preselected.

To add or remove one NIC later: under **Network** on the VM's page,
pick a network and **Attach**, or **Detach** a NIC; or
`gxctl attach-network <vm> <network>` and
`gxctl detach-network <vm> <network>`. A new NIC goes after the others,
and the NICs you keep keep their MACs. On a running VM the change
applies at the next start; until then the guest keeps its NICs, MACs and
addresses. `PATCH` with `networks` replaces the whole
list. See [Virtual machines](vms.md#networks).

## Addresses

- **NAT** (single host): the gateway is the subnet's `.1`, and each NIC
  gets a fixed address from the rest of the subnet, by its MAC. The NIC
  keeps it across restarts until the VM is deleted. The gateway also
  answers DNS.
- **Cluster networks** (NAT and isolated): Glidex reserves an address
  for each NIC from the network's subnet and serves it by DHCP. A NIC can
  only send from its own MAC and address (on provider networks, its own
  MAC).
- **Bridged and provider**: the LAN's DHCP server, or static addresses
  in the guest.
- **Isolated** (single host): no DHCP; configure addresses in the guest.


NAT networks are IPv4 only. The address of each NIC shows in the VM's
details: **Network** on its page in the web UI, `NIC <n>` in
`gxctl get <vm>`, `nics[].ipv4` in the API.

## Port security

On a single host's networks, a NIC sends only from its own MAC. On NAT
networks it also sends only from its own address (DHCP before it has
one passes). On NAT and isolated networks a guest can't answer DHCP
for other guests or send IPv6 router advertisements. Traffic that
doesn't pass is dropped at the VM's port. (Cluster networks have OVN's
port security: a NIC sends only from its own MAC and address.)

A VM that forwards other hosts' traffic, such as a router or a
firewall, needs a NIC without these checks: `port_security: false` on
the NIC.

```bash
gxctl attach-network fw lab --no-port-security
```

```json
{ "networks": [ { "network": "lab", "port_security": false } ] }
```

Setting it to `false`, or changing it on a VM's NIC, takes
`setPortSecurity`: an `owner` of the VM's project, and, for a project
network, of the network's project as well; for a host network, also
`net-admin` (`setHostPortSecurity`). An `editor` attaches NICs but can't
turn their checks off. Cluster networks refuse it. The VM's NICs show
`port_security` (`gxctl get` prints **port security off**). Like other
NIC changes, on a running VM it applies at the next start.

### Allowed addresses

A NIC can carry a second address, such as a virtual IP that moves
between VMs (keepalived), without turning its checks off: list it in
`allowed_addresses`, up to 16 IPv4 or IPv6 addresses or prefixes.

```bash
gxctl attach-network web1 lab --allow 10.88.0.200
```

```json
{ "networks": [ { "network": "lab", "allowed_addresses": ["10.88.0.200", "10.88.0.208/29"] } ] }
```

- **NAT**: the NIC sends from its own address and the listed ones. NAT
  networks are IPv4 only, and each entry must be inside the network's
  subnet, and cover neither the gateway nor another NIC's address.
- **Isolated and bridged**: with a list, the NIC sends IP and ARP only
  from the listed addresses (and DHCP requests), and IPv6 only from
  listed addresses, link-local addresses and `::`; neighbour
  advertisements only for those. Without a list, only the MAC is checked.

Two VMs' lists may not overlap on one network. A list that doesn't fit
is refused with `422`. Changing it is part of editing the VM's networks
(an `editor`'s); it needs no other permission. Cluster networks refuse a
list.

## The host from a NAT network

Guests of a single-host NAT network reach the outside world, but on
their own host only its DHCP, DNS, ping on the gateway and the
[metadata endpoint](vms.md#workload-identity): every other service of
the host is closed to them. A host network administrator can open the
host's glidex API (port 8841) to one network's guests, for software in
them that calls glidex with the tokens the metadata endpoint gives:

```
gxctl> network host-api lab on
gxctl> network host-api lab off
```

or `PUT /networks/<id>/host_api` with `{"host_api": true}`. Guests then
call `https://<gateway>:8841`. To open it on every NAT network of a host,
set `"nat_host_api": true` in its `control-plane.json`. The API still
needs a valid token for everything.

## NICs on a DPU (clusters)

A node with a BlueField DPU can switch a VM's NIC on the DPU instead of
on the host: the guest gets a virtio-net device that the DPU emulates,
and the DPU, a chassis of the cluster's OVN, carries the NIC's logical
port. A cluster NAT or isolated network's **backend** says where its
NICs go:

| Backend | NICs go | When a node's DPU isn't ready |
|---|---|---|
| `host` (default) | on the node's own chassis | – |
| `dpu` | on the node's DPU | the VM isn't placed there |
| `auto` | on the DPU when it is ready, else on the host | on the host |

```
gxctl> network-add fast --isolated --cluster --backend dpu
gxctl> network backend fast auto
```

or `"backend": "NETWORK_BACKEND_DPU"` when creating it, and `PUT
/networks/<id>/backend` to change it (host network administrators). A
change applies to NICs placed from then on: a running VM's NICs stay
where they are until its next placement. Node networks, provider
networks and networks of a single host keep the `host` backend (`400
invalid_network`).

The scheduler places a VM with a NIC on a `dpu` network only on a node
whose DPU is prepared, is connected to the cluster's OVN, and has a VF
free of the VMs placed there, and says so when none is; an `auto` network
prefers such a node. `GET /networks/<id>` on an `auto` network lists the
NICs that went on a host (`host_backend_nics`), and a VM whose NIC fell
back has `NetworkDegraded` (`HostBackend`): on the host, the data path
is enforced by the host rather than off it.

## Delete a network

A network can't be deleted while any VM uses it, even a stopped one.

```
gxctl> network rm lab          # or network-rm lab; waits up to a minute
```

In the web UI, **Delete** on the network's row (project page) or on the
**Networking** page.

## Project routers (clusters)

On a cluster with OVN on, a project's NAT cluster networks leave
through the cluster's shared **edge**, each on its own: they can't reach
each other. A **router** of the project changes that for the networks
attached to it:

- they reach each other through the router;
- with an outside address (an **external** router), they leave with
  that address instead of the edge's. Without one (internal only), they
  reach each other and nothing outside;
- an isolated network attached to a router gets a gateway (the subnet's
  `.1`) and is routed like a NAT one. Running VMs learn it when their
  DHCP lease renews, or when they restart their network or reboot.

Only NAT and isolated networks that span the cluster can go on a router;
node networks can't. VMs keep their addresses when their network moves
to or from a router, but connections open through the old way out are
cut.

Routers are managed on the project's page, in the **Routers** card (it
shows only with OVN on), with the `owner` role:

1. Click **New router**, give it a **Name**, and tick **Reaches outside,
   with its own address** for an external router (possible once an
   administrator gave the edge a pool of addresses for routers). An
   external router counts against the project's external IP quota.
   Administrators can also choose its **Address** and **Gateway nodes**.
2. On the router's row, **Attach network…** puts existing networks on
   it, and **+ network on &lt;router&gt;** creates a new one there.
   **Detach** puts a network back on the edge.
3. **Delete** removes a router once no network is attached.

There are no `gxctl` commands for routers. With the API:

```bash
api=https://host.example.org:8841
auth="Authorization: Bearer $GLIDEX_TOKEN"
curl -H "$auth" -H 'Content-Type: application/json' -X POST $api/projects/my-project/routers \
  -d '{"name": "r1", "external": true}'
curl -H "$auth" -H 'Content-Type: application/json' -X PUT $api/projects/my-project/networks/lab/router \
  -d '{"router": "r1"}'                  # {} puts it back on the edge
curl -H "$auth" -X DELETE $api/projects/my-project/routers/r1
```
