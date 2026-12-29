---
name: glidex-user
description: Use Glidex virtual machines with gxctl. Create, start, stop, connect to, checkpoint, fork and delete VMs; pull or upload images; manage disks, networks and guest credentials; read usage; find out why a VM isn't ready. Use when someone wants to work with their own VMs or project on a Glidex host or cluster. For installing Glidex, nodes, roles or datastores use glidex-admin; for changing Glidex's code use glidex-dev.
---

# Using Glidex with gxctl

`gxctl` is Glidex's command line. Given a command, it runs it and exits:
0 when it worked, 1 on an error or wrong usage, 2 when it can't set up
its connection.

`gxctl <command> --help` is right for the installed version and needs no
server. When it and this page differ, follow it.

## Before you change anything

```bash
gxctl version         # this gxctl, then the server
gxctl whoami          # who you are, your roles, your default project
gxctl project list
```

- **On the host** you are your Unix user, with no login, if you are in
  `glidex-users`.
- **From another machine**, a person logs in once:
  `gxctl auth login --url https://<server>:8841`. It can open a browser
  or ask for a password, so ask them to run it.
- **Pick the project** with `-p <project>` on each command. Don't change
  someone's default (`project use`) unless they ask.

## Rules

- **Ask before you delete or stop.** `delete`, `disk rm` and `image rm`
  can't be undone. `delete` takes the VM's own root disk too, unless
  `--keep-disk`. `stop` is like pulling the plug; prefer
  `stop --graceful`. Use `--yes` only once the person has agreed to that
  VM or disk by name.
- **Never handle passwords or tokens.** `credential-add`,
  `credential-passwd` and `auth login --token` ask with hidden input: let
  the person run them. `token create` prints its secret once: don't run
  it where the output is kept.
- **Don't use interactive commands**: bare `gxctl`, `create` with no
  flags, and `connect`. Use `create` with flags, and `log` for the
  console's output.

## Create a VM

```bash
gxctl image list                      # is there an image? if not:
gxctl image catalog
gxctl image pull ubuntu-26.04

gxctl networks --usable               # networks this project may use
gxctl credentials                     # a login for the guest

gxctl -p lab create web1 --image ubuntu-26.04 --disk-size 20 \
  --vcpus 2 --memory 4G --network default --credential alice --start
gxctl get web1                        # its state and address
```

- Without a credential nobody can log in to the guest. If there is none,
  ask the person to run `gxctl credential-add`.
- Without `--start` the VM is made stopped.
- What you leave out takes a default: 1 vCPU, 512 MiB, a 10 GiB disk,
  Cloud Hypervisor.
- GPUs: `--gpus <count>[:<pool>]`. `gxctl pci pools --project <p>` shows
  what the project may use and how many are free.

## Everyday commands

| To | Run |
|---|---|
| List, inspect | `list`, `get <vm>`, `events <vm>`, `stats <vm>` |
| Start, stop | `start <vm>`, `stop <vm> --graceful [secs]` |
| Read the console | `log <vm>` |
| Resize | `scale <vm> --vcpus N`, `memory <vm> 8G` (from the next start) |
| Disks | `disk list`, `disk create <name> --size-gib N`, `attach-disk <vm> <disk>`, `disk resize <disk> <GiB>` |
| Networks | `network create <name> --project P`, `attach-network <vm> <net>` |
| Checkpoint and fork | `checkpoint take <vm>`, `checkpoint list <vm>`, `fork <checkpoint> --count N`, then `nic-up <vm> <index>` |
| Own images | `image upload <file> --name N`, `image share <image> <project>` |
| Long work | `op list`, `op watch <id>`, `op cancel <id>` |
| Usage | `usage --by vm`, `project show <p>` for quotas |

Disks and NICs added to a running VM apply from its next start.
Resizing a disk down gives back only unpartitioned space at its end.

## When a VM isn't working

1. `gxctl get <vm>` says why it isn't ready.
2. `gxctl events <vm>` says what happened: starts, exits, restarts.
3. `gxctl log <vm>` shows what the guest printed.
4. An image, disk or network it needs: `image list`, `disk show <disk>`,
   `network show <net>`.

| Error code | Usually means |
|---|---|
| `unauthenticated` | No login, or it expired: the person logs in again |
| `forbidden` | A role is missing: compare `gxctl whoami`, ask an owner or administrator |
| `not_found` | Often the wrong project: check `-p` |
| `quota_exceeded` | The project is at a limit: `gxctl project show <p>` |
| `invalid_state` | The VM can't do that now: check `gxctl get <vm>` |

Don't delete and recreate a VM to get past an error: its disk goes with
it. If the cause is on the host (`netd_unavailable`,
`hypervisor_error`, `cluster_unavailable`), an administrator has to look.

## Read more

At <https://cmkl-apex.github.io/glidex/docs/>, or in the repository under
`docs/public/src/`:

- `quick-start.md`, `concepts.md`
- `user-guide/`: `vms.md`, `images-and-disks.md`, `networks.md`,
  `credentials.md`, `checkpoints.md`, `kernel-boot.md`, `logging-in.md`,
  `usage.md`
- `reference/gxctl.md`: every command; `api/README.md`: REST and RPC
