# Clusters

Several Glidex hosts can run as one cluster: one API, one set of
projects, users and images, and a scheduler that places VMs on the
nodes. This page covers forming a cluster, adding and removing nodes,
recovery, upgrades, and turning on cluster networks (OVN).

Cluster operations need the `system-admin` role. On the local socket,
members of `glidex-admin` have it. Most of them (init, join tokens,
removals, snapshots, CA rotation, OVN settings) also need a recent
login: over TCP or in the web UI, you may be asked to log in again.

## Roles and quorum

Every node runs the same software and runs VMs. A node is one of:

- **Server**: keeps a copy of the cluster's database, replicated with
  Raft, and serves the API. Servers sign node certificates and run OVN's
  databases when OVN is on.
- **Agent**: only runs VMs. It has no API of its own: `gxctl` on an
  agent says so and points you to a server. Opening an agent's web UI
  takes you to a server's web UI, at that agent's Host page; you log in
  there, with SSO, passkeys or the servers' users. Each host's page
  (**Hosts** in the menu) manages its Open vSwitch, bridges and uplinks
  from any server.

The servers that vote in Raft are *voters*. A cluster keeps working
while a majority of voters is up, so run 1, 3 or 5 servers: 3 survive
one lost server, 5 survive two. Glidex refuses changes that leave an
even number of voters or no majority, unless you `--force` the even
case.

