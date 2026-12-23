# SSH to guests over vsock

Status: **design settled** (2026-12-19). The person steering asked for this
and settled §10's questions the same day (D4, D6, D11). Builds on
[29-workload-identity.md](29-workload-identity.md) WI1c task 1, which
gives every VM a vsock device (#909, merged). Extends
[02-console.md](02-console.md) (a second way into a VM, relayed like the
console), [14-clustering.md](14-clustering.md) §8.4 (the relay),
[11-security.md](11-security.md) (a new action) and
[08-credentials.md](08-credentials.md) (the keys a guest accepts).

The serial console is today the only way into a VM that the host does
not reach over a network. A VM on a NAT network can't be reached from
outside, because glidex has no port forwarding
([networks.md](../docs/public/src/user-guide/networks.md)), and a guest
reaches its host only for DHCP, DNS and ping. The console is one shared
terminal per VM, with no file copy and no port forwarding. A guest that
firewalls its own network, such as a CI runner that drops traffic to
private addresses, leaves only the console.

This spec adds **SSH to a guest over its vsock device**, relayed by
glidex:

- The SSH session runs from the user's own `ssh` to the guest's own
  `sshd`.
- glidex carries the encrypted bytes and checks who may open the
  connection.
- No network, port or address is involved.

## 0. What exists (2026-12-19)

| # | Finding | Consequence |
|---|---|---|
| 1 | #909 (WI1c task 1) gives every VM a vsock device. On Cloud Hypervisor and Pylon it is `--vsock cid=3,socket=<VM dir>/vsock.sock`, Cloud Hypervisor's hybrid vsock: a host process connects to that Unix socket and writes `CONNECT <port>\n` to reach a guest port. On QEMU it is `vhost-vsock-pci` with a CID per instance (`InstanceRef.vsock_cid`), reached from the host with `AF_VSOCK` to `(cid, port)`. | Each backend has a host-side way to open a guest port with no network. The node knows each VM's socket or CID. |
| 2 | systemd 256 and later, in a VM with `AF_VSOCK`, starts a socket-activated `sshd` on **vsock port 22** by itself (`systemd-ssh-generator`). It needs `sshd` installed and is turned off with `systemd.ssh_auto=no`. Older systemd (Ubuntu 24.04 has 255) doesn't. | Recent guests need no change. Older guests need a socket unit (D6). |
| 3 | systemd's `systemd-ssh-proxy` (an `ssh` `ProxyCommand`) speaks `vsock/CID`, `unix/PATH` and `vsock-mux/PATH`, the last for Cloud Hypervisor's and Firecracker's socket. | This shows that the host-side protocol is stable and in use. glidex still writes its own relay (D2), because the client is remote. |
| 4 | The console reaches a VM on another node through a server: the server authorizes once, then relays `GET /cluster/v1/vms/{id}/console` to the VM's node over :8842 with its own certificate (14-clustering.md §8.4, D35). `openConsole` is in the `vm.console` group, held by `role.operator`. | SSH uses the same path and the same authorization model (D3, D4). |
| 5 | Credentials carry `ssh_authorized_keys`, and glidex's cloud-init seed puts them in the guest (08-credentials.md). | The keys a guest accepts already come from glidex. No new key store is needed (D5). |
| 6 | spec/29 W15: the `glidex-meta` helper takes no connection from the host. | SSH doesn't go through the helper. It reaches the guest's `sshd`, a separate service the guest runs (D1). W15 stands. |

## 1. Goals and non-goals

Goals:

- `ssh` to any VM the caller may log in to, from anywhere that reaches
  a glidex server, whatever the VM's networks: NAT, isolated, bridged,
  DPDK or none.
- **End-to-end SSH.** glidex never holds a session key or a private
  key, and never sees what passes inside the session.
- **Two locks:** glidex's permission to connect, then the guest's own
  key check. Neither stands in for the other.
- Every session audited.
- File copy (`scp`, `sftp`, `rsync`) and port forwarding work, because
  they are SSH.

Non-goals:

- An SSH server or a shell provided by glidex. The guest's `sshd` is
  the server.
- A command channel that bypasses the guest's login, such as
  `qemu-guest-agent`'s `guest-exec`.
- SSH in the web UI (§9).
- Windows guests. They have no vsock `sshd`.

## 2. Decisions

| # | Decision | Why |
|---|---|---|
| D1 | **The guest's own `sshd` on vsock port 22.** glidex connects to guest port 22, and only port 22. | A system `sshd` is what guests already run and patch. systemd ≥ 256 binds it to vsock by default (§0 #2). A fixed port means the relay can't be used to reach anything else the guest listens on over vsock. |
| D2 | **The VM's node opens the guest port.** Cloud Hypervisor and Pylon: connect to `<VM dir>/vsock.sock`, write `CONNECT 22\n`, and read the `OK <port>\n` line before relaying. QEMU: `AF_VSOCK` connect to `(vsock_cid, 22)`. The node's control plane does this, not the shim (§4). | The node is where the socket and the CID are. The protocol is Cloud Hypervisor's documented one, also used by systemd's `vsock-mux`. |
| D3 | **Relayed like the console.** The client opens a byte stream to any server, which authorizes it and relays it to the VM's node over :8842 with its own certificate (14-clustering.md §8.4, D35). The node accepts only a server certificate. | One path, already reviewed and tested: no new port and no new trust. An agent never takes a client connection. |
| D4 | **A new action, `openSsh`, in the `vm.console` group.** Whoever may open the console may open SSH, and a site policy can forbid either one alone (11-security.md §7.6). | Both give a login prompt into the guest, and the guest's login still decides. A separate action keeps them apart where a site wants them apart, such as SSH only from the campus range. *Decided 2026-12-19* (§10 Q1). |
| D5 | **Keys stay where they are.** The guest accepts the keys its `authorized_keys` holds, from the VM's credential (08-credentials.md) or the image. glidex stores no private key and issues no SSH certificate in this spec (§9). | Two independent locks. A glidex permission alone doesn't open a shell, and a stolen key alone doesn't reach a VM on a NAT network. |
| D6 | **Older guests get a socket unit from glidex's seed.** Where glidex generates the cloud-init seed, it adds `glidex-ssh-vsock.socket` (`ListenStream=vsock::22`, `Accept=yes`) and a per-connection service running `sshd -i`. It is enabled only if the guest's systemd is older than 256 and `sshd` is installed; on systemd ≥ 256 the generator already does this. `vsock_ssh: false` on the VM leaves the unit out. *Decided 2026-12-19* (§10 Q2). | Ubuntu 24.04 guests, glidex's most common image today, have systemd 255. A unit that checks the version avoids a second listener where the generator runs. |
| D7 | **The client side is `gxctl`.** `gxctl vm ssh <vm> [ssh args…]` runs the user's `ssh` with `ProxyCommand` set to `gxctl vm ssh-proxy <vm id>`, which relays stdin and stdout to the stream. It sets `HostKeyAlias=glidex-vm-<vm id>`, so the guest's host key is remembered per VM, not per address. `gxctl vm ssh-config` prints a `Host` block for a user's `~/.ssh/config`, so plain `ssh`, `scp` and `rsync` work. | The user's own `ssh`: their agent, their keys, their `known_hosts`. A VM's id is stable across moves and nodes, and an address isn't. |
| D8 | **The stream is a bidi RPC, `VmService.OpenSsh`, plus a WebSocket**, `GET /vms/{id}/ssh/ws`, for clients without gRPC. Raw bytes in both directions, no framing of SSH's own. Between server and node, an upgraded `GET /cluster/v1/vms/{id}/ssh`, as for the console. | The console has both forms (02-console.md), and gxctl already speaks the RPC one. |
| D9 | **Audited: one record at open** (who, the VM, its node, the source address) **and one at close** (duration, bytes each way, who ended it). No content: it is encrypted end to end. | A console open is audited through its ticket's `POST` (a `GET`, such as the WebSocket, isn't audited by default); SSH has no ticket, so its handlers call `audit_always`. Bytes and duration help spot a large copy out. |
| D10 | **Limits:** at most 8 open sessions per VM and 256 per server, both settings. A session ends when its VM stops, is deleted, migrates or is placed elsewhere, and the stream says why. | The leader already carries console relays (14-clustering.md §4's scale table). A live migration resets the vsock transport, so a session can't survive it anyway. |
| D11 | **D6's unit is on by default** wherever glidex generates the seed, as the metadata helper is (29-workload-identity.md W16). `vsock_ssh: false` leaves it out. *Decided 2026-12-19* (§10 Q3). | Guests on systemd ≥ 256 listen by default anyway, so on by default gives every glidex-seeded guest the same behaviour. The guest's key check still decides who logs in. |

## 3. Guest side

- **systemd ≥ 256 with `sshd` installed:** nothing to do. The generator
  listens on vsock port 22.
- **Older systemd, seed by glidex:** D6's unit. It does nothing when
  the version check fails, so an image upgraded to ≥ 256 later keeps
  working through the generator.
- **Images glidex doesn't seed:** the docs give the two unit files.
- **Turning it off:** D6's unit is on by default (D11); `vsock_ssh: false` leaves it out.
  `systemd.ssh_auto=no` on the kernel command line, or masking
  `sshd-vsock.socket` in the image, stops the generator's listener.
  glidex can't turn off a guest's own listener; the guest decides
  (§10 Q3).
- **Keys:** as today, `authorized_keys` from the credential (D5).
  `PasswordAuthentication` is the image's setting. The docs recommend
  turning it off.

## 4. Node side

- **The control plane on the VM's node** handles
  `/cluster/v1/vms/{id}/ssh`. It checks that the caller is a server
  certificate (D33, D35), that the VM runs on this node and is
  `Running`, and that the limit (D10) isn't reached. Then it opens the
  guest port (D2) and copies bytes both ways until either side closes.
- **Cloud Hypervisor and Pylon:** the socket is the instance's
  `vsock.sock`, from #909's `LaunchFile.vsock_socket`. The control
  plane's user can open it, because it is in the VM's group.
  Connecting takes at most 5 s. A missing `OK` line, or `sshd` not
  listening, ends the stream with `guest_not_listening`.
- **QEMU:** `AF_VSOCK`, `(vsock_cid, 22)`, from the instance record.
- **Not the shim.** The shim is per VM and runs as the VM's user.
  Relaying through it would add a hop and a socket per VM for no gain:
  the control plane already reaches the socket. spec/29 §7.2's relay
  (guest to host) stays in the shim, because it must tell metad which
  VM is asking.

## 5. API and Cedar

- `rpc OpenSsh(stream SshFrame) returns (stream SshFrame)`. The first
  client frame names the VM, and the rest carry bytes.
  `GET /vms/{id}/ssh/ws` takes binary frames.
- `openSsh` in `vm.console`, with `appliesTo { principal: [User, Token],
  resource: [Vm] }`. The step-up marker isn't required, because the
  guest's key check is the second factor.
- **Errors, before any byte:**
  - `404`: the VM, or the caller may not read it;
  - `403`: the caller may read it but not open SSH;
  - `409 vm_not_running`;
  - `409 no_vsock_device`: a VM started before #909, until its next
    start;
  - `429 ssh_limit`.

  After a byte has passed, the stream ends with a reason:
  `guest_not_listening`, `vm_stopped`, `vm_migrating`, `node_lost`.

## 6. gxctl

- **`gxctl vm ssh <vm> [-l user] [-- ssh args…]`**
  1. Resolves the VM.
  2. Checks `openSsh` with a dry run, so the error is gxctl's and not
     `ssh`'s.
  3. Execs `ssh -o ProxyCommand="gxctl vm ssh-proxy <id>" -o
     HostKeyAlias=glidex-vm-<id> <user>@glidex-vm-<id> …`.
- **`gxctl vm ssh-proxy <vm id>`** copies stdin to the stream and the
  stream to stdout. It is meant for `ProxyCommand`.
- **`gxctl vm ssh-config [--project P]`** prints `Host glidex-vm-*`
  with the `ProxyCommand`, and an alias for each VM in the project
  (`Host <vm name>.<project>.glidex`). `ssh name.proj.glidex`, `scp`,
  `rsync -e ssh` and VS Code's Remote-SSH then work.
- The profile and token are gxctl's usual ones (17-gxctl-auth.md).

## 7. Security considerations

- **What a server sees:** an encrypted SSH stream. A compromised server
  can deny or record ciphertext. It can't read or inject into a
  session, because the guest's host key is pinned per VM on the client
  (D7).
- **The first connection is TOFU**, as with any SSH host. Pinning host
  keys from the guest's first-boot console output (cloud-init prints
  them) is later (§9).
