---
name: glidex-admin
description: Run a Glidex host or cluster as its administrator. Install and upgrade with glidex-install; check health and logs; create, join, drain, evacuate, remove and recover cluster nodes; give roles and quotas; set up datastores, host networks and PCI/GPU pools; back up; troubleshoot. Use for operating Glidex itself. For working with VMs in a project use glidex-user; for changing Glidex's code use glidex-dev.
---

# Administering Glidex

Hosts are shared: what you do here can reach everyone's VMs. Look first,
say what you will run and what it affects, and get a go-ahead for each
change.

`gxctl <command> --help` is right for the installed version. When it and
this page differ, follow it. The [glidex-user](../glidex-user/SKILL.md)
skill covers VMs, images and disks.

## Look first (safe, read-only)

```bash
gxctl version && gxctl whoami
gxctl cluster status        # leader, versions, ports; says if standalone
gxctl nodes
gxctl datastore list
gxctl op list --state running
systemctl --failed
systemctl status glidex-control-plane glidex-netd glidex-stord glidex-ui
journalctl -u glidex-control-plane --since -1h | grep -E 'WARN|ERROR'
```

## Rules

- **Ask each time before**: installing or upgrading, restarting a
  service, any `node` or `cluster` change, giving or removing a role,
  changing networks or datastores, deleting anything. A yes covers what
  it named, not the next step.
- **Secrets stay out of commands, chats and logs.** Join tokens go to a
  0600 file and are deleted after use. Connector secrets and passwords
  are typed by a person at the hidden prompt, or read from a file.
  Snapshots and `glidex.db` hold credential hashes: store them like keys.
- **Never start or stop `glidex-vm@…` units yourself**, or kill a
  hypervisor. The control plane owns them: use `gxctl start` and `stop`.
- **`--force`, `--fenced`, `--yes` and `--purge-user-data` skip a safety
  check.** Say what the check protects before you use one.
- Some changes need a login from the last few minutes
  (`reauth_required`): the person logs in again.

## Install and upgrade

```bash
git clone https://github.com/CMKL-APEX/glidex.git && cd glidex
cargo run -p glidex-install        # install; run again to update
```

It changes only what is missing or outdated, and running VMs keep
running. Read `installation.md` for the release's upgrade notes first.

In a cluster, one node at a time, **agents first, then servers**. After
each, wait for `gxctl cluster status` to show the node on the new version
before the next. Finish one release before starting another.

## Cluster nodes

| Situation | Do |
|---|---|
| First server | `gxctl cluster init --force`: can't be undone |
| Add a host | On a server: `umask 077; gxctl cluster join-token --role agent > join.token`. On the host: `cargo run -p glidex-install -- --join <server>:8842 --role agent --token-file join.token` |
| Make a server a voter | `gxctl cluster promote <node>`; keep an odd number |
| Host maintenance | `gxctl node evacuate <node>` drains it and live-migrates what can move. VMs it can't move keep running there, with the reason. Afterwards `gxctl node undrain <node>` |
| Node down for a while | Nothing: it comes back by itself. Don't forget it |
| Remove an empty node | `gxctl node drain`, clear it, `gxctl node remove <node>`, then `glidex-install -- --leave` on the host |
| Gone for good | Power it off or fence it **first**, then `gxctl node forget <node> --fenced`. If it still runs, two copies of a VM could write one disk |
| Repaired host | `gxctl node rejoin-token <node>` (`--raft-lost` if its Raft state is gone), then `glidex-install -- --rejoin …` |
| Most servers lost | Follow *Backups and lost quorum* in `clusters.md` step by step |

`gxctl migrate <vm> --check` says whether and where a running VM can
move, without moving it.

## Access

Give the smallest role that does the job, to a team rather than a person
where you can.

| Need | Command |
|---|---|
| Work in a project | `gxctl binding add <project> viewer\|operator\|editor\|owner user:<id>` |
| Run the hosts | `gxctl system-binding add net-admin\|image-admin\|auditor\|system-admin user:<id>`, with `--node <node>` for one host where allowed. First `gxctl tenant add-member admin user:<id>` |
| Manage users and tenants | `gxctl directory bind local directory-admin user:<id>`: `system-admin` doesn't include it |
| Limits | `gxctl project quota <project> vms=10 vcpus=32` |
| Who did what | `gxctl audit --limit 50` |

## Troubleshoot

1. Services and their logs: `glidex-control-plane` (API, VMs),
   `glidex-netd` (networks), `glidex-stord` (LVM-thin, devices),
   `glidex-ui`, `glidex-authd` (passwords), `glidex-vm@<vm-id>` (one VM).
2. One VM: `gxctl get`, `gxctl events`, then its unit's journal.
3. Datastore not reached: `gxctl datastore show <ds>` gives each node's
   reason. Networks: `gxctl ovs status`. Devices: `gxctl pci`.
4. Cluster not committing: `gxctl cluster status` shows `STALLED`; check
   TCP 8842 between servers.
5. Look the error code up in `troubleshooting.md`.

Collect the evidence before you restart anything: a restart can clear
the state that explains the problem. Leave names, addresses and tokens
out of a public issue.

## Back up

- Standalone: stop `glidex-ui` and `glidex-control-plane` (VMs keep
  running), copy `glidex.db` **with** `secrets.kek`, `tls/`,
  `/etc/glidex` and `/var/lib/glidex/netd.db`, start them again.
- Cluster: `gxctl cluster snapshot glidex-$(date +%F).gxsnap` on a
  server.
- Neither holds disks: back those up apart. Keep backups encrypted.

## Read more

The operator guide, at <https://cmkl-apex.github.io/glidex/docs/> or in
the repository under `docs/public/src/operator-guide/`:
`installation.md`, `configuration.md`, `clusters.md`, `access-control.md`,
`authentication.md`, `tls.md`, `host-networking.md`, `datastores.md`,
`pci-passthrough.md`, `host-resources.md`, `metrics.md`, `maintenance.md`,
`troubleshooting.md`.
