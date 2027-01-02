# gxctl

`gxctl` is the Glidex command-line client. It runs as an interactive
shell, or runs one command and exits:

```bash
gxctl                                   # interactive shell: gxctl> …
gxctl list                              # one command, then exit
gxctl --project lab disk list
gxctl --url https://host.example.org:8841 auth login --oidc
```

One command exits 1 when it prints an error or its usage line (an
unknown command, a missing argument, a request that fails), 2 when gxctl
can't set up its connection (no usable socket, URL or profile, or a
profile bound to another cluster), and 0 otherwise, so a script can tell.

In the shell, `help` (or `?`) lists the commands, Tab completes command
names, subcommands and file paths, and `exit` (`quit`, `q`) leaves.
Words can be quoted: `project create lab --description "Lab VMs"`.
Noun commands also answer to their plural (`images`, `projects`,
`tenants`, …), and many subcommands to short forms (`ls`, `rm`).

`gxctl --help` shows the global options. A command's `--help` (or
`-h`), and `help <command>`, show that command's usage lines and never
run it: `gxctl audit --help`. `gxctl help` gives the full list. Help
needs no server. Both are authoritative over this page.

## Global options

| Option | Environment | Effect |
|---|---|---|
| `--socket <path>` | `GLIDEX_SOCKET` | Talk to this Unix socket. Default: the first that exists of `/run/glidex-cp/api.sock`, `$XDG_RUNTIME_DIR/glidex/api.sock`, `/tmp/glidex-<uid>/api.sock`; with none, `https://localhost:8841` |
| `-s`, `--url <url>` (alias `--server`) | | Talk to a control plane over HTTPS instead, e.g. `https://host.example.org:8841`. Wins over `--socket`. Plain `http://` only to loopback |
| `--profile <name>` | `GLIDEX_PROFILE` | Use this login profile instead of the current one |
| `-p`, `--project <id\|name>` | `GLIDEX_PROJECT` | Project for creates, lists and name lookups; default: your default project (`project use`) |

Other environment variables:

| Variable | Effect |
|---|---|
| `GLIDEX_TOKEN` | API token to send over HTTPS; wins over the saved one |
| `GLIDEX_CA_CERT` | A PEM file to trust, e.g. a copy of the host's `/run/glidex-cp/tls.crt` |
| `GLIDEX_CONFIG` | Path of the profile file (default `~/.config/glidex/config.json`); empty means no profile file, which is what CI should use |
| `GLIDEX_TLS_INSECURE=1` | With a profile that has no pinned fingerprint or CA: skip certificate checks for this run, with a warning. For throwaway test setups only: anyone on the network path can read your token |
| `GLIDEX_UI_URL` | What `ui` prints (default `https://localhost:5173`) |

## Connecting and logging in

- **On the host**, `gxctl` uses the Unix socket and you are your Unix
  user: no login. You need to be in `glidex-users` (or `glidex-admin`
  for administration).
- **From another machine**, log in once with `auth login`, which saves a
  *profile* (target URLs, TLS trust and token) in
  `~/.config/glidex/config.json` (mode `0600`). Later runs use the
  current profile. The older `login` command saves just a token in
  `~/.config/glidex/token`.
- A self-signed server certificate is either trusted through
  `GLIDEX_CA_CERT`, or pinned by fingerprint at `auth login` (compare it
  with the one the server printed at start).
- **On a cluster agent**, which has no API of its own, other commands
  fail with *this host is a cluster agent: it has no local API*; `auth
  login`, `auth use`, `auth profiles` and `auth trust` still run. Log in
  to a server: `gxctl auth login --url https://<server>:8841`.

See [Logging in](../user-guide/logging-in.md).

| Command | Effect |
|---|---|
| `auth login [--url U]… [--profile P] [--directory [ID] [--via PROFILE] \| --oidc \| --token \| --pam-user U] [--connector ID]` | Log in and save a profile. `--server U` is the same as `--url U`. `--directory`: device flow at a glidex directory (default `local`); `--via`: the profile of another organization's directory servers; `--oidc`: device flow in a browser; `--token`: paste a token (read without echo); `--pam-user`: a password login. Also `--pin sha256/…` (expected fingerprint), `--insecure`, `--rebind`, `--use` (make it current), `--name N` / `--days N` (the token's name and lifetime), `--non-interactive`. A `--url` no profile points at is saved as a new current profile named after its host: a host name's first label, or a whole IP address with dashes (`192.0.2.10` gives `192-0-2-10`, `[fd00::1]` gives `fd00-1`), with `-2`, `-3`… when the name is taken; `--save` is still accepted and changes nothing. With neither `--url` nor `--profile`, it logs in again to the profile of `gxctl --profile`, else the current one |
| `auth logout [--profile P] [--revoke] [--keep-token]` | Drop a profile's credential (default: the profile of `gxctl --profile`, else the current one); `--revoke` also revokes the token on the server. A directory login (`--directory`) is also ended at the directory, with the tokens it gave |
| `auth status [--profile P]` | Target, cluster, trust mode, token and expiry (default: the profile of `gxctl --profile`, else the current one) |
| `auth use <profile\|->` | Set the current profile (`-` clears it) |
| `auth profiles [--all]` | List profiles |
| `auth profiles remove <name> [--forget-token]` | Delete a profile from the config file. One that still holds a token is refused: revoke it first with `auth logout --profile <name> --revoke`, or `--forget-token` drops it unrevoked. Removing the current profile leaves none current: while other profiles remain, commands fail with *no current profile; choose one with --profile*; pick one with `gxctl --profile <other> auth use <other>` |
| `auth trust list \| fetch \| remove <pin> \| remove --all [--yes] [--profile P]` | A profile's pinned certificate fingerprints (default: the profile of `gxctl --profile`, else the current one); `fetch` shows what the server claims, sending nothing else |
| `auth token …`, `auth whoami` | Same as `token …`, `whoami` |
| `login --oidc [--connector ID] \| --token` | Older form: log in over HTTPS and save the token file. Not needed on the socket |
| `logout [--revoke]` | Delete the token file; `--revoke` revokes the token first |
| `whoami` | Who you are: login method, teams, roles, default project |
| `ui` | Print the web UI's address |
| `health` | Check that the API answers |
| `version` | This gxctl's version and the git commit it was built from, then the server's (an older server shows its version alone). `gxctl --version` (or `-V`) prints only gxctl's, without contacting a server |

## VMs

`<vm>` is a VM name or id.