- **What a node sees:** the same. It can reach every VM's vsock
  anyway; a node is trusted with the VMs it runs (14-clustering.md).
- **QEMU hosts:** any local process can `AF_VSOCK` to a guest's CID on
  port 22. That is the kernel's model, not glidex's. The guest's key
  check still applies.
- **No new listener on the network,** on the host or in the guest.
  The guest's vsock `sshd` is reachable only through the host.
- **A guest can't use this to reach the host:** the connection is
  always opened from the host side. A guest connecting to the host on
  port 22 finds nothing (spec/29 §7.2: only port 8775 has a socket).
- **Site policies** can restrict `openSsh` by source address, tenant or
  project, like `openConsole` (11-security.md §7.6).

## 8. Testing

- **Unit:**
  - the Cloud Hypervisor `CONNECT` handshake against a fake socket,
    including a missing `OK` and a timeout;
  - the per-VM and per-server limits;
  - the audit records at open and close;
  - D6's unit text and its version check.
- **API:** `openSsh` allowed for an operator and refused for a viewer;
  `409` for a stopped VM; a site policy that forbids `openSsh` and not
  `openConsole`.
- **Cluster:** a session relayed from a server to an agent that runs
  the VM, and one that ends when the VM is stopped.
- **Functional, `#[ignore]`d, on a host with KVM:**
  - one VM on Cloud Hypervisor and one on QEMU, each on an isolated
    network;
  - `gxctl vm ssh` runs `true`;
  - `scp` copies 100 MiB both ways and the checksums match;
  - a guest on systemd 255 (Ubuntu 24.04) through D6's unit;
  - a guest on systemd ≥ 256 through the generator.
