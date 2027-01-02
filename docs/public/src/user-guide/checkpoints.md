# Checkpoints and forks

A **checkpoint** is a running VM's memory and disks at one instant. A
**fork** is a new VM restored from a checkpoint: it starts where the VM
was, with its programs running and its files as they were, while the VM
goes on. Agents use forks to try several paths from the same state, and
people use them to copy a set-up machine without booting it again.

This is agent sandboxes' first stages (spec/33-agent-sandboxes.md, SB1
and part of SB2). What it doesn't do yet is listed at the end of this page.

## What can be checkpointed

A VM can be checkpointed when:

- it is running;
- it is a Cloud Hypervisor or Pylon VM (not QEMU); a Pylon VM must have
  been started on a Pylon that can snapshot (Pylon v0.0.12 or later);
- it has no PCI devices passed through to it (no GPUs);
- all its disks are on a `hyperstor` datastore;
- in a cluster, every server runs v0.0.10 or later (feature level 7),
  and so does the VM's own node: an agent on an older release is sent no
  checkpoints.

Otherwise taking one is refused (`409`), saying why. A Pylon VM started
on an older Pylon isn't refused up front: its checkpoint fails without
pausing it, saying to restart it on a newer Pylon. Pausing such a VM
could stop it.

You need the VM project's `operator` role (or `editor` or `owner`). The
permissions are `checkpointVm` and `forkCheckpoint`
([Access control](../operator-guide/access-control.md)). Anyone who can
see the VM can see its checkpoints.

## Take a checkpoint

```bash
gxctl checkpoint take sandbox
# Checkpoint: 3f2c…  ready     sandbox on node-a, 2026-12-13 09:12 UTC, paused 480 ms, filesystem-consistent
```

The VM's node pauses the VM, saves its memory, snapshots its disks, and
resumes it. The pause is about half a second per GiB of the VM's memory;
the line shows how long it was. `--no-wait` returns at once, with the
checkpoint `pending`.

When the VM's guest agent, `glidex-agent`, is running (see *With the
guest agent* below), it first flushes and freezes the guest's
filesystems: each mounted, writable ext2/3/4, XFS, Btrfs or F2FS
filesystem, the root last. The checkpoint is then **filesystem**
consistent: the disks hold everything the guest had written, as after a
clean `sync`. Once the VM runs again the agent thaws them. If the agent
doesn't freeze them within 5 s, the checkpoint goes on without; the
agent thaws them by itself 30 s after freezing, whatever happens, so
the guest's disks are never left stuck.

Without the agent, or without its answer in time, the checkpoint is
**crash** consistent: the disks are as they would be after a power cut
at that instant, and the memory matches them. The checkpoint's line in
gxctl (`filesystem-consistent` or `crash-consistent`), and the API's
`consistency`, say which it got. The guest's journal
(`journalctl -u glidex-agent`) shows each freeze and thaw.

`gxctl checkpoint list sandbox` lists a VM's checkpoints,
`gxctl checkpoint show <checkpoint>` shows one with its disks' snapshots.

## Fork it

```bash
gxctl fork 3f2c… --count 3
# Forked: sandbox-fork-1, sandbox-fork-2, sandbox-fork-3
#   Their NICs are down: nic-up <name|id> <index> brings one up.
```

`--count` is 1 to 16 (default 1). The forks start at once. Each is an
ordinary VM in the same project:

- **Name:** `<root>-fork-<n>`, with the next free numbers. The root is the
  first VM of the lineage: forks of `sandbox-fork-1` are named
  `sandbox-fork-4`, `sandbox-fork-5`, and so on.
- **Place:** the checkpoint's node.
- **Disks:** a copy-on-write clone of each of the checkpoint's disks, on
  the same datastore. The fork owns them; they go when it is deleted.
- **Configuration:** the VM's as it is now: vCPUs, memory, networks,
  restart policy.
- **NICs:** on the same networks, with MACs of their own, and **held
  down**: nothing goes in or out until the fork has made itself its own
  (below).
- **Pylon:** a Pylon VM's forks register with `pylond` under their own
  ids and get cores from it as a booting VM does.
- **First start:** restored from the checkpoint rather than booted.
  `gxctl get` shows `Restore: pending` until the guest runs; later starts
  boot from its disks as any VM does.

`gxctl get sandbox-fork-2` shows its lineage:

```text
  Fork of:    sandbox, checkpoint 3f2c…
  Post-fork:  done: the guest agent made it its own; its NICs are up
```