| Command | Effect |
|---|---|
| `list`, `ls` | List VMs; `STATE` shows `state → desired` while they differ |
| `get <vm>` | VM details, and why it isn't ready yet if it isn't (for a VM no node can take, each node's reason); a `Pool:` line per device pool request with the devices it got; for a GPU request, `GPUs: <count> from <pool>` (with ` (NVLink)` when asked), and for a VM aligned over several NUMA nodes a `NUMA <i>:` line per guest NUMA node: its host node, vCPUs, memory and devices; for a fork, `Fork of:` (its checkpoint, parent, family and token cap), `Restore: pending` before its first run, and `Post-fork:` (`pending`, `done`, `timed_out` or `none`; its NICs stay held for the last two) |
| `create` | Create a VM, asking for name, GPUs (`count[:pool][:nvlink]`, such as `4:a100`; optional: with GPUs, an empty vCPU or memory answer takes the pool's per-device sizing), size, hypervisor (`cloudhypervisor`, `qemu` or `pylon`), elastic CPU (minimum and maximum vCPUs and weight; asked by default on Pylon), firmware, image or disk, data disks, credential, networks, PCI devices and device pools (`a100:2`, or `a100:2:switch` for one PCIe switch). `none` at the firmware prompt is kernel boot from host paths: it asks for the kernel image path, the root filesystem path and the kernel arguments (default `console=ttyS0`, `ttyAMA0` on aarch64, `root=/dev/vda reboot=k panic=1`) |
| `create <name> (--image I [--disk-size GiB] \| --root-disk D \| --rootfs PATH) [flags]` | Create a VM without prompts, for scripts. Exactly one boot disk: an image (`--disk-size`: the root disk's size, default 10 GiB), an existing disk, or a host path. Flags: `--vcpus N`, `--memory MiB\|NG`, `--hypervisor ch\|qemu\|pylon`, `--firmware F\|PATH\|none` (`none`: kernel boot), `--kernel K\|PATH`, `--initrd PATH` (with a kernel path), `--follow-kernel`, `--kernel-args A`, `--network N` (repeatable or comma-separated; `none` for no NIC), `--credential C\|none`, `--data-disk D` (repeatable), `--cloud-init FILE` (a seed image on your machine, at most 16 MiB), `--gpus N[:pool][:nvlink]`, `--devices pool[:n],…`, `--vfio PATH` (repeatable), `--min-vcpus N`, `--max-vcpus N`, `--cpu-weight N`, `--service-account SA`, `--no-metadata-helper` (leave `glidex-meta`, the guest helper for metadata over vsock, off the generated seed), `--no-guest-agent` (leave `glidex-agent`, the guest agent, off it), `--node N`, `--start` (start it once created). What isn't given takes the default the prompt offers: 1 vCPU and 512 MiB (the pool's sizing with `--gpus`), Cloud Hypervisor, the newest firmware image for it (kernel boot when there is none, or with `--kernel`), the boot image's own kernel, your own credential if the project has one, and the `default` network if there is one. An unknown flag is refused. |
| `start <vm> [--node N] [--no-wait]` | Start or resume; waits up to 60 s for the VM to run, and says what it is waiting for if it doesn't. `--node` places a stopped VM on that node first (its disks on shared datastores) |
| `stop <vm> [--graceful [secs]] [--no-wait]` | Stop. `--graceful` presses the power button and stops it hard after `secs` (default 60) |
| `pause <vm> [--no-wait]` | Pause |
| `migrate <vm> [--node N] [--downtime-ms MS] [--no-wait]` | Live-migrate a running VM to `N`, or where it fits best, and follow it to `Migrated` or the reason it failed (cluster operators, `migrateVm`). With a [long operation](#long-operations) (its id printed), it follows that: a line per change of the phase, the pass and the memory sent (`copying to node b1, pass 2 (1.2 GiB of 4.0 GiB)`), exiting non-zero when the migration fails or is cancelled, as `op watch` does; without one (a server without long operations), it follows the VM's phase. Ctrl-C stops following, not the migration |
| `migrate <vm> --check [--node N]` | Whether a running VM can live-migrate, and to which nodes, moving nothing |
| `migrate <vm> --cancel` | Cancel a live migration while the guest hasn't moved; through its [operation](#long-operations), whose id it prints, when it has one |
| `checkpoint take <vm> [--token-ttl T] [--no-wait]` | Take a checkpoint of a running VM and wait until it is ready, printing how long the VM paused and whether it is `filesystem-consistent` (the guest agent froze its filesystems) or `crash-consistent`, or why it failed. `--token-ttl` (`5m` to `1h`, or seconds) caps the identity and glidex tokens its forks, and theirs, get from the metadata endpoint. See [Checkpoints and forks](../user-guide/checkpoints.md) |
| `checkpoint list <vm>` | A VM's checkpoints |
| `checkpoint show <checkpoint>` | A checkpoint, with its disks' snapshots |
| `checkpoint rm <checkpoint>` | Delete a checkpoint; refused while forks of it exist |
| `fork <checkpoint> [--count N]` | Make `N` (1 to 16, default 1) VMs restored from a ready checkpoint, named `<root>-fork-<n>`, their NICs held down |
| `nic-up <vm> <index>` | Bring up a NIC held down (a fork's), on the running VM, without a restart |
| `service-account <vm> [--set <account> \| --none]` | Show or change the VM's service account, the identity its guest gets glidex tokens for (from its next token) |
| `kernel <vm> [--set <kernel image>] [--follow on\|off] [--extract]` | Show a kernel-boot VM's kernel (and the booted and previous ones when following the guest); change it from the next start; take the kernel on its disk |
| `rename <vm> <new-name>` | Rename a VM, and the root disk it made from an image; the guest's hostname follows at the next start |
| `memory <vm> [<MiB>\|<N>G]` | Show a VM's memory, or change it from the next start |
| `scale <vm> [--vcpus N] [--min N] [--max N] [--weight N]` | Show a VM's vCPUs, elastic range and weight, or change them. On an elastic Pylon VM the vCPU count is the maximum. See [Elastic CPU](../user-guide/vms.md#elastic-cpu) |
| `delete <vm> [--keep-disk] [--purge-disks] [--no-wait] [--yes]`, `rm` | Delete after confirmation (`--yes` or `-y` confirms in advance), with its own root disk unless `--keep-disk`. `--purge-disks`: its own disks skip the datastore's trash, for good (the project's `owner`) |
| `place <vm> [--node N]` | Place a stopped or lost VM on another node, or where there is room (its disks on shared datastores; `system-admin`). Prints the node, or *Not placed yet* with the reason it waits |
| `events <vm>` | What happened to the VM: starts, exits, restarts |
| `connect <vm>`, `console`, `attach` | Serial console; `Ctrl+]` detaches |
| `log <vm>`, `logs` | The console log (last 1 MiB) |
| `attach-device <vm> <path>` | Attach a PCI device (`/sys/bus/pci/devices/<address>` or the bare address) |
| `detach-device <vm> <path>` | Detach a PCI device |
| `attach-disk <vm> <disk>` | Attach a data disk; on a running VM from its next start |
| `detach-disk <vm> <disk>` | Detach a data disk, which is kept; on a running VM at its next start |
| `attach-network <vm> <network> [--mac <mac>] [--no-port-security] [--allow <addr>,...]` | Add a NIC on a network; on a running VM from its next start. `--no-port-security`: no port checks on it (a project owner's); `--allow`: addresses or prefixes it may also send from. See [Networks](../user-guide/networks.md#port-security) |
| `detach-network <vm> <network> [--mac <mac>]` | Remove the VM's NIC on a network (the MAC picks one of several); on a running VM at its next start |
| `watch [kinds]` | Follow changes until Ctrl-C; kinds are `vms,disks,images,networks` (the default), also `nodes`, `imports`, `cluster`, `policy`, `datastores` |

`start`, `stop`, `pause` and `delete` wait for the controller and print
where the VM ended up; `--no-wait` returns at once. See
[Virtual machines](../user-guide/vms.md); for `place`,
[Placing a stopped or lost VM again](../operator-guide/datastores.md#placing-a-stopped-or-lost-vm-again).

## Guest credentials

| Command | Effect |
|---|---|
| `credentials`, `creds` | List guest logins (no hashes) |
| `credential-add`, `cred-add` | Add one: username, password (asked twice, hidden) and/or SSH public key files |
| `credential-passwd <user>`, `cred-passwd` | Change the password |
| `credential-keys <user>`, `cred-keys` | Replace the SSH keys (empty: remove all) |
| `credential-rm <user>`, `cred-rm` | Delete |

Private key files are refused before anything is sent. See
[Guest credentials](../user-guide/credentials.md).

## Images and disks

| Command | Effect |
|---|---|
| `image catalog` | Built-in cloud images and UEFI firmware |
| `image list`, `images` | Images and their state. Kernel images show as `kernel <release>`, in state `extracting` until ready; the source of an extracted one is `extracted: <partition>:<path>` |
| `image pull <catalog-key\|https-url> [--name N] [--sha256 H] [--no-wait]` | Download and verify an image, showing progress. A catalog pull also extracts the image's kernel as `<name>-kernel` where the host can. With a [long operation](#long-operations) (its id printed), it follows that: a line per change of the phase and the bytes received (`downloading noble (1.2 GiB of 4.0 GiB)`), then `Ready: <image>` (and how its kernel ended, for a catalog pull), exiting non-zero when the pull fails or is cancelled; `--no-wait` returns at once. Without one (a server before feature level 5, or a pull that downloads nothing), it follows the image as before. Ctrl-C stops following, not the download |
| `image pull --firmware <key> [--name N]` | Download UEFI firmware from the catalog (`cloudhv-edk2`, `ovmf`) |
| `image pull <url> --firmware-for <cloudhypervisor\|qemu\|pylon> [--vars-url U] [--vars-sha256 H]` | Download firmware from a URL (QEMU: with its variable store) |
| `image pull <key> --no-kernel` | Pull a catalog image without taking its kernel out |
| `image pull <url> --kernel [--sha256 H] [--initrd-url U] [--initrd-sha256 H] [--cmdline C]` | Download a kernel image |
| `image pull --kernel-path P [--initrd-path P] [--cmdline C]` | Copy a kernel image from host files (administrators) |
| `image extract-kernel <image> [--name N]`, `image pull --kernel-from <image>` | Take the kernel out of a disk image |
| `image retry <image> [--no-wait]` | Download a failed image again, or run a failed kernel extraction again: a new [long operation](#long-operations), followed as `image pull` follows one |
| `image upload <file> [--name N] [--project P] [--sha256 H] [--arch x86_64\|aarch64]` | Upload a disk image (qcow2 or raw) into a project (`--project`, else the global `-p`, else your default one; [Project images](../user-guide/images-and-disks.md#project-images)). The name defaults to the file's. It computes the file's sha256 unless you give it, sends the file in ranges with progress, and finishes it: `Image ready: <name>`, or the check's reason. An interrupted upload goes on with the same command and `--resume <upload id>` (printed when it starts) |
| `image upload <kernel> --kernel [--initrd F] [--cmdline C]` | Upload a kernel image, with its initramfs |
| `image publish <image> --name N` | Publish a project image as cluster image `N` (an image admin who can read it); the project image stays |
| `image share <image> [<project>…]` | Share a project image with those projects of its tenant; the list replaces the one before, and no project stops sharing it |
| `image rm <image>` | Delete an image: by id, a cluster image's name, a name in the selected project (`-p`), or `<project>/<name>`; refused (`409`) while a disk uses it, or a VM boots or keeps a kernel image |
| `disk list`, `disks` | List disks |
| `disk show <disk>` | Details, the datastore (by name; the one it moves to while it moves) and partitions |
| `disk create <name> [--size-gib N] [--image I] [--full] [--raw] [--no-extend] [--datastore D] [--node N]` | Create a blank disk or one from an image. `--full`: a full copy instead of a linked clone; `--raw`: raw format (on an LVM-thin datastore disks are always raw, linked ones too); `--no-extend`: don't grow the root partition; `--datastore`: where it lives (default: the default datastore); `--node`: on a node-local datastore, bind it to that node now (otherwise it binds to the node of the first VM that uses it) |
| `disk resize <disk> <GiB> [--no-extend]` | Grow or shrink |
| `disk extend-root <disk> [--on-boot]` | Grow the root partition now (offline) or at next boot |
| `disk move <disk> --datastore D [--node N] [--flatten] [--no-wait]` | Copy a disk no running VM uses to another datastore. `--node`: for a node-local destination, the node that has the disk; `--flatten`: a linked disk becomes a full copy. With a [long operation](#long-operations) (its id printed), it follows that: a line per change of the phase and the bytes copied (`copying to datastore nfs on node node-a (1.2 GiB of 4.0 GiB)`), then `Moved: <disk> is on datastore <name>`, exiting non-zero when the move fails or is cancelled; `--no-wait` returns at once. Without one (a server without long operations, or a node of the release before that copies), it waits up to 5 minutes for the disk as before. Ctrl-C stops following, not the move. Between two pools of one hyperstor cluster, hyperstor moves the volume and the bytes are hyperstor's; onto hyperstor from another kind, the disk is copied into a volume and read back (`checking`) before the switch; off hyperstor to another kind, or between hyperstor clusters, it is refused at once (`400 invalid_disk`) |
| `disk move --cancel <disk>` | Cancel a disk's move through its [operation](#long-operations), whose id it prints: the copy stops and the disk stays where it was, unless the copy is in place already. Refused when the disk isn't moving, or its move has no operation |
| `disk rm <disk> [--purge] [--yes]` | Delete after confirmation (`--yes` or `-y` confirms in advance); says why when the disk's storage can't be removed yet. `--purge`: skip the datastore's trash, for good (the project's `owner`) |
| `disk rm --leave-storage <disk id> [--yes]` | Give up on a deleted disk whose storage couldn't be removed: drop its record and leave its file or volume, which it names (`system-admin`, with a recent login) |
| `datastore list`, `datastores`, `datastore ls` | Datastores, how many nodes reach each, and free space: `NAME`, `DEFAULT` (`*`), `NODES OK` (such as `2/3`), `FREE` (the most on one node), `DISKS`, `PATH` (empty for LVM-thin) |
| `datastore show <datastore>`, `get` | Id, paths (for LVM-thin, the volume group and thin pool, and each node's own volume group), nodes, overcommit, disks, and each node's view: free space, why it can't reach it, mount or thin pool warnings and, for LVM-thin, the image volumes it keeps (`image volumes:`, by image id) |
| `datastore create <name> (--path P [--shared] \| --lvm VG/POOL \| --hyperstor API[,API…] --pool N --token-file F [--mgmt-url URL]) [--node-path NODE=P]… [--nodes N,M] [--default] [--vm-folders] [--no-overcommit]` | Register a datastore (`system-admin`): a path under `/srv/glidex`, or with `--lvm` LVM-thin in volume group VG's thin pool POOL on each node, or with `--hyperstor` pool N of a hyperstor cluster, enrolling with the management token in F; `--mgmt-url`: the cluster's management UI (`https://host[:port]`), linked as *Manage cluster*. `--shared`: one filesystem every node mounts; `--nodes`: only these nodes; `--node-path`: a node's own path (for `--lvm`, its own volume group); `--default`: the default for new disks |
| `datastore set <datastore> [--node-path NODE=P]… [--nodes N,M\|--all-nodes] [--default\|--no-default] [--vm-folders\|--no-vm-folders] [--overcommit\|--no-overcommit] [--mgmt-url URL] [--hyperstor API[,API…]]` | Change the nodes, the nodes' own paths, the default, the home of [VM folders](../operator-guide/datastores.md#vm-folders) (`--vm-folders`), overcommit, or a hyperstor datastore's management UI (`--mgmt-url ""` clears it) or cluster API addresses, checked against its cluster (`system-admin`) |
| `datastore host-token <datastore> --node <node> [--ttl <seconds>]` | A single-use hyperstor `host` token for a node that runs VMs, named after its host name: the token alone on standard output, the command to run on the node on standard error ([Host tokens](../operator-guide/datastores.md#host-tokens); `system-admin`, with a recent login) |
| `datastore rm <datastore>`, `delete` | Delete one no disk is on and, for LVM-thin, where no node keeps image volumes; without confirmation; its files stay (`system-admin`) |

A datastore is named by its name or id. See
[Images and disks](../user-guide/images-and-disks.md),
[Kernel boot](../user-guide/kernel-boot.md) and
[Datastores](../operator-guide/datastores.md).

## Networks

| Command | Effect |
|---|---|
| `networks [--project P] [--usable]`, `nets`, `network list` | List networks. The `usable` column says whether the project may attach VMs to each: `--project`, else the session's project (`project use`), else your default project; `-` when there is none. `--usable` lists only those |
| `network show <net>` | A network's id, mode, grants or shares |
| `network-add <name> [--nat [--subnet CIDR] \| --isolated \| --bridged <bridge>] [--vhost-user] [--vlan N] [--bridge NAME] [--cluster [--backend host\|dpu\|auto] \| --node [N]]`, `net-add` | Create a host or cluster network (default NAT). `--cluster` / `--node`: on OVN across the cluster, or on one node's bridge; `--node N` on node N's (no `--subnet` or `--bridged` there). `--backend`: where a cluster network's NICs are switched (DPU NICs) |
| `network create <name> --project P [--isolated] [--vhost-user] [--subnet CIDR] [--mtu N]` | Create a project network (NAT unless `--isolated`). Without `--project`, same as `network-add` |
| `network rm <net>`, `network-rm`, `net-rm` | Delete, waiting up to a minute |
| `network host-api <net> on\|off` | Open this host's API to a NAT network's guests, or close it (host network administrators) |
| `network backend <net> host\|dpu\|auto` | Where a cluster network's NICs are switched: the node's own chassis, its DPU, or the DPU when ready (host network administrators) |
| `network grant <host-net> [--project P]… [--tenant T]… [--all-projects]` | Who may use a host network (replaces the current grants) |
| `network share <net> <project-id>` | Offer a project network to another project |
| `network unshare <net> <project-id>` | Withdraw the offer |
| `network shares <project>` | Shares offered to or accepted by a project |
| `network accept <project> <net>` | Accept a share |
| `network leave <project> <net>` | Leave a share |

Routers have no `gxctl` command yet: use the web UI or the
[REST API](../api/rest.md#networks). See [Networks](../user-guide/networks.md).

## Host networking and PCI

| Command | Effect |
|---|---|
| `ovs status`, `ovs` | Open vSwitch and networking helper status |
| `ovs install [--profile kernel\|dpdk] [--source] [--force]` | Install Open vSwitch (`--source`: build it from source) |
| `ovs dpdk-init [--socket-mem M] [--pmd-cpu-mask MASK] [--force]` | Initialize DPDK (`--socket-mem` default `1024`) |
| `bridges`, `bridge list` | List glidex bridges |
| `bridge add <name> [--datapath system\|netdev] [--mtu N]` | Create a glidex bridge on this host; kernel (`system`) unless `--datapath netdev` |
| `bridge rm <name>` | Delete a glidex bridge |
| `uplinks <bridge>` | List a bridge's uplinks |
| `uplink-add <bridge> --kernel <if> [--migrate-ip] [--force] [--accept-dhcp]` | Add a NIC as an uplink. `--migrate-ip` moves the NIC's address to the bridge, rolled back unless confirmed in time |
| `uplink-add <bridge> --afxdp <if> [--xdp-mode best_effort\|native\|native_with_zerocopy\|generic] [--rxq N]` | Add an AF_XDP uplink |
| `uplink-add <bridge> --dpdk <pci-address> --name <port> [--rxq N]` | Add a DPDK uplink |
| `uplink-add … --roce-address A --roce-subnet S [--roce-adopt]` | Carry RoCE on a kernel or AF_XDP uplink. On an uplink that is there, repeat its command with these to set or change RoCE, and without them to turn it off. See [RoCE between hosts](../operator-guide/host-networking.md#roce-between-hosts) |
| `uplink-reapply <bridge> <name>` | Set up again an uplink rolled back at start |
| `uplink-rm <bridge> <name>` | Remove an uplink, restoring the NIC |
| `pci`, `pci-devices` | List the host's PCI devices, with their NUMA node and whether each is ready for passthrough |
| `dpu status [--node N]` | Each node's DPU (or one node's): state, VFs free, chassis and SB connection, and what its probe finds missing |
| `pci pools [--project P]` | The device pools: their devices per node, holders, and how many are free; with `--project`, the pools that project may use and how many are free |
| `pci pool show <pool>` | One pool of the cluster setting as JSON, with its grants |
| `pci pool set <pool.json>` | Add a pool to the cluster setting from a file holding one pool (`{"name": ..., "match": {...}}`), or replace the pool of that name |
| `pci pool rm <pool>` | Remove a pool and its grants from the cluster setting; refused while VMs or tenant pools use it |
| `pci pool adopt <pool> [--name N]` | Make a discovered pool (`amd-7551`) a defined one in the cluster setting, under its name or `N` |
| `pci grant` | List the cluster's grants |
| `pci grant <pool\|address> [--node N] [--projects a,b] [--tenants t,u]` | Let projects and tenants use a pool, or the device at an address (on node `N`, else on every node); `--tenants '*'` opens a pool to every admitted tenant. Granting a discovered pool adopts it under its name |
| `pci grant rm <pool\|address> [--node N] [--projects a,b] [--tenants t,u]` | Take projects and tenants off a grant; without them, remove the grant |
| `pci settings [set <file.json>]` | The cluster's device pools and grants; `set` replaces them from a file holding `{"pools": [...], "allow": [...]}` |
| `pci <address>` | One device in detail |

See [Host networking](../operator-guide/host-networking.md) and
[PCI passthrough](../operator-guide/pci-passthrough.md).

## Usage

| Command | Effect |
|---|---|
| `usage [--project P] [--from D] [--to D] [--by project,vm,disk,nic,network] [--granularity hour\|day\|month] [--meters m,…] [--tz Z] [--csv]` | Resource usage; default: this billing month by project |
| `usage bandwidth\|disk-io\|compute [--month YYYY-MM \| --from D --to D] [--by …] [--project P] [--csv]` | Average, 30-second peak and 95th percentile per billing month |
| `stats <vm>` | A VM's current CPU, memory, NIC and disk rates |
| `bandwidth <vm> \| --network N [--from D] [--to D]` | 5-minute bandwidth series with its 95th percentile |
| `io <vm> \| --disk D [--from D] [--to D]` | 5-minute disk I/O series |
| `compute <vm> [--from D] [--to D]` | 5-minute CPU and memory series |

Times (`--from`, `--to`) are Unix seconds or RFC 3339. See
[Usage](../user-guide/usage.md).

## Projects and access

| Command | Effect |
|---|---|
| `project list`, `projects` | Projects you can see |
| `project show <p>` | Quotas and usage |
| `project create <name> [--description TEXT] [--tenant T]` | Create a project, in tenant `T` (slug or id; default `default`) |
| `project delete <p>` | Delete after confirmation |
| `project quota <p> [key=value…]` | Show, or set limits: `vms`, `vcpus`, `memory_mib`, `disk_gib`, `running_vms`, `networks`, `devices.<pool>`; `none` means unlimited |
| `project use <p>` | Set your default project (`-` or `none` clears it) |
| `binding list <p>` | A project's role bindings |
| `binding add <p> <role> user:<id>\|team:<id>\|token:<id>` | Grant a role on a project |
| `binding remove <p> <binding-id>` | Remove a binding |
| `system-binding list [--node N] \| add <role> <principal> [--node N] \| remove <binding-id>` | System role bindings, cluster-wide or on one node's host (`auditor`, `net-admin`, `grant.host-paths` only); per-host ones list as `on host:<id>` |
| `token list`, `tokens` | Your API tokens |
| `token create <name> [--days N] [--service-account [--project P]] [--role ROLE[@PROJECT]]… [--cluster ID]… [--all-clusters]` | Create a token; the secret is printed once. `--cluster`: other organizations' clusters it works on too; `--all-clusters`: all of them |
| `token revoke <id>` | Revoke a token |
| `user list`, `users` | Users and their identities; a pre-added user shows *not signed in yet*. Deleting a user is in the web UI or the API only |
| `user add <email> --tenant T --connector C [--role R] [--name N]` | Add someone by email before they sign in: their first sign-in through `C` with that verified address takes the account (role `member` by default) |
| `user link <user> <provider> <subject> [--all-nodes]` | Link a sign-in to a user. `<provider>` is `pam`, `unix` or `oidc:<issuer>`; in a cluster a `pam` or `unix` subject is `<account>@<node>` (node by name or id), or `<account>` with `--all-nodes` for one link per node; on a standalone host, or with `cluster.shared_local_accounts`, it is `<account>` alone |
| `user unlink <user> <provider>:<subject>` | Remove a linked sign-in, such as `pam:alice@<node id>` |
| `team list \| create <name> \| delete <team>` | Teams |
| `team add-member <team> <user-id>`, `remove-member <team> <user-id>` | Team membership |
| `policy list \| show <id>` | Site Cedar policies |
| `policy put <id> <file> [--disable] [--description TEXT]` | Create or replace a policy |
| `policy validate <id> <file>` | Check a policy without saving it |
| `policy history <id>` | A policy's versions |
| `policy delete <id>` | Delete after confirmation |
| `policy reload` | Reload policies |
| `audit [--project P \| --directory D] [--since <unix-ms>] [--limit N] [--user U] [--page <token>]` | The audit log's newest entries (default 500), printed oldest first; `--page`: the page before, as printed; `--directory`: a hosted directory's own log |

Roles are written `owner` or `role.owner`; principals are `user:<id>`,
`team:<id>` or `token:<id>`. Where a member or a project or tenant role
is added, `user:<email>` names a user by an address their identity
provider verified. See [Projects](../user-guide/projects.md)
and [Access control](../operator-guide/access-control.md).

## Tenants and login connectors

| Command | Effect |
|---|---|
| `tenant list \| show <t>` | Tenants |
| `tenant create <slug> [--name TEXT] [--operator]` | Create a tenant; a user who isn't a directory administrator creates one of their own, where the directory allows it (no `--operator`) |
| `tenant rename <t> <name>` | Change its display name |
| `tenant suspend <t>`, `resume <t>`, `delete <t>` | Suspend, resume or delete |
| `tenant approve <t>` | Approve a pending self-service tenant |
| `tenant members <t>`, `add-member <t> <principal>`, `remove-member <t> <principal>` | Explicit members (`user:<id>`, `team:<id>`) |
| `tenant bindings <t>`, `bind <t> <tenant-admin\|tenant-auditor> <principal>`, `unbind <t> <link>` | Tenant roles |
| `tenant device-pools <t>` | The tenant's pools on this cluster: cluster pool, held/max, free, projects |
| `tenant device-pool set <t> <name> --from <pool> --max N [--projects p1,p2]`, `device-pool remove <t> <name>` | Add or change a tenant pool, or remove one |
| `tenant clusters <t>` | Clusters of other organizations the tenant uses, with each one's last report (a storage cluster's: volumes, provisioned and used, buckets, S3 keys) |
| `tenant opt-in <t> --offer TOKEN`, `opt-out <t> --cluster ID` | Start using another organization's cluster with the offer token its operator sent, or stop |
| `tenant opt-in <t> --cluster ID`, `tenant clusters <t> [--available]` | Opt in, with no offer, to a cluster the directory trusts as a whole: admitted or pending by the cluster's setting; `--available` lists those it may opt in to |
| `directory clusters`, `directory trust-cluster [--offer-file PATH] [--auto-opt-in]`, `directory cluster-set <id> --auto-opt-in on\|off`, `directory untrust-cluster <id>` | Clusters of other organizations that trust the whole directory, with each tenant's status; redeem a directory offer (read from the file or a hidden prompt); opt every tenant in by itself; end the trust for every tenant. Trusting and ending need a recent login |
| `admission list` | Tenants admitted on this site, with their caps |
| `admission set <tenant> [key=value… \| unlimited] [--suspend \| --resume]` | Admit a tenant and set its caps: `vms`, `vcpus`, `memory_mib`, `disk_gib`, `running_vms`, `networks`, `routers`, `external_ips`, `image_gib`, `devices.<pool>` |
| `admission remove <tenant>` | Remove an admission |
| `admission offer <tenant> --directory ISSUER [--days N]` | Offer an admission to a tenant of another organization's directory; prints a token once, which its administrator redeems with `tenant opt-in` |
| `admission offers`, `revoke-offer <id>` | Offers made, open or redeemed; revoke one |
| `admission directories` | Directories of other organizations this cluster trusts |
| `admission staleness <directory> <minutes\|default>` | How long a trusted directory's credentials stay good without its feed |
| `admission auto [list]` | Which new tenants of each hosted directory this cluster admits by itself, and their default cap |
| `admission auto set <directory> --mode self_service\|all --cap key=value,… [--follow-default on\|off]` | Admit them automatically with that default cap (`vms=10,vcpus=32,devices.a100=1`); admissions made so follow later changes to it unless `--follow-default off`. Needs a recent login |
| `admission auto remove <directory>` | Turn it off; admissions made stay |
| `directory list` | Directories this host serves (operator) |
| `directory create <id> --admin-email EMAIL [--name TEXT] [--owner SLUG] [--days N] [--trust-domain NAME]` | Host a directory for an organization; prints an invitation link once for its first administrator, who signs in with a passkey. `--owner` defaults to `<id>-admin`, `--days` (the invitation's lifetime) to 7; `--trust-domain`: its SPIFFE trust domain, fixed for good |
| `directory delete <id>` | Delete a hosted directory |
| `directory bindings <dir>`, `bind <dir> <directory-admin\|directory-auditor> <principal>`, `unbind <dir> <link>` | Directory roles (`<dir>`: `local` for this host's own); only to members of the directory's owner tenant; giving and removing need a recent login, and the last `directory-admin` stays |
| `directory keys [rotate]` | Your directory's issuer and token signing keys; `rotate` makes a new key (needs a recent login) |
| `directory kubernetes-auth --audience AUD [--ca-file PEM] [--tenant SLUG --project SLUG] [--with-binding]` | Print the `AuthenticationConfiguration` a Kubernetes API server needs to accept your directory's VM identity tokens (`--audience`: what guests ask for, usually the API server's URL); `--ca-file` embeds the issuer's CA, `--with-binding` adds an example `RoleBinding` of the project's group to `view`. Any signed-in user |
| `directory vault-auth --audience AUD --tenant SLUG --project SLUG [--ca-file PEM] [--role NAME] [--policy P[,P...]] [--mount PATH] [--cli bao\|vault]` | Print the commands that configure a Vault or OpenBao JWT auth mount to accept your directory's VM identity tokens and write a role for one project's VMs (`--audience`: what guests ask for). Two `write`s, each with its JSON body on standard input; `--ca-file` embeds the issuer's CA, `--mount` names a mount other than `jwt`, `--cli vault` prints `vault` for `bao`. Any signed-in user |
| `directory settings [--label SINGULAR/PLURAL] [--self-service on\|off] [--creators all\|TEAM,…] [--max-per-user N] [--max-total N\|none] [--approval none\|required] [--slug-prefix P\|none] [--admins-may-delete on\|off] [--auto-create on\|off]` | Your directory's settings: what the web UI calls a tenant, and self-service tenants. Without options, shows them; with some, changes those and keeps the rest. `--self-service`: users may create tenants of their own; `--creators`: everyone, or members of these teams; `--max-per-user` (default 3) and `--max-total`: how many; `--approval required`: each waits for `tenant approve`; `--slug-prefix`: put before their slugs; `--admins-may-delete`: their administrators may delete one that holds nothing (default on); `--auto-create on`: a user in no tenant gets one of their own at first sign-in (default off) |
| `connector list \| show <id>` | Login connectors (secrets show only whether they are set). `show` of a pulled connector adds its groups, administrator and interval (`Pull:`), and the last run: its result, changes, error, and the users a blocked run would disable |
| `connector add oidc <id> --issuer URL --client-id ID [--name TEXT] [--scope S]… [--groups-claim C] [--domain D]… [--trust-email] [--allow-email E]… [--mfa-acr V]… [common]` | Add an OIDC connector. `--domain`: only verified addresses in these domains; `--trust-email`: a token without `email_verified` counts as verified; `--allow-email`: with `--jit`, only these addresses get an account |
| `connector add pam <id> [--name TEXT] [--allow-group G]… [common]` | Add a PAM connector |
| `connector add google <id> --client-id ID [--name TEXT] (--domain D… [--trust-2sv] \| --consumer [--allow-email E]…) [--device-client-id ID] [common]` | Add a Google connector: Workspace accounts of the `--domain` domains, or (`--consumer`) any Google account of people invited or listed. `--device-client-id`: the *TVs and Limited Input devices* client for `auth login --oidc` |
| `connector add jumpcloud <id> --client-id ID [--name TEXT] [--groups-claim C] [--allow-email E]… [common]` | Add a JumpCloud connector; `--groups-claim` defaults to `memberOf` |
| `connector update <id> [--name TEXT] [--enable \| --disable] [common]` | Change a connector |
| `connector secret set <id> [field] [--from-file PATH]` | Set a secret (default `client_secret`; a Google device client's is `device_client_secret`, a directory sync's `service_account_key`), from a hidden prompt, stdin or a file. Give a service account key with `--from-file` |
| `connector test <id>` | Test it step by step |
| `connector sync <id> [--confirm]` | Run a pulled connector's directory sync now and print the result. `--confirm` applies a run the safety stop blocked (needs a recent login) |
| `connector remove <id> [--detach-users]` | Delete it and its SCIM tokens. The users it provisioned are disabled, or with `--detach-users` stay enabled as the directory's own; prints how many users and teams it released |
| `connector scim-token list <id>` | A SCIM connector's endpoint path and tokens: id, name, expiry, who made it; never the tokens |
| `connector scim-token create <id> [--name TEXT] [--days N]` | Make a token for the IdP (`gxs_…`), printed once with the endpoint path. `--days` 1–365 (default 180); at most five live per connector |
| `connector scim-token revoke <id> <token-id>` | Revoke a SCIM token |
| `invite list <tenant>` | A tenant's invitations: open, taken or expired |
| `invite create <tenant> <email> --connector C [--role member\|role.tenant-admin\|role.tenant-auditor] [--days N]` | Invite an email address into a tenant; prints the link once. `--role` defaults to `member`, `--days` to 7 (at most 30) |
| `invite revoke <id>` | Delete an invitation |
| `federation list <tenant>`, `show <tenant> <id>` | A tenant's workload federations: issuer, audience, enabled, and each rule's claims, service account and token lifetime |
| `federation add <tenant> <id> --issuer URL --audience AUD [--name TEXT] (--match CLAIM=VALUE… --service-account TOKEN-ID [--ttl SECS] \| --rules-file FILE)` | Trust a workload issuer. `--match` (repeated) and `--service-account` make one rule; `--rules-file` is a JSON list of `{match, service_account, ttl_secs}`. A rule names `repository`, `project_path` or `sub`, exact values only; `--ttl` 60–3600 (default 900). Needs a recent login |
| `federation enable <tenant> <id>`, `disable <tenant> <id>`, `remove <tenant> <id>` | Enable, disable or remove a federation; disabling or removing it stops the tokens it gave |

Common connector flags: `--jit` / `--no-jit`, `--require-group G`…,
`--mfa` / `--no-mfa`, `--team GROUP=TEAM`…, `--default-tenant T`,
`--token-max-days N`, `--provisioning none|scim|pull` (`scim`: the IdP
provisions users over SCIM, `oidc` and `jumpcloud` only; `pull`: a
Google Workspace connector reads its users from Google; both with
`--no-jit`), `--group-mode mapped|auto` (`auto`: a team per IdP
group, for a provisioned connector).

Directory sync flags, for `--provisioning pull`: `--sync-admin EMAIL`,
`--sync-group GROUP`… (1 to 50), `--sync-interval MIN` (default 15, at
least 5), `--sync-max-disable PCT` (1 to 100, default 10),
`--ssh-keys-field SCHEMA.FIELD`. Any of them replaces all the sync
settings: repeat the ones you keep.

See [Authentication](../operator-guide/authentication.md),
[Provisioning with SCIM](../operator-guide/authentication.md#provisioning-with-scim),
[Directory sync from Google Workspace](../operator-guide/authentication.md#directory-sync-from-google-workspace)
[Invitations](../operator-guide/authentication.md#invitations) and
[Workload federation](../operator-guide/workload-federation.md).

## Cluster and nodes

`<node>` is a node's name or id.

| Command | Effect |
|---|---|
| `cluster status`, `cluster` | Raft group, nodes, versions and port reachability; says so on a standalone host. `! STALLED since …` when this server's log has applied nothing for 10 election timeouts ([troubleshooting](../operator-guide/troubleshooting.md#a-cluster-stops-committing)). `! SLOW OPERATIONS <n> (<id> <kind> <target>: <reason>, <n> tries; …) — gxctl op get <id>` while long operations are retrying or near their deadline (the oldest 5 named; [below](#long-operations)) |
| `cluster init [--advertise <ip:port>] [--tunnel-ip <ip>] --force` | Make this host a cluster of one (keeps a backup; can't be undone) |
| `cluster join-token [--role agent\|server] [--ttl <hours>h] [--allow-import]` | Create a one-time join token, printed once (default role `agent`) |
| `cluster join --server <ip:8842> [--role server\|agent] [--advertise <ip:port>] [--tunnel-ip <ip>] [--name <name>] [--token-file <file>] [--import]` | Join this host to a cluster. The token is read from the file (mode `0600`) or stdin, never from the command line. `--import` brings this host's VMs and disks once an administrator approves |
| `cluster rejoin --server <ip:8842> [--node-id <id>] [--advertise <ip:port>] [--tunnel-ip <ip>] [--token-file <file>]` | Come back as the same node, with a token from `node rejoin-token` |
| `cluster promote <node>… [--force]` | Make learner servers Raft voters; `--force` allows an even number of voters |
| `cluster transfer-leader [<node>]` | Hand the Raft leadership to another voter (with none named, the one that has replicated the most); writes wait for 6–12 s |
| `cluster leave` | Go back to standalone after this node was removed |
| `cluster dissolve --force` | The last node ends the cluster, keeping everything |
| `cluster rotate-ca [--grace <secs>] [--no-wait]` | Rotate the cluster CA. With a [long operation](#long-operations), it prints the new CA and the operation's id, then follows it until the old CA retires: `Rotated: …`, naming any node still on the old CA; `--no-wait` returns at once. A rotation can't be cancelled |
| `cluster rotate-secrets-key` | Rotate the key that protects connector secrets |
| `cluster ovn` | OVN settings: on or off, where they come from, and the shared edge with its gateway nodes by priority |
| `cluster ovn edge [--gateway-nodes N1,N2…] [--physnet P] [--external-cidr C] [--gateway IP] [--external-ip IP] [--external-pool C \| --no-external-pool]` | Change only the named fields of the shared edge; every other OVN setting is kept. `--gateway-nodes` is the whole list, highest priority first |
| `cluster ovn edge --clear` | Remove the shared edge; every other OVN setting is kept |
| `cluster images [--home <datastore> \| --no-home] [--cache-idle-days N]` | Show the images' home datastore and the idle days, set the home (a `shared-dir` or `hyperstor` datastore, by name or id) or clear it, and set the days after which an idle node copy goes (`--cache-idle-days` alone keeps the home) |
| `cluster ovn on` / `cluster ovn off` | Turn OVN on or off for the cluster, keeping every other setting. On needs OVN on every node; off needs no cluster network left |
| `cluster snapshot <file>` | Save a snapshot of the replicated store (written `0600`; store it like the database) |
| `nodes`, `node` | List nodes |
| `node <node>` | One node in detail |
| `node ovn <node>` | A node's `br-int` datapath (setting and what runs), its own physical network mappings, and all it maps (its `control-plane.json`'s too) |
| `node ovn <node> [--map PHYSNET=BRIDGE]… [--unmap PHYSNET]… [--br-int auto\|system\|netdev]` | Change only what is named: other mappings and the datapath stay. Applies within half a minute |
| `node drain <node>`, `node undrain <node>` | Stop or resume placing VMs on a node |
| `node evacuate <node> [--no-wait]`, `node evacuate <node> --cancel` | Drain a node and move its running VMs off it, one live migration at a time, through an `evacuate` [long operation](#long-operations): it prints the operation's id, follows it (a line per change: the VMs migrating and how many are dealt with), then each VM's outcome (`moved`, `left (<why>)`, …) and `Evacuated: …`, exiting non-zero when a VM is left or it is cancelled. A VM that can't move is left running, never stopped. `--no-wait` returns at once, printing the operation's id; `--cancel` cancels the node's running evacuation: the migration under way is cancelled (unless its VM has already switched) and the VMs not reached stay. Takes `drainNode` on the node, and feature level 6 |
| `node prepare-device <node> <address> [--rescan]`, `node release-device <node> <address>` | Bind a device's IOMMU group to vfio-pci on its node, or put it back on its drivers. `--rescan` first removes and rescans a device already on vfio-pci, so the IOMMU sees ATS turned on in its firmware since boot |
| `node sriov <node> <pf-address> <vfs>` | Give a physical function that many SR-IOV virtual functions (0 removes them) |
| `node cordon-device <node> <address>`, `node uncordon-device <node> <address>` | Stop or resume giving a device to new VMs |
| `node topology <node> [--devices]` | A node's NUMA nodes, CPUs, memory, hugepages and the devices a VM could be given, read on that node; `--devices`: the devices with their place in the PCIe tree |
| `node remove <node> [--force]` | Remove an empty node |
| `node forget <node> [--fenced] [--force]` | Forget a node that is gone for good |
| `node purge <node>` | Drop a forgotten node's record |
| `node rejoin-token <node> [--raft-lost]` | Token for the node to rejoin as itself, printed once |
| `node detach <node> [--map-network <cluster-net>=<node-net>]… [--with-access] [--timeout <secs>] [--no-wait]` | Detach a node with its resources, back to standalone. With a [long operation](#long-operations), it prints what freezes and the operation's id, then follows it to its end: `Detached: <node> left the cluster with …`, exiting non-zero when it is aborted or the node doesn't take its bundle in time; `--no-wait` returns at once. Without one (a server of the release before), it prints the answer, with the networks mapped or dropped. `--abort` cancels (through its operation); `--departed` records a node that already left on its own |
| `node import list \| show <plan> \| reject <plan>` | Import plans |
| `node import approve <plan> [--project src=existing\|src=new:name]… [--network a=b]… [--credential proj/user=new]… [--over-quota] [--dry-run]` | Approve an import with its mappings |

See [Clusters](../operator-guide/clusters.md).

## Long operations

An action that outlives its request (a migration, a disk move) is a long
operation, found by id ([REST](../api/rest.md#long-operations)). You see
the operations whose target you can read. A live migration is one, of
kind `migrate` on target `vm:<id>`: its id is the VM's `operation` while
it runs, `op watch` shows its phase and the memory sent, and `op cancel`
cancels it as `migrate <vm> --cancel` does (after the guest has moved it
finishes, and the operation ends done). A disk move is one too, of kind
`move-disk` on target `disk:<id>`: its id is the disk's `operation` while
it moves, and `op watch` shows whether it copies (and how much, of the
disk's size), waits for its image or is cancelling. `op cancel` (or
`disk move --cancel <disk>`) stops the copy and leaves the disk where it
was (the operation ends cancelled), unless the copy is already in place
on the destination: then the move finishes, and the operation ends
done. An image's pull is one too, of kind `import-image` on target
`image:<id>`: its id is the image's `operation` while it downloads (and,
for a catalog pull, until its kernel has been extracted), and `op watch`
shows the bytes received. `op cancel` deletes the image, as `image rm`
does (it takes the right to delete it), and the operation ends
cancelled; `image rm` during a pull cancels it the same way. When a
change of leader restarts a download from zero, its progress goes back,
and the message says `restarted on a new leader`. A node's
detach is one too, of kind `detach` on target `node:<id>`: `op watch`
shows it frozen until the node takes its bundle, and `op cancel` aborts it,
as `node detach <node> --abort` does, until the cluster has let go of the
node; after that it finishes, and the operation ends done. A CA
rotation is one, of kind `rotate-ca` on target `cluster`, counting the
nodes renewed from the new CA; `op cancel` refuses it. A node's
evacuation is one, of kind `evacuate` on target `node:<id>`, counting the
VMs dealt with: `op get` lists each VM with its outcome and
its own `migrate` operation, `op cancel` cancels it as `node evacuate
<node> --cancel` does, and cancelling one of its migrations leaves that VM
and the evacuation carries on. The web UI shows a node's evacuation and
detach on its page, and a CA rotation on the Cluster page.

| Command | Effect |
|---|---|
| `op list [--kind <kind>] [--target <target>] [--state running\|done\|failed\|cancelled] [--project <project>]`, `op` | Operations, newest first: id, kind, target, state (`cancelling` once a cancel is asked), progress, start and message |
| `op get <id>` | One operation in detail: phase, progress, failed tries and the next, deadline, who started it, a cancel asked; for an evacuation, each VM with its outcome and its `migrate` operation |
| `op watch <id>` | Follow it until it ends, a line per change; exits non-zero unless it ends done. Ctrl-C stops following, not the operation |
| `op cancel <id>` | Ask it to stop; it ends cancelled at its next step, after undoing what its kind can. Takes the action that starts its kind |

`cluster status` (on a standalone host too) prints a line when running
operations need a look:

```text
  ! SLOW OPERATIONS 2 (0123456789abcdef migrate vm:7f…: retrying, 4 tries; 89abcdef01234567 migrate vm:2c…: near deadline) — gxctl op get <id>
```

`retrying` is an operation 3 tries or more of which have failed;
`near deadline` one with less than a tenth of its time left. The
summary by kind is `GET /system/operations` ([REST](../api/rest.md#get-systemoperations)).