Nodes talk to each other on TCP 8842 (the node API), with mutual TLS
under the cluster's own certificate authority. The installer doesn't
open firewall ports; see [the port list](host-networking.md#ports-between-nodes).

### How changes are replicated

The leader writes every change as one Raft entry; the other servers
forward their writes to it. Followers apply an entry once a majority of
voters has it.

- **A change is at most 1 MiB.** One write to the database, as JSON,
  is refused above that, with
  `write set of N bytes exceeds the store's entry limit`, and nothing
  is written.
- **Appends fit in a heartbeat.** The leader sends a follower at most 4
  entries at a time, and each send must arrive within one heartbeat
  (`cluster.raft.heartbeat_ms`, 1 second by default). The election
  timeout is 3–6 seconds (`cluster.raft.election_ms`), so a failover
  takes a few seconds. Over a slow link between servers, raise both
  together (see [Configuration](configuration.md#cluster)).
- **A write doesn't wait for ever.** If no leader commits it, a server
  gives up on a write after 10 election timeouts (60 seconds with the
  defaults): the request fails with `the write was not committed within
  …s (no leader commits); it may still be applied later`. Check whether
  it took effect before you retry. A server that can't confirm it is
  still the leader gives up after 4 election timeouts and answers as a
  server that isn't the leader. Other writes on that server are not held
  up meanwhile.

If a cluster stops taking changes, see [A cluster stops
committing](troubleshooting.md#a-cluster-stops-committing).

### What the log is made of

To see which tables and fields fill the Raft log, run the report on a
**copy** of a server's log (the running server holds the file). The
log holds every value written, sealed secrets included, so keep the
copy private and delete it afterwards. The report itself names tables
and fields and gives counts and sizes; it shows no key or value.

```bash
d=$(sudo mktemp -d)
sudo cp /var/lib/glidex-control-plane/.glidex/cluster/raft/log.redb "$d/"
sudo /usr/local/bin/glidex-control-plane --store-writes "$d/log.redb"
sudo rm -r "$d"
```

It gives entries and bytes per day, per origin and per table, sorted
by size, with:

- **unchanged**: writes of exactly the value the key already held;
- **per key**: writes per distinct key (for `rate_5m`, per VM and hour);
- **fields changed**: which top-level fields the other writes changed,
  most frequent first;
- the VM writes that changed only bookkeeping (`status.conditions`,
  `status.last_reconciled_at`), and how many came less than 10 minutes
  after the last.
- **conditions changed**: for VM writes that changed
  `status.conditions`, which condition (`Ready`, `HypervisorReachable`,
  …) and which of its fields.

`--since <index>` starts at a log index (the first line gives the range
covered), to compare two times; `--json` gives the same as JSON.

## Before you start

Install Glidex on every host as in [Installation](installation.md). OVN
is installed too unless you pass `--no-ovn`; its services stay off until
the host is in a cluster. Give each host a stable address that the
others can reach.

## Create a cluster

On the first host, which becomes the first server:

```bash
gxctl cluster init --force
```

`--force` is required: init re-keys every record for clustering and
can't be undone from Glidex. It keeps a copy of the database first
(`glidex.db.pre-cluster-<time>` in the data directory) and prints the
cluster id and the CA's SHA-256 fingerprint. VMs keep running.

The node advertises its first non-loopback address on port 8842. To
choose, pass `--advertise 192.0.2.11:8842`; `--tunnel-ip` sets the
address for Geneve tunnels (default: the advertised address).

In the web UI: **Cluster** → **Make this host a cluster** →
**Initialize cluster…**, with the same two fields.

Check it:

```bash
gxctl cluster status
gxctl nodes
```

## Join tokens

A host joins with a one-time token issued by a server. The token is a
secret: it is shown once, works once, and expires (1 hour by default,
up to 7 days). Write it straight to a private file:

```bash
umask 077
gxctl cluster join-token --role agent > join.token           # an agent
gxctl cluster join-token --role server --ttl 24h > join.token
gxctl cluster join-token --role agent --allow-import > join.token
```

`--role` is `agent` (default) or `server`, and the joining host must ask
for the same role. `--allow-import` lets the host bring its existing VMs
along (see [Import](#import-an-existing-hosts-vms)). The command prints
the servers to join through on standard error.

In the web UI: **Cluster** → **+ Add node**, pick the **Role**, how long
the **Token valid for**, and whether the host has VMs to bring along.
The dialog shows the token once with the commands to run.

Copy the token to the new host over a secure channel (for example
`scp`), keep it mode 0600, and delete it after use. The token also pins
the cluster's CA: the joining host refuses a server whose CA doesn't
match it.

## Join a host

On the new host, from your Glidex checkout, with the token file:

```bash
cargo run -p glidex-install -- --join 192.0.2.11:8842 --role agent --token-file join.token
```

The installer installs or updates Glidex as usual, then joins. The
token is read from the file (which must not be readable by others) or
from standard input, never from the command line. Options:

- `--role server` for a server (the token must be a server token).
- `--advertise IP:PORT`: the address other nodes use for this one.
- `--node-name NAME`: default is the host name.

A host that already runs Glidex can join with `gxctl` instead:

```bash
gxctl cluster join --server 192.0.2.11:8842 --role agent --token-file join.token
```

`gxctl cluster join` defaults to `--role server`, so pass the role the
token was made for.

A host that has VMs, disks, networks or credentials can't do a plain
join: that would abandon them. Remove them, or join with `--import`.

## Add servers

A new server joins as a Raft *learner*, then becomes a voter. To keep
the voter count odd, learners are promoted in pairs: join two servers
to go from 1 to 3 voters, two more to reach 5. A single extra server
stays a learner until the next one joins, or until you promote it:

```bash
gxctl cluster promote node2 node3        # learners to voters; --force for an even count
```

`gxctl cluster status` lists voters and learners; the **Raft** card on
the Cluster page shows the same.

### Move the leadership

Before maintenance on the server that leads, or before it rejoins (a
rejoin token can't be made for the server that would issue it), hand the
leadership to another voter:

```bash
gxctl cluster transfer-leader node2     # or no node: the voter furthest on
```

The leader pauses writes, stops its heartbeats until the other voters
stop expecting them (the election timeout, 6 s by default), and asks the
new leader to stand. Writes made meanwhile wait, then go to the new
leader: allow 6–12 seconds. If another voter wins instead, or nobody
does, the command says so; the cluster then has a leader as after any
election.

An agent can't become a server in place. To turn an agent into a
server, take it out of the cluster and join it again with a server
token.

## Import an existing host's VMs

A standalone host can join with its VMs, disks, networks and
credentials:

1. On a server: `gxctl cluster join-token --role agent --allow-import > join.token`
   (or tick **The host already has VMs to bring along** in **+ Add node**).
2. On the host:
   `cargo run -p glidex-install -- --join 192.0.2.11:8842 --import --token-file join.token`.
   Nothing changes yet: the host sends a plan and waits.
3. An administrator reviews and approves the plan. On the Cluster page,
   **Pending imports** lists it; its page shows what the host brings,
   lets you map its projects, node networks and credentials to names in
   the cluster, and reports problems. **Check**, then **Approve** (or
   **Reject**). From the CLI:

```bash
gxctl node import list
gxctl node import show <plan>
gxctl node import approve <plan> --project lab=new:lab-imported --dry-run
gxctl node import approve <plan> --project lab=new:lab-imported --network default=lab-net
gxctl node import reject <plan>
```

`--project src=existing` puts a project's resources into an existing
project, `src=new:name` into a new one. `--network a=b` and
`--credential project/user=new` rename networks and credentials whose
name is taken. `--over-quota` accepts an import that takes a project
over its quota. A plan expires after a day.

On approval the host joins and its resources become the cluster's in
one step. Its VMs keep running. The node is `Draining` until it has
switched over and reported itself, a few seconds later; then it is
`Active`. If you drain it before then, it stays drained.

## Placement

The scheduler picks a node when a VM is created. A node is a candidate
only if it is `Active`, ready, not draining, has room, and has what the
VM needs: the hypervisor, the image's architecture, hugepages if asked,
its PCI devices (granted to the project on that node, and not
cordoned), free devices of the pools it asks for, a NUMA node with room
under its NUMA or CPU policy, the physical networks of its provider
networks, a userspace `br-int` for vhost-user NICs on cluster networks, an OVN
version as new as the cluster's, the node of any node-local disk or node
network it uses, and every datastore its disks are on
([Datastores](datastores.md)). Among candidates it picks the least allocated
(the largest of the CPU, memory and, for a VM in hugepages, hugepage
shares after placing), then the one with fewest VMs.

Every VM placed on a node counts against its room, running or not: a
stopped VM keeps its vCPUs and memory there, so that it can start again.
To free them, delete the VM or [place it on another
node](datastores.md#placing-a-stopped-or-lost-vm-again). When no node
can take a VM, `gxctl get <vm>` gives each node's reason.

A node's hugepages are its own resource, per page size: the pool the
kernel reserved, less what OVS-DPDK takes for `dpdk-socket-mem`. They
don't count as ordinary memory, and VMs placed on the node hold theirs
whether running or not. NUMA nodes, dedicated CPUs, hugepages and device
pools are described in [Host resources](host-resources.md); each node
reports its topology (`gxctl node topology <node>`), which the
scheduler uses.

PCI devices and their grants are per node: the same address on two
nodes is two devices, and a `pci.allow` grant with `node` covers only
that node's. See [PCI passthrough](pci-passthrough.md#in-a-cluster).

Room is each node's CPUs and memory minus a reserve, times an
overcommit ratio. The defaults, in `/etc/glidex/control-plane.json`:

```json
{
  "cluster": {
    "scheduler": { "cpu_overcommit": 4.0, "memory_overcommit": 1.0 },
    "node_reserved": { "cpus": 1, "memory_mib": 2048 }
  }
}
```

The VM form's **Placement** shows the scheduler's choice
(**Automatic (now: …)**) and each node's free vCPUs and memory, or why
it can't take the VM. Pick a node to pin the VM there (`node` in the
API). A VM no node can take is still created and waits, with each
node's reason in its status.

A VM stays on its node once placed: Glidex doesn't move a running VM by
itself. An administrator can live-migrate it (below) or evacuate its
node.
A stopped VM whose disks are on shared datastores can be placed on
another node: `gxctl place <vm> [--node N]`, or **Place on another
node** on its page; `gxctl start <vm> --node N` places it and starts it
there in one step. A disk on a node's own datastore (`local` or another
node-local one) keeps its VM on that node; move it to a shared datastore
first. See
[Placing a stopped or lost VM again](datastores.md#placing-a-stopped-or-lost-vm-again).

`gxctl migrate <vm> [--node N] [--downtime-ms MS]` live-migrates a
running VM to `N`, or to the node the scheduler picks among those that
fit, and follows it to its end: through its long operation (below), a
line per phase with the pass and the memory sent, and an exit status
that isn't 0 when it fails or is cancelled. The guest pauses for about the downtime
(300 ms by default) at the switch, and keeps its addresses, disks and
console log; a `gxctl connect` session ends at the switch, so connect
again. Live migration is new: try it on a VM you can lose before you
rely on it. A VM moves only between nodes of its architecture. On
x86_64 the target's KVM must offer the CPUID the VM booted with; on
aarch64 it must accept the ID registers the VM's vCPU booted with, by
KVM's own rule: the same CPU part and revision (MIDR, REVIDR, AIDR), at
least each feature the VM has, SVE on both or neither with the VM's
vector lengths among the target's, and a PMU and nested virtualization
where the VM has them. The check names the
first register or field that doesn't fit. A VM started before its node
recorded these is refused until it restarts.

On a chip with more than one kind of core, KVM takes a host's MIDR from
whichever core it booted on, so two hosts of the same chip can report
different ones. Where the target runs Pylon's VMM, which the installer
puts on aarch64 hosts ([Cloud Hypervisor on
aarch64](installation.md#cloud-hypervisor-on-aarch64)), MIDR, REVIDR and
AIDR aren't compared: that VMM leaves them to the host, and the guest
reads the cores it runs on. The target must instead have every kind of
core (MIDR and REVIDR, as sysfs gives them) the VM's node had when it
booted. A VM started before its node recorded its kinds of core is
refused there until it restarts. Each node reports which VMM it runs as
`versions.vmm` (`gxctl node <id>`), from the record the installer writes
in `/usr/local/share/glidex/vmm.json`; a node with no record, or whose
binary was changed since, counts as running upstream Cloud Hypervisor,
whose targets still need the same MIDR.

**Pylon VMs** migrate too, on x86_64, between nodes that run Pylon
v0.0.13 or later. The VM keeps the `--pylon` options it booted with, so
besides the above the check refuses a target:
- whose Pylon is older than the one the VM booted with;
- where `glidex-pylond` isn't running;
- whose TSC rate is more than 250 ppm from that of the node the VM booted
  on. `gxctl node <id>` and the host's page show each node's
  (`cpu.tsc_khz`).

A Pylon VM started before its node ran a release with this check, or a
fork since its checkpoint, is refused until it restarts once. One whose
idle vCPUs park in KVM, as on a node with `scx_pylon` attached when it
booted, isn't migrated yet. After a move, the target's `pylond` gets the
VM's present minimum, maximum and weight. If it can't register the VM,
the migration fails and the guest carries on at its source.

A guest may keep writing to its hyperstor disks while it moves: the
guest resumes on the target a moment before its disks are handed over
there, and the target's `hyperstor-vhost` holds the writes in between
until the handover (up to 30 s, its `--hold-standby`). An older
`hyperstor-vhost` fails them instead, and the guest's file system can
lose data. So a target node needs a hyperstor release that says it holds
them (`standby_hold`,
[hyperstor#444](https://github.com/CMKL-APEX/hyperstor/pull/444)), and
the check refuses one without it; upgrade hyperstor on every node
before you upgrade glidex to a release with this check.

**Known issue with an older hyperstor:** before
[hyperstor#739](https://github.com/CMKL-APEX/hyperstor/pull/739), the
target's `hyperstor-vhost` could leave the requests a guest queued just
before the switch untaken. The move ends `Migrated`, but the guest's
disk then waits forever (its tasks report *blocked for more than 120
seconds*), while its network works. Moving the VM back, or to another
node, frees it. Run hyperstor v0.0.9 or later on every node, whose
`hyperstor-vhost` has #739, before you live-migrate VMs whose disks are
busy.

**It can still happen with v0.0.9**
([hyperstor#826](https://github.com/CMKL-APEX/hyperstor/issues/826)),
and moving the VM again may not free its disk; stopping and starting the
VM does. Until that is fixed, don't live-migrate a VM whose disk is busy
unless you can restart it.

`gxctl migrate <vm> --check [--node N]` says what would stop
a migration, without moving anything:
the VM's own reasons (not running, on QEMU, PCI devices,
DPU or vhost-user NICs, a node network, a root disk or a cloud-init seed
given as a host path, disks not on hyperstor, a
`hyperstor-vhost` on its node too old to hand a disk over), then each
node's (no room, CPU features it lacks, a DPDK `br-int`, an older
`hyperstor-vhost`, and for a VM with a vsock device, a release without
the vsock relay: before v0.0.10). Moving a running VM's hyperstor disks needs
hyperstor's `hyperstor-vhost` protocol 3 (its `live_migration` feature)
on both nodes, and `standby_hold` on the target: the datastore's node
rows (`GET /datastores/<id>`) show both per node. It needs
`migrateVm`, a cluster operator's permission, as placing does. The
check also refuses a VM with dedicated CPUs or a NUMA policy.

While a VM migrates, `gxctl get <vm>` and `GET /vms/{id}` show its
`migration`: the target and the phase. While it copies, the VM's
`migration` in `GET /vms/{id}` also has `bytes`, what the source has
sent the target so far (the guest's memory, a pass
over pages the guest dirtied again, and its device state, so it can pass
the VM's memory), and `iteration`, the pass under way. The source writes
them every 2 s or so. `iteration` is 0 for a guest started before this
release (Cloud Hypervisor reports passes only to a VM launched to report
them, and so after its next start or migration), and `dirty_rate` stays
0: Cloud Hypervisor doesn't report it. Stopping, pausing, changing,
placing or deleting the VM answers `409 migrating` until it ends, with
the migration's operation (below) in `details.operation`.
`gxctl migrate <vm> --cancel` cancels it while the guest is still on its
node; once the guest has moved, the migration finishes.

Each migration is also a [long operation](../reference/gxctl.md#long-operations)
of kind `migrate`, once every server runs a release with long operations.
Its id is the VM's `operation` (and its `migration.operation`) while it
runs, and the answer to `POST /vms/{id}/migrate` carries it:

```console
$ gxctl op list --kind migrate --state running
$ gxctl op watch <id>     # its phase, and the memory sent against the VM's
$ gxctl op cancel <id>    # as `migrate <vm> --cancel`, which cancels through it
```

The operation ends `done` when the VM has moved, `failed` with the
migration's reason, or `cancelled` when it stopped after a cancel was
asked. A cancel after the guest has moved changes nothing: the migration
finishes, and the operation ends `done`. Starting the same migration
again (to the same node, or to none) answers the operation running; one
to another node is `409 migrating`, with the running operation in
`details.operation`. A migration started before the upgrade has no
operation, and runs to its end as before.

In the web UI, a running VM's page has **Migrate…** for those with
`migrateVm`. The dialog lists each node: one that can't take the VM
shows why and can't be chosen, and **Where it fits best** leaves the
choice to the scheduler. It asks for the longest pause at the switch.
While the VM migrates, its page shows the phase and the target, with
**Cancel migration** until the guest has moved; with an operation, also
a bar of the memory sent against the VM's and the operation's message
(the pass), and **Cancel migration** cancels the operation; a migration that failed
shows its reason until the next one. The VM's events record each
migration: `MigrationStarted`, then `Migrated`, `MigrationFailed` or
`MigrationCancelled`.

A migration that fails leaves the guest running where it was, with the
reason in `migration.reason`:

| Reason says | What happened | Do |
|---|---|---|
| `on the target: attaching disk … as a delegate` | The target's `hyperstor-vhost` refused the standby attachment: an older hyperstor on the storage nodes, or the volume busy. | Check `hsctl status` and the target's hyperstor version. |
| `on the target: starting the receiving shim` | The target couldn't start Cloud Hypervisor to receive. | The target's control-plane journal has the error. |
| `on the target:` and Cloud Hypervisor's words | The target's Cloud Hypervisor refused the guest: its CPU check, or a release it can't receive from. | `gxctl migrate <vm> --check --node N`; see the target's `console.log` in the VM's runtime directory. |
| `on the source: the copy ended and the guest is still here` | The copy didn't finish: the network between the nodes broke, or it didn't converge within the time limit (900 s). | Retry with a larger downtime, or when the guest writes less memory. |
| `node … stopped reporting` | The source or the target went down during the move. | Check the node; the VM is where the record's phase said. |
| `the guest left node … but didn't start on node …` | The source sent the guest, but the target never ran it. The VM is stopped. | Start it again; report it with both nodes' journals. |

## Node lifecycle

Each node has a phase: `Active`, `Draining`, `Departing` (a detach in
progress), or one of the end states `Departed`, `Removed`, `Forgotten`.
The Cluster page's **Nodes** card shows phase and readiness; a node's
page has an **Operations…** menu for everything below. The `gxctl node`
commands take a node's name or its id.

### A node is down for a while

Nothing to do. Every node, servers included, reports to the leader
every 5 seconds. A node that stops reporting for 40 seconds
(`cluster.node_grace_secs`) becomes not ready, and so do its VMs
(`NodeUnreachable`). Nothing is restarted elsewhere. The node comes back
by itself with its identity.

### Drain

```bash
gxctl node drain node3
gxctl node undrain node3
```

A draining node gets no new VMs. VMs already there keep running; the
command prints what is still on the node. Stop, delete or move them
before removing it: a stopped VM whose disks are on shared datastores
can be [placed on another node](datastores.md#placing-a-stopped-or-lost-vm-again).

### Evacuate

```bash
gxctl node evacuate node3
gxctl node evacuate node3 --no-wait     # start it and return
gxctl node evacuate node3 --cancel      # cancel the node's running evacuation
```

Drains the node, if it isn't already, then moves its running VMs off it
by live migration (`gxctl migrate`, under [Placement](#placement)), one
at a time (set `cluster.evacuate_parallel` for more), the scheduler
choosing each target. It follows the evacuation to its end and lists what happened to
each VM. A VM that can't migrate (its disks aren't on hyperstor, it
passes through a device, no node fits its CPU, …) is left running, never
stopped, and the evacuation ends failed, saying why for each. Stopped VMs
still placed on the node are listed, not moved: place them yourself.
The node stays draining afterwards; `gxctl node undrain` when you are
done with it. `gxctl node evacuate node3 --cancel` stops it: the
migration under way is cancelled (unless its VM has already switched,
when it finishes), and the VMs not reached stay where they are. Each
migration is a `migrate` operation of its own: `gxctl op list --kind
migrate` shows them, and cancelling one alone leaves that VM and carries
on with the rest. `--no-wait` returns once it has started; `gxctl op
list --target node:<id>` finds it later, and `gxctl op watch <id>`
follows it. Evacuating takes `drainNode` on the node, as cancelling one
does, and every server at feature level 6: below it the command is
refused and `node drain` only marks the node.

In the web UI, **Evacuate…** in a node's **Operations…** menu (from
feature level 6, for those with `drainNode`) starts it and opens the
node's page. The page shows the evacuation while it runs: its phase and
message, the VMs dealt with out of those it set out to move, and each
VM with its outcome (`waiting`, `migrating`, `moved`, `left`,
`cancelled`, `stopped` or `gone`), why it was left or where it went, and
its migration's operation id. **Cancel evacuation** cancels it. After it
ends, the page keeps it for an hour (or until **Dismiss**): the VMs left
behind and why, and the stopped VMs still placed on the node.

### Remove an empty node

1. `gxctl node drain node3`, then delete its VMs, disks and node
   networks (or [detach](#detach-a-node-with-its-vms) it with them).
2. `gxctl node remove node3`. Refused while the node holds a VM, disk
   or node network, if it is the only gateway of the shared edge or of a
   project router, or if the Raft voters left would have no majority or
   an even count (`--force` for the even case only).
3. On that host, from your checkout:
   `cargo run -p glidex-install -- --leave`. It refuses until the removal
   has committed, then makes the host standalone again. (On a removed
   server whose control plane still runs, `gxctl cluster leave` does the
   same; an agent has no local API for it.)

Removing a server rotates the CA afterwards: it held the CA key.

### Detach a node with its VMs

```bash
gxctl node detach node3 --map-network lab=lab-standalone
gxctl node detach node3 --abort         # before the node acknowledged
```

The node leaves *with* its VMs, disks and node networks and becomes a
standalone host that owns them. `--with-access` also carries the
projects' users, teams and role bindings (never sessions or tokens).
The node is frozen while the handover runs. Its disks on node-local
datastores other than `local` can't leave with the node: the detach is
refused (`409`) until they are moved to `local`. A node holding
[checkpoints](../user-guide/checkpoints.md) can't detach either
(`409`, naming them) until they are deleted. The Cluster page
shows it under **Detaches**, with the networks it maps or drops by the names
they had when it started, even if they are gone since.

`node detach` follows the detach as a [long operation](../reference/gxctl.md#long-operations)
of kind `detach` on target `node:<id>`, until the node has taken its
bundle and the cluster has let go of it (`Detached: …`), or until it is
aborted (`--abort`, or `gxctl op cancel <id>`) or the node doesn't take its
bundle in time: the node is then `Active` again. Once the cluster has let go,
an abort is refused. `--no-wait` returns once the node is frozen; `gxctl op
list --target node:<id>` finds the operation later.

In the web UI, from feature level 6, **Detach with its VMs…** starts it
and opens the node's page, which shows the detach while it runs (`frozen`, waiting for the
node to take its bundle) with **Abort the detach**, and how it ended for
an hour afterwards. Below feature level 6 a detach has no operation:
the Cluster page's **Detaches** card shows it, and **Abort the detach**
in the node's menu aborts it.

If no server can be reached at all, a node can leave on its own:

```bash
cargo run -p glidex-install -- --leave --keep-resources --offline
```

It asks for confirmation: changes made in the cluster since the node
last synced are lost. Then, on a server, run
`gxctl node detach node3 --departed` so the cluster lets go of it.

### A node is gone for good

1. Make sure it is powered off or fenced. Then:
   `gxctl node forget node3 --fenced` (add `--force` if that leaves an
   even number of voters). Its VMs stay recorded, marked lost; its
   certificate is refused from now on; a forgotten server is rotated out
   of the CA. Lost VMs whose disks are on shared datastores can be
   placed on a live node: `gxctl place <vm>` (or **Place on a live
   node** on the VM's page), then started. A lost VM with a disk on the
   node's own datastores (`local` or another node-local one) can't be
   placed: that disk is on the lost host. See
   [Placing a stopped or lost VM again](datastores.md#placing-a-stopped-or-lost-vm-again).
2. When you no longer want its records:
   `gxctl node purge node3`. This deletes the records of the VMs still
   on it (place the ones you keep first), and of its disks and networks,
   not any files. Disks on shared datastores are not affected.

### A repaired host comes back as itself

A forgotten node, or one whose certificate expired, can rejoin with the
same identity, disks and VMs:

```bash
umask 077
gxctl node rejoin-token node3 > rejoin.token
gxctl node rejoin-token node3 --raft-lost > rejoin.token   # a server whose Raft state is gone
```

Use `--raft-lost` for a server whose `cluster/raft` directory is gone or
older than its last vote: it then returns as a learner with fresh Raft
state. On the host:

```bash
cargo run -p glidex-install -- --rejoin 192.0.2.11:8842 --token-file rejoin.token
```

Add `--node-id <id>` if the host lost its cluster files. A removed or
departed node's id is retired; it joins as a new node instead.

### A host moves to a new address

A node keeps the address it joined with until it rejoins: other nodes
dial it there, its certificate names it, and OVN's tunnels to its VMs
end there. When the host gets a new address, rejoin it with that address.
It stays the same node, with its VMs and disks.

On a server:

```bash
umask 077
gxctl node rejoin-token node3 > rejoin.token
```

Copy the token to the host (mode 0600), then on the host:

```bash
cargo run -p glidex-install -- --rejoin 192.0.2.11:8842 \
  --advertise 198.51.100.7:8842 --token-file rejoin.token
```

On an agent, which serves no API of its own, the installer stops the
control plane, rejoins with it stopped, and starts it again. The tunnel
address follows the new address unless the node had one set apart;
`--tunnel-ip <ip>` sets it. The cluster refuses an address another node
uses (`address_taken`).

The host must reach a server from its new address, and the servers must
reach it there (port 8842, and OVN's Geneve tunnels for cluster
networks). `--rejoin` may name any server the host reaches from there.

### End the cluster

On the last node, after every other node has left:

```bash
gxctl cluster dissolve --force
```

The host becomes standalone with every VM, disk, network and user, and
keeps a final snapshot. Restart the control plane afterwards. The
Cluster page's **Danger zone** has **Leave** (for a removed node) and
**Dissolve**.

## Certificates and the CA

The cluster CA is valid for 10 years, node certificates for one. Nodes
renew their certificates by themselves 30 days before they expire. The
CA rotates by itself after a server leaves and a year before it
expires. To rotate on demand:

```bash
gxctl cluster rotate-ca                  # old CA retires after 7 days, or once every node renewed
gxctl cluster rotate-ca --grace 0        # retire at once
```

`--grace` is in seconds (default 604800, `cluster.ca_rotation_grace_secs`).
Every node trusts both CAs, renews its certificate under the new one,
and the old one retires. A node that was unreachable the whole time
needs a rejoin token. The **Certificate authority** card on the Cluster
page shows the signing CA, its expiry, a rotation in progress, and
nodes not yet renewed; **Rotate** starts one (grace in days there).

`cluster rotate-ca` follows the rotation as a [long operation](../reference/gxctl.md#long-operations)
of kind `rotate-ca` on target `cluster`, with the nodes renewed so far,
until the old CA retires (`Rotated: …`, naming any node still on the old CA).
The rotations the CA starts by itself are operations too, started by
`system:ca`. A rotation started while one runs replaces it, and the running
operation follows the new CA. A rotation can't be cancelled: Ctrl-C stops
following it, not the rotation, and `--no-wait` returns at once. `gxctl op
list --target cluster` finds the operation later.

The **Certificate authority** card shows the rotation's operation while
it runs, rotations the cluster starts by itself (`system:ca`) included:
the nodes renewed under the new CA out of the nodes, and when the old CA
retires. It has no Cancel. After it ends, the card keeps its end for an
hour (or until **Dismiss**), naming any node still on the old CA. This
needs feature level 6; below it, the card shows the rotation from the
CA's state only.

Join tokens pin the CA. A token issued before a rotation fails with
"the server's CA … is not the one the token names": issue a new one.

### The secrets key

Connector secrets are sealed with a key every server holds. Rotate it
with:

```bash
gxctl cluster rotate-secrets-key
```

If a server can't be reached, it stops before re-wrapping anything; run
it again.

## Admitting another organization's tenant

A tenant whose directory is elsewhere (another organization's glidex,
or a host that serves its directory) uses this cluster after a
handshake: you offer, its administrator accepts at their directory.

```bash
# On this cluster, as its operator: who, and which directory (its issuer)
gxctl admission offer acme --directory https://id.acme.example/d/acme
```

It prints an offer token (`gxo_…`) once. Send it to the tenant's
administrator; they run, at their directory:

```bash
gxctl tenant opt-in acme --offer gxo_…
```

In the web UI the same is on the **Admissions** page (*Offers to other
organizations' tenants*: the tenant's slug, its directory's issuer and
how many days, then **Make offer**) and, at the directory, on the
tenant's page (*Clusters of other organizations*: paste the token and
**Accept offer**; **Opt out** leaves). An offer needs this cluster's API
to serve TLS: the directory pins its certificate.

Their directory calls this cluster's API (the address in the token:
`cluster.api_url`, else the web UI's host on port 8841), pinning its
certificate; both sides keep the other's keys and certificate from then
on. The pin is the certificate that address presents, which must be one
a node of this cluster serves: in a cluster, where each server has its
own certificate, set `cluster.api_url` to a server's address. An offer
is refused, saying so, when the address can't be reached or presents
another certificate (a proxy's, say). `gxctl admission directories` lists the directories this cluster
trusts; `gxctl admission remove <tenant>` ends a tenant's admission and
tells its directory; the tenant can opt out from its side too
(`gxctl tenant opt-out acme --cluster <id>`). An offer works once and
lasts 7 days (`--days`, at most 30); `gxctl admission offers` and
`revoke-offer` manage open ones.

Once trust is set up:

- **People and roles.** Every 30 seconds this cluster's leader (or a
  standalone host) pulls a *feed* from each trusted directory. It holds
  the admitted tenants, their projects, members and tenant and project
  roles, and those people's names and whether they are disabled; never
  emails, sign-ins or secrets. The cluster keeps them as that
  directory's records, so policies and quotas work for them as for local
  users, and no one edits them here. Someone removed from the tenant,
  or disabled at their directory, loses access here with the next feed.
  A feed never replaces this cluster's own records.
- **Signing in.** The tenant's people sign in at their own directory.
  The web UI's sign-in page offers **Sign in with &lt;tenant&gt;**,
  which goes to the directory and back. On the API, an access token
  their directory issued for this cluster works too; it is for this
  cluster only. For that,
  the directory must know this cluster's web UI address: it learns it
  when the tenant opts in (the published address, or the first of
  `auth.allowed_origins`). If the address changes, the cluster sends
  the new one with its next report, within a minute. Signing out at the
  directory ends the cluster's sessions made from it with the next feed;
  logging out on this cluster ends, at the directory, the sign-in it was
  made from (and not the person's session there, or on other clusters).
- **Reports.** After each feed, this cluster tells the directory what it
  holds of each of its tenants: the admission (admitted or suspended,
  and the cap), and counts of projects, VMs (and running ones), disks
  (and their GiB) and networks. The tenant's administrators see it on
  the tenant's page under *Clusters of other organizations*, and in
  `gxctl tenant clusters acme`, with the time the directory received it.
  A storage cluster (hyperstor) reports the tenant's storage instead:
  volumes with their provisioned size and the space they actually use,
  buckets with the space their objects take, and S3 keys. The page
  shows them in a *Storage* column. It may also report them per
  project: a project that still holds storage there can't be deleted
  here until a later report no longer lists it.
- **A tenant's storage on a hyperstor cluster.** *Open storage* in that
  column shows, for the tenant's members, the tenant's volumes, buckets
  and S3 keys there, and usage per project. Glidex's server reads them
  from the cluster for the person, with a short-lived token it never
  hands to the browser, so the browser only ever talks to Glidex. The
  cluster shows each person what their own roles there let them see.
  Read-only: the cluster's own management UI administers it
  (the datastore's *Manage cluster* link).

- **When the directory is out of reach.** VMs keep running, and the
  tenant's people keep working with the sessions and tokens they have.
  New sign-ins need the directory. If no feed has come for longer than
  the directory's limit (60 minutes unless you change it), this cluster
  stops accepting that directory's sessions and tokens, since it can't
  know who was removed meanwhile; your own users are not affected. The
  next feed that gets through lifts it. Responses to a directory's
  people carry `X-Glidex-Directory-Lag` (seconds) once its feed is more
  than 90 seconds behind. `gxctl admission directories` (or the Admissions page's
  *Directories of other organizations*) shows each directory's last feed
  and limit;
  `gxctl admission staleness <directory> <minutes>` changes it (`default`
  goes back to `trust.default_max_staleness_minutes` in
  `control-plane.json`).

Feed, sign-in and report requests are signed by the sending side's key
and go to the other side's API with its certificate pinned, on port
8841 both ways: open it between the two organizations' hosts.

When a cluster renews its certificate, it announces the new one in its
report first, and the directory then accepts it. A Glidex cluster does
this by itself: the node serving the cluster's API address keeps serving
the old certificate, the leader announces the new one in its next report
(within a minute), and the node switches once every trusted directory
has taken it. A directory out of reach doesn't hold it for ever: 7 days
before the old certificate expires, the node switches anyway. The log
says `holding a renewed API certificate` when it starts waiting. If a proxy in
front of the API address presents its own certificate, no node matches
it, nothing is announced, and renewals wait for the 7-day fallback.

## Trusting a storage cluster for the whole directory

A cluster of another organization (a hyperstor storage cluster, or
another Glidex cluster) can trust your whole directory once, rather than
one tenant at a time. Its operator makes a **directory offer** (on
hyperstor: `hsctl admission offer --directory <issuer> --admit
open|approval …`; on Glidex: `gxctl admission offer --directory
<issuer> …`, as [below](#offering-trust-to-a-whole-directory); no tenant)
and sends you the token. As the directory's owner, redeem it:

```bash
# Paste the token at the hidden prompt, or keep it in a 0600 file
gxctl directory trust-cluster --auto-opt-in
gxctl directory trust-cluster --offer-file ./offer.txt --auto-opt-in
```

The cluster then calls the directory at its `cluster.api_url`
([configuration](configuration.md)), pinning the certificate that address
presents; in a cluster, set it to a server's own address on a network
the storage cluster reaches.

Each tenant then opts in with no offer of its own, and the cluster
admits it at once (`open`) or after its operator approves (`approval`).
With `--auto-opt-in` the directory opts every tenant in by itself, and
new tenants within a minute; without it, a tenant's administrator runs
`gxctl tenant opt-in <tenant> --cluster <id>` (`gxctl tenant clusters
<tenant> --available` lists the clusters it may use).

```bash
gxctl directory clusters                              # each tenant's status
gxctl directory cluster-set <id> --auto-opt-in on|off
gxctl directory untrust-cluster <id>                  # ends it for every tenant
```

In the web UI, the directory's **Clusters** tab does the same: paste the
offer (the field never shows it back), choose **Opt every tenant in by
itself**, then **Trust cluster**; the list shows each cluster, how it
admits, its **Automatic opt-in** switch, each tenant's status
(*admitted*, *pending*, *refused*) and **Untrust**. A tenant's page lists
the clusters it may opt in to ([Projects](../user-guide/projects.md#clusters-of-other-organizations)).

Only admitted tenants are sent to the cluster: their members, projects
and roles. Turn on `--auto-opt-in` only for a cluster your organization
runs or has agreed to share every tenant with, since each tenant's
consent is then the directory owner's. Treat the offer token as a
password: it is single use, but it lets whoever holds it make this
cluster trust a directory until it expires.

## Offering trust to a whole directory

The other way round: this cluster trusts another organization's whole
directory, and its tenants opt in by themselves, with no offer each.
Make a directory offer: the directory's issuer and no tenant.

```bash
# --admit open (the default): each tenant that opts in is admitted at once
# --admit approval: it waits until you approve it
gxctl admission offer --directory https://id.acme.example/d/acme --admit approval --cap vms=10,vcpus=40
```

Send the token to the directory's owner, who redeems it with `gxctl
directory trust-cluster` (above). `--cap` is the **default cap**: each
tenant admitted gets a copy, which you can change for that tenant later
(`gxctl admission set <tenant> …`); without it, admissions are
unlimited.

```bash
gxctl admission directories                     # each one's setting, default cap, pending and refused tenants
gxctl admission approve <directory> <tenant>    # a pending opt-in: admitted with the default cap
gxctl admission reject <directory> <tenant>
gxctl admission directory <directory> --admit open|approval --cap vms=20
gxctl admission untrust <directory>             # every tenant of it leaves; the directory is told
```

`<directory>` is its `trusted-…` id or its issuer; `<tenant>` its slug
or id. A new default cap applies to tenants admitted from then on; those
admitted already keep theirs. A tenant whose opt-in was refused, or is
still pending, may opt in again at any time: you see one request per
tenant, and a refusal isn't held against a later one. The directory
learns of each decision at once (and with every report). On the
**Admissions** page, *Directories of other organizations* shows the
pending opt-ins with **Approve** and **Refuse**, and **End trust**.

Removing one tenant's admission (`gxctl admission remove <tenant>`)
ends only that tenant's; the directory stays trusted, and the tenant may
opt in again.

## The web UI's address

Agents send browsers to a server's web UI, at the address that server
publishes. By default it is what its glidex-ui answers on: its Tailscale
name when the Tailscale certificate is on, else the first name in
`GLIDEX_UI_HOSTS`, else the host's full name, with port 5173.

On an agent, `https://<agent>:5173/…` answers with a redirect to the same
path on a server's web UI, and its home page goes to that agent's Host
page. Until a server has published its address (just after a join, say),
the agent shows a page listing the cluster's servers instead. API calls
to an agent's web UI are refused with `421 use_a_server`, naming the
server's address; nothing is relayed through the agent.

Behind a load balancer, set the same address on every server, in
`/etc/glidex/control-plane.json`:

```json
{ "cluster": { "ui_url": "https://glidex.example.com" } }
```

It must be `https://host[:port]`, with no path; restart the control
plane after setting it.

That address is then also an accepted origin, the default SSO callback
(register it once with your IdP), and a name each server's web UI
answers to. Servers don't take web UI requests relayed by agents older
than v0.0.4: upgrade such agents together with the servers, or their web
UI stops working. If users sign in with passkeys under
more than one of these names, set their domain as well (see
[Passkeys](authentication.md#the-passkeys-domain)).

### Behind a load balancer or tunnel

Besides `cluster.ui_url`, a load balancer in front of several servers
needs these:

- **The same build on every server.** The UI's page names its script
  files by a hash of their contents, so a page from one server can't load
  its scripts from a server with another build (`404` on
  `/assets/index-….js`). Two hosts building the same commit can still
  produce different files. Build once and install that build everywhere
  (`./target/release/glidex-install --prebuilt` in a workspace holding it), and turn on
  session affinity by cookie in the load balancer, which also covers a
  rolling upgrade.
- **Sign-ins per server.** A password (PAM) sign-in belongs to the server
  that checked it: the same Unix account on two servers is two sign-in
  methods, and a sign-in on a server where the account isn't linked yet
  makes a new user without roles. Link the account on every server to
  its user once (`gxctl user link alice pam alice --all-nodes`; see
  [Linking a sign-in](authentication.md#linking-a-sign-in-to-a-user)),
  or give the roles to each user. If the servers share one account
  database (LDAP, say), set `cluster.shared_local_accounts` instead:
  an account name is then the same person on every node.
- **The browser's address.** A tunnel daemon on the server (Cloudflare's
  `cloudflared`) connects to the UI from `127.0.0.1`. Set
  `GLIDEX_UI_CLIENT_IP_HEADER` to the header it puts the browser's
  address in, so the audit log and per-client rate limits see users, not
  the tunnel:

  ```ini
  # sudo systemctl edit glidex-ui
  [Service]
  Environment=GLIDEX_UI_CLIENT_IP_HEADER=CF-Connecting-IP
  ```

  The header counts only on connections from the host itself, so a
  browser can't choose its own address with it.
- **Scripts the load balancer adds.** The UI's Content-Security-Policy
  allows its own scripts only. A script a proxy injects into the page,
  such as Cloudflare's Web Analytics beacon, is blocked and logged in the
  browser's console; turn the injection off in the proxy instead.
- **The proxy's caching.** The UI marks its `/assets/` files immutable
  (their names change with their contents) and everything else, errors
  included, `no-cache`. A proxy that sets its own browser cache time
  instead (Cloudflare's *Browser Cache TTL*) can keep a `404` in browsers
  for hours, such as one served while a server was being upgraded. Set
  it to respect the origin's headers.
- **Requests need no affinity.** Apart from the script files above,
  any server can take any request: a server
  forwards writes to the leader with the page's `Origin` and, for account
  changes, passkeys and sign-ins through an identity provider, its
  cookies. The leader runs both ends of a sign-in through an identity
  provider (its start and the provider's callback), so the callback may
  reach another server than the start did. It also issues and redeems
  console tickets, so the ticket and the console's WebSocket may reach
  different servers. A ticket lasts 30 seconds; if the leader changes
  in that time, open the console again.

## Rolling upgrades

Upgrade one node at a time: agents first, then servers. On each host,
update the checkout and re-run the installer (see
[Maintenance](maintenance.md#updating)). VMs keep running while the
control plane restarts. An agent stopped in the middle of reporting a
status sends that report once it is back.

`gxctl cluster status` shows each node's version and feature level. The
cluster runs at the lowest feature level any server reports, and uses
new formats only once every server has them. Keep servers within one
release of each other while you upgrade, and finish the round before
starting the next.

Releases and their feature levels:

| Release | Feature level | What waits for every server to have it |
|---|---|---|
| v0.0.9 | 2 | |
| v0.0.10 | 7 | Long operations (level 3–6): image pulls, disk moves and migrations followed as operations, and `evacuate`, `detach` and `rotate-ca` as operations. Checkpoints and forks (level 7; the VM's own node needs it too). |

While you upgrade from v0.0.9, the cluster runs at level 2: pulls,
disk moves and migrations run as before, without an operation (a
migration already running when the last server upgrades finishes
without one); `POST /nodes/{id}/evacuate` answers `503`, a detach has
no operation to follow, and checkpoints are refused. All of these work
once every server runs v0.0.10. See also
[Upgrading from v0.0.9](installation.md#upgrading-from-v009).

<!-- TODO(verify): the "servers at N, agents at N or N-1" rule is not enforced in code; confirm the supported version skew. -->

The installer also brings a node's OVN up to the version the cluster's
`ovn-northd` runs. A node whose OVN is older gets no VMs on cluster
networks; the Cluster page names it.

## Backups and lost quorum

On a server, take a snapshot of the replicated database regularly:

```bash
gxctl cluster snapshot glidex-$(date +%F).gxsnap
```

The file is written 0600: it holds credential and token hashes. Store it
like the database itself. The Cluster page's **Certificate authority**
card also offers **Download a cluster snapshot**.

If a majority of servers is destroyed, the cluster can't elect a
leader. Recover from one surviving server:

1. On that server, stop the control plane (VMs keep running):
   `sudo systemctl stop glidex-control-plane`.
2. Start a single-voter cluster from its own database, or from a
   snapshot. Copy the snapshot where the `glidex` user can read it
   (`sudo install -o glidex -g glidex -m 0600 glidex-….gxsnap
   /var/lib/glidex-control-plane/latest.gxsnap`), then:

   ```bash
   sudo -u glidex env HOME=/var/lib/glidex-control-plane \
     /usr/local/bin/glidex-control-plane --force-new-cluster --from /var/lib/glidex-control-plane/latest.gxsnap
   ```

   Leave out `--from` to use its local database. Then
   `sudo systemctl start glidex-control-plane`.
3. Re-join the other servers with `--rejoin` and tokens made with
   `gxctl node rejoin-token <node> --raft-lost`.
4. With OVN on, OVN's own databases need the same: on a surviving
   server, convert its northbound and southbound database files to
   standalone (`ovsdb-tool cluster-to-standalone`), then re-cluster the
   servers.

<!-- TODO(verify): step 4 (OVN NB/SB recovery) is not exercised by the test suite; confirm the exact procedure and file locations before publishing more detail. -->

## Cluster networks on OVN

With OVN off, every network lives on one node. With OVN on, *cluster
networks* span every node: VMs on different nodes share them over
Geneve tunnels, and NAT cluster networks leave through a shared edge.
Node networks and their VMs are not affected either way.

### Turn OVN on

Every node needs OVN installed (the default). If the Cluster page's
**OVN** card lists a node as missing it, re-run the installer there with
`--ovn`. Then **Enable OVN…** on that card. Every node follows within a
minute, without a restart: servers start OVN's databases, every node
becomes a chassis. From the command line: `gxctl cluster ovn on`.

You can instead set it in a server's `/etc/glidex/control-plane.json`
(`"cluster": {"ovn": {"enabled": true}}`) and restart the control plane;
saving in the UI makes the setting the cluster's.

With OVN on, the **OVN** card shows tunnels between nodes, and nodes
whose OVN is out of date. **OVN settings…** holds the rest. **Disable
OVN…** is there too, once no cluster network is left (`gxctl cluster ovn
off`).

### OVN settings

| Field | Meaning |
| --- | --- |
| DNS servers for guests | Resolvers handed to guests on cluster networks; default: the hosts'. |
| NAT supernet | Where NAT cluster networks get their subnets; default `10.89.0.0/16`. |
| Underlay MTU | The MTU of the network between nodes; default 1500. Cluster networks get 58 bytes less, for the Geneve header. |

### The shared edge

NAT cluster networks reach the outside through a logical router on
*gateway nodes*, with one outside address. Tick **Shared edge for NAT
cluster networks** in **OVN settings…** and fill in:

| Field | Example | Meaning |
| --- | --- | --- |
| Physical network | `uplink` | The LAN the edge sits on; each gateway node maps it to a bridge. |
| External network | `192.0.2.0/24` | That LAN's subnet. |
| Gateway | `192.0.2.1` | The LAN's router. |
| Edge address | `192.0.2.50` | The edge's own address on the LAN; NAT traffic leaves with it. |
| Pool for VPC routers (optional) | `192.0.2.64/26` | Outside addresses for project routers that get their own. |
| Gateway nodes, by priority | node1, node2 | Where the edge runs; the next takes over if one fails. |

The fields are prefilled from what the nodes report (their uplinks,
addresses and routes); **Suggest values** fills them again, with notes
on anything uncertain. Each gateway node must map the physical network
and have `br-int` on the kernel datapath; see
[Host networking](host-networking.md#clusters-ovn-on-the-host). Use
addresses on the LAN that nothing else uses.

From the command line, `gxctl cluster ovn` shows the settings, and
`gxctl cluster ovn edge --gateway-nodes node1,node2` changes only the
gateway nodes, keeping every other setting (the other edge fields have
flags of their own); `gxctl cluster ovn edge --clear` removes the shared
edge. Over the API, `PUT /cluster/settings/ovn` replaces all of the OVN
settings: send back what `GET` returned under `settings` with your change
(its `updated_by` and `updated_at` are ignored).

The same settings can be given in a server's `control-plane.json`
under `cluster.ovn` (`edge` with `physnet`, `external_cidr`, `gateway`,
`external_ip`, `external_pool`, `gateway_nodes`); the OVN settings
dialog says when it is showing the file's values.

Projects can have their own routers, each with its own outside address
from the pool, and attach their NAT or isolated networks to them; see
[Networks](../user-guide/networks.md).

## The Cluster page

The web UI's **Cluster** page (in the side menu) shows, on a cluster:

- the cluster id and feature level, and **+ Add node**;
- warnings for ports that don't answer, a CA rotation under way, and
  detaches in progress;
- **Nodes**: role, phase, readiness, address, version and VM count;
  click a node for its Host page (below);
- **Pending imports** and **Detaches**;
- **Raft**: state, term, leader, voters and learners;
- **Slow operations**, only while there are any: long operations that
  are retrying (3 failed tries or more) or near their deadline, each
  with its id, kind, target and why
  ([REST](../api/rest.md#get-systemoperations));
- **OVN**: on/off, tunnels, settings;
- **Certificate authority**, with a CA rotation's progress (from
  feature level 6), and the **Danger zone**.

On a standalone host it shows **This host** (name, phase, readiness,
CPUs, memory and VM count, with a link to the host's own page),
**Slow operations** while there are any, and offers **Make this host a
cluster**.

### Host pages

Each host has a page at `/hosts/<node>`; **Hosts** in the side menu
opens the Cluster page's node list (on a standalone host, its one page),
and every link to a node leads there. A host's page shows:

- capacity, versions, KVM / IOMMU / DPDK, the `br-int` datapath and
  physical networks;
- **Topology**: its NUMA nodes and PCI devices (see [PCI
  passthrough](pci-passthrough.md));
- **Networking**: that host's Open vSwitch, bridges and uplinks (see
  [Host networking](host-networking.md)), shown once the host is ready;
- its VMs and disks, the **Roles on this host** card (see [On one host
  of a cluster](access-control.md#on-one-host-of-a-cluster)), and the
  **Operations…** menu;
- from feature level 6, the node's [evacuation](#evacuate) and
  [detach](#detach-a-node-with-its-vms) while they run, with their
  progress and Cancel, and for an hour after they end.

The server whose web UI you use runs a host's requests on that host, so
every host, agents included, is managed from any server's web UI. What
you may do there follows your roles on that host. The old
`/cluster/nodes/<node>` addresses lead to the same pages.