`Post-fork:` is described under [The fork's network](#the-forks-network).

A fork can be checkpointed and forked in turn; its forks are in the same
family, named under the same root.

Forking is all or none. It is refused (`409`) when:

- the checkpoint isn't ready;
- the VM's disks changed since the checkpoint (a disk added or removed);
- the family would have more than 16 forks, or the node more than 64;
- the project's quotas (vCPUs, memory, disk) would be passed.

## The fork's network

A fork's guest is a copy of its parent's: it still has the parent's
hostname, MAC address, IP address, SSH host keys and `machine-id`. On
the network it would talk as its parent. Its kernel's random number
generator is reseeded as it resumes, if the guest has the `vmgenid`
driver (Ubuntu's kernels do), but programs that seeded their own
generator keep their parent's state. That is why glidex holds each of its NICs down: the port is
plugged in but receives and forwards nothing until it is brought up.

### With the guest agent

When the VM's guest agent, `glidex-agent`, was running as the checkpoint
was taken, each fork does this itself within seconds of resuming. A VM
gets the agent in its seed unless it was created with
`--no-guest-agent`; one created before glidex had the agent has none
(see [VMs](vms.md)). The agent, in the fork:

- thaws the filesystems it froze for the checkpoint (the fork wakes up
  as its parent was, frozen);
- mixes 64 random bytes from the host into the kernel's generator;
- sets each interface's MAC address to the fork's, drops the parent's
  addresses, and changes netplan's MAC matches to follow;
- writes a new `machine-id` and new SSH host keys, and restarts `ssh`;
- sets the hostname to the fork's name (and its `127.0.1.1` line in
  `/etc/hosts`);
- sets the clock to the host's;
- drops the parent's DHCP leases and neighbour entries;
- writes the fork's VM id to `/run/glidex/generation`: a program that
  keeps secrets of its own can watch that file and make new ones.

It then tells glidex, which brings the fork's NICs up, and the fork asks
for its own addresses. The API's `post_fork` on the fork says how it
went (`gxctl get` shows it as `Post-fork:`): `pending` while glidex
waits, `done` once its NICs are up, or `timed_out` if the agent hasn't
reported within 60 s, and then its NICs stay held; bring them up by
hand as below. Each change is also an event
on the VM.

Programs in the fork that seeded their own random generator, or hold
tokens they were given, still have their parent's: the generation file
is how they learn to start again.

### Tokens in a fork

A fork asks `glidex-metad` for its own identity and glidex tokens, as
any VM does (see [VMs](vms.md)). The tokens its parent held are in its
memory too, and stay valid until they expire. To make that window and
the fork's own tokens short, give the checkpoint a token lifetime,
5 minutes to an hour:

```bash
gxctl checkpoint take sandbox --token-ttl 5m
# Checkpoint: 7a01…  ready     sandbox on node-a, …, forks' tokens at most 300 s
```

In the API it is `{"token_ttl": 300}`, in seconds, on
`POST /vms/{id}/checkpoints`.

Its forks, and their forks in turn, then get tokens of at most that
lifetime, and may ask for identity tokens from 5 minutes
(`?ttl=300`), which other VMs can't. `gxctl get` on a fork shows it on
the `Fork of:` line (`tokens at most 300 s`), the API as
`fork_of.token_ttl`. The parent's own tokens keep their usual lifetime.

### Without it

A fork of a VM whose agent wasn't running (one created before the agent,
or with `--no-guest-agent`) keeps its NICs held, and its `post_fork` is
`none` (`Post-fork:  none` in `gxctl get`). Before you bring a NIC up, make the guest itself, from its
[console](console.md):

- set the interface's MAC address to the fork's (`gxctl get` shows it on
  the `NIC` line), and get a new address;
- give it its own hostname, `machine-id` and SSH host keys, if anything
  relies on them.

Then:

```bash
gxctl nic-up sandbox-fork-2 0
```

The NIC comes up on the running VM, without a restart. Its index is its
place in `gxctl get`, from 0. The API is
`POST /vms/{id}/nics/{index}/up`, and needs `updateVm`.

## Delete

Delete in this order: the forks, then the checkpoint, then the VM.

- A checkpoint with forks can't be deleted (`409`, naming them).
- A VM with checkpoints can't be deleted (`409`, naming them).

```bash
gxctl delete sandbox-fork-1
gxctl checkpoint rm 3f2c…
```

Deleting a checkpoint removes its memory file and its disk snapshots.

A deleted fork's disks go to hyperstor's trash, where an operator can
restore them, until you delete the checkpoint: that purges them for
good, as they hold its snapshots.

## Not yet

- Families with a lifetime and their own quota, and keeping a fork
  (SB3).
- Forks on another node (SB4).
- Forks in the web UI, and usage per family (SB5).
- A fork whose VM's vCPUs or memory changed since the checkpoint runs
  with the checkpoint's in the guest, but glidex records the VM's current
  ones.

## API

The REST calls are in the [REST reference](../api/rest.md) under VMs;
each has an RPC twin in `glidex.vm.v1.VmService`
([RPC reference](../api/rpc.md)):

| Call | What |
|---|---|
| `POST /vms/{id}/checkpoints [{token_ttl}]` | Take a checkpoint |
| `GET /vms/{id}/checkpoints` | A VM's checkpoints |
| `GET /checkpoints/{id}`, `DELETE /checkpoints/{id}` | One checkpoint |
| `POST /checkpoints/{id}/forks {count}` | Fork it |
| `POST /vms/{id}/nics/{index}/up` | Bring a NIC up |