- **Host check:** on the test cluster, a VM on a NAT network that
  drops traffic to private addresses, reached from a laptop through a
  server, with the VM on an agent.

## 9. Later

- **SSH certificates from glidex's directory.** A per-cluster SSH CA,
  and `gxctl` getting a short-lived user certificate for the caller's
  identity. The guest then trusts the CA (`TrustedUserCAKeys`) instead
  of listing keys. This would remove key distribution, at the cost of
  a CA to guard.
- **Host-key pinning** from the guest's first boot, which the console
  log shows.
- **SSH in the web UI:** it needs a key in the browser, or the
  certificates above.
- **Sessions for agents (spec/29 WI3)**, with the actor chain in the
  audit.

## 10. Open questions

None. Settled on 2026-12-19:

1. `openSsh` is in `vm.console`, not a group of its own (D4).
2. glidex carries D6's unit for guests on systemd < 256 (D6).
3. D6's unit is on by default where glidex seeds (D11).

## 11. Milestones

| | What | Shows |
|---|---|---|
| **GS0** | This spec, its open questions settled (2026-12-19). | |
| **GS1** | The node side: `/cluster/v1/vms/{id}/ssh`, D2's handshake for each backend, limits, and the close reasons. | A cluster test relays bytes to a fake guest socket. |
| **GS2** | The API: `OpenSsh` and the WebSocket, `openSsh` in Cedar, audit, errors. | API tests for each role, and a site policy. |
| **GS3** | gxctl: `vm ssh`, `vm ssh-proxy`, `vm ssh-config`. Docs: a user guide page and the operator's policy example. | The functional test on Cloud Hypervisor and QEMU. |
| **GS4** | D6's unit in the seed, and `vsock_ssh`. | The functional test on a systemd 255 guest. |
| **GS5** | The host check (§8). | A result row here. |

GS1 builds on #909, which is merged. GS4 is independent of GS1–GS3.

## 12. Status

| | |
|---|---|
| Spec \| Code | Nothing built. |
| Tests | None yet. |
| Not yet | GS1–GS5 (GS0 is this spec). |
