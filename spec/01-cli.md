# `gxctl` CLI

Source: `crates/gxctl/src/` (`main.rs`: REPL and VM commands;
`client.rs`: transport, token file, error rendering; `console.rs`:
`connect` / `log`; `admin.rs`: access-control commands). Its own crate,
published to crates.io (`cargo install gxctl`); the installer builds it
with the rest.

`gxctl` is an **interactive** shell. Invoking it drops into a
`rustyline` REPL with history and tab completion. Commands talk to
the control plane's REST API (see "Transport" below).

## Transport and authentication

See [11-security.md](11-security.md) §5.1, §5.2, §5.5.

| Option | Effect |
|---|---|
| `--socket <path>` / `GLIDEX_SOCKET` | HTTP over this Unix socket. |
| *(default)* | The first existing socket of `/run/glidex-cp/api.sock` (systemd unit), `$XDG_RUNTIME_DIR/glidex/api.sock`, `/tmp/glidex-<euid>/api.sock` (a control plane started by hand, `paths::run_dir`). |
| `--url http(s)://host:port[/prefix]` (`-s`, alias `--server`) | TCP instead; wins over `--socket`. Plain `http://` is refused unless the host is loopback, so a token never crosses the network in clear text. |
| `--profile P` (`GLIDEX_PROFILE`) | Use the named profile from `~/.config/glidex/config.json` — the file `auth login` generates, holding target URLs, cluster binding, TLS trust and the token together ([17-gxctl-auth.md](17-gxctl-auth.md)). |
| `GLIDEX_CONFIG` | Path to the profile file; empty disables reading it, which is what CI should set. |
| *(no socket, no `--url`)* | TCP to `https://localhost:8841`. |
| `--project <id\|name>` (`-p`) / `GLIDEX_PROJECT` | Project for this session (below). |
| `gxctl [options] <command…>` | Run one REPL command and exit (`gxctl list`, `gxctl --url https://cp:8841 login --oidc`). It exits 1 when the command prints an error or its usage line (an unknown command, a missing argument, a request that fails), 2 when gxctl can't set up its connection (no usable socket, URL or profile, or a profile bound to another cluster), else 0. |

- **Unix socket:** the control plane identifies the caller by peer uid
  (`SO_PEERCRED`); gxctl sends no credentials. Root and `glidex-admin`
  members are break-glass administrators, `glidex-users` members are
  ordinary users, anyone else gets `403`.
- **TCP:** gxctl sends `Authorization: Bearer <token>` with the token
  from `GLIDEX_TOKEN`, else `~/.config/glidex/token` (`$XDG_CONFIG_HOME`
  honoured). The file is written by `login` (directory `0700`, file
  `0600`, written to a temporary file and renamed). gxctl refuses to
  read a token file that group or others can access, or that another
  user owns, and says so. The token is never printed (except once by
  `token create`), logged, put in a URL or shown by `Debug`; the header
  is marked sensitive. Once the config file of [17-gxctl-auth.md §3](17-gxctl-auth.md)
  exists, the credential comes from the selected profile and
  `~/.config/glidex/token` is the legacy fallback — the credential of
  the implicit `localhost` profile.
- **TLS** (`https://`): rustls with the `aws-lc-rs` provider, trusting the
  system store (`rustls-native-certs`), plus `GLIDEX_CA_CERT` (a PEM
  file: a copy of a remote control plane's self-signed certificate),
  plus the local control plane's published certificate
  (`/run/glidex-cp/tls.crt`, or `tls.crt` in a hand-started one's run
  directory) when it exists, so `https://localhost` works with no
  setup. There is no option to skip verification; an unverified
  certificate is an error that names `GLIDEX_CA_CERT` and the
  fingerprint the server sent. HTTP/1.1 only. The profile-based trust
  ladder — `ca_file`/`ca_pem`, TOFU-pinned `pins` for self-signed
  certificates, and the explicit `insecure` last resort — is designed
  in [17-gxctl-auth.md §5](17-gxctl-auth.md); until it lands, the above is
  the whole trust story.
- **Implementation:** `ApiClient` (`client.rs`) opens one connection per
  request (`tokio::net::UnixStream`, `TcpStream`, or `tokio-rustls` over
  it) and runs a hyper 1 `client::conn::http1` handshake on it. Every
  call goes through `ApiClient::send` / `request` / `request_json`; the
  console WebSocket reuses `ApiClient::connect`.

### Errors

API errors (`{"error": code, "message": …, "details": …}`) are shown as
`<code>: <message>`, plus `details` where present (impact and `--force`
hint, minimum disk size, missing host features, quota overruns, policy
validation errors). Special cases:

| Response | Shown as |
|---|---|
| `401 reauth_required` | `<message> (reauth_required)`; over TCP, also that `gxctl auth login --directory`, approved after a new web sign-in, is the login that counts as recent, and that a token login (`--pam-user`, `--oidc`, `--token`) never does (step-up, 11-security.md §7.3, §7.5) |
| `401 unauthenticated` on TCP | `not logged in: … (run gxctl login --oidc / --token, or set GLIDEX_TOKEN)` |
| `403 *` | `permission denied (<code>): <message>` |
| non-JSON body | `HTTP <status>: <body>` |
| profile ↔ server `cluster_id` differ| hard error quoting both ids and the `auth login --rebind` fix ([17-gxctl-auth.md §4.3](17-gxctl-auth.md)) |
| pinned fingerprint no longer matches| hard error with old vs new fingerprint and `auth trust fetch`; never a silent re-pin |
| profile file unreadable / bad| the token-file refusal wording, or path + parser message; `GLIDEX_CONFIG=` ignores the file |

The full table of profile-mode errors, including the `token_command`
helper and all-endpoints-down cases, is [17-gxctl-auth.md §8](17-gxctl-auth.md).

### Projects

`--project` (or `project use` for a session where the server can't store
a default) scopes requests:

- create bodies get `"project"`: `POST /vms`, `POST /disks`,
  `POST /credentials`;
- lists get `?project=`: `GET /vms`, `/disks`, `/credentials`, and so do
  `GET/PUT/DELETE /credentials/{username}`;
- VM name lookups (`resolve_vm`) search the scoped list.

Without it the server uses the caller's default project (`PATCH
/users/me {"default_project"}`, set by `project use <p>`) or, if they
have exactly one, that one. `list` and `get` show each VM's project by
name (ids when `/projects` isn't readable).

## Command reference

| Command | Effect |
|---|---|
| `list` / `ls` | `GET /vms` + table; `STATE` shows `state → desired_state` while they differ |
| `get <name\|id>` | `GET /vms/{id}` with VM-name resolution; also prints the `Ready` reason while not converged (`Waiting:`) and `last_exit` |
| `create` | Interactive prompts → `POST /vms` |
| `create <name> (--image I [--disk-size GiB] \| --root-disk D \| --rootfs PATH) [flags]` | The same request without prompts (§`create` without prompts) |
| `start <name\|id> [--no-wait]` | `POST /vms/{id}/start?wait=60` |
| `place <name\|id> [--node N]` | `PlaceVm`: a stopped or lost VM on another node (spec/24-storage.md §9); prints where it went, or why it waits |
| `stop <name\|id> [--graceful [secs]] [--no-wait]` | `POST /vms/{id}/stop?wait=<w>[&graceful_timeout_secs=<secs>]` (power button first; default 60 s); `w` = max(60, secs + 20), at most 300 |
| `pause <name\|id> [--no-wait]` | `POST /vms/{id}/pause?wait=60` |
| `service-account <name\|id> [--set <service account> \| --none]` | `GetVm` and `ListTokens`: the VM's service account; `--set` (an id, or a name in the VM's project) / `--none`: `UpdateVm` (`service_account`), for its next token ([29-workload-identity.md](29-workload-identity.md) W5) |
| `kernel <name\|id> [--set <image>] [--follow on\|off] [--extract]` | `GetVm`: the kernel image, and the booted and previous kernels when following the guest; `--set`/`--follow`: `UpdateVm` (`kernel`, `kernel_from_disk`), from the next start; `--extract`: `POST /vms/{id}/extract-kernel`, then polls the image (spec/23-kernel-boot.md §10.5) |
| `events <name\|id>` | `GET /vms/{id}/events`: time, actor, reason (warnings highlighted), message |
| `watch [vms,disks,images,networks]` | `GET /watch?kinds=…` (default all): follow changes until Ctrl-C (below) |
| `connect <name\|id>` | `GET /vms/{id}/console`, then the console WebSocket `GET /vms/{id}/console/ws` |
| `log <name\|id>` | `GET /vms/{id}/console/log` (last 1 MiB) |
| `delete <name\|id> [--keep-disk] [--no-wait]` | Confirmation prompt → `DELETE /vms/{id}?wait=60[&keep_disk=true]` |
| `pci` / `pci-devices` | `GET /pci-devices` + table (NUMA node, ready) |
| `node prepare-device|release-device|cordon-device|uncordon-device <node> <address>` | `PrepareDevice`, `ReleaseDevice`, `CordonDevice`, `UncordonDevice` |
| `node topology <node> [--devices]` | `GetNodeTopology`: NUMA nodes with their devices, or the devices with their tree place |
| `attach-device <vm> <path>` | `POST /vms/{id}/devices` |
| `detach-device <vm> <path>` | `DELETE /vms/{id}/devices` |
| `rename <name\|id> <new-name>` | `UpdateVm` (`name`, 12-reconciliation.md §7.7); prints the new name. A root disk the VM made is renamed with it; scripts that used the old name must use the new one or the id |
| `memory <name\|id> [<size>]` | `GetVm`: the VM's memory; with a size (MiB, or `8G`): `UpdateVm` (`mem_size_mib`), from the next start on a running VM (it says so) |
| `attach-disk <vm> <disk>` / `detach-disk <vm> <disk>` | `AttachDisk` / `DetachDisk`, the disk by name or id; on a running VM from the next start (it says so) |
| `attach-network <vm> <network> [--mac <mac>]` / `detach-network …` | `AttachNetwork` / `DetachNetwork`, the network by name or id, `--mac` for one NIC of several on it; on a running VM from the next start (it says so) |
| `credentials` / `creds` | `GET /credentials` + table (no hashes) |
| `credential-add` | Username, hidden password ×2, `.pub` files → `POST /credentials` |
| `credential-passwd <user>` | Hidden password ×2 → `PUT /credentials/{user}` |
| `credential-keys <user>` | `.pub` files → `PUT /credentials/{user}` (replaces keys) |
| `credential-rm <user>` | `DELETE /credentials/{user}` |
| `image catalog` | `GET /images/catalog` |
| `image list` / `images` | `GET /images` |
| `image pull <key\|url> [--name N] [--sha256 H]` | `POST /images`, then polls `GET /images/{id}` with a progress line until ready or failed (Ctrl-C stops watching only) |
| `image pull <key> [--no-kernel]`, `image pull <url> --kernel [--initrd-url U] [--initrd-sha256 H] [--cmdline S]`, `image pull --kernel-path P [--initrd-path P]` | Kernel images (spec/23-kernel-boot.md §4.2): a catalog pull brings its kernel unless `--no-kernel`; waits through `Extracting` and prints the release and command line |
| `image extract-kernel <image>` | `POST /images` with `kernel_from`, then polls until ready |
| `image retry <name\|id>` | `POST /images/{id}/retry`: download a failed image again (follow it with `image list`) |
| `image rm <image>` | `DELETE /images/{id}?wait=60`; prints `Image deleted:` once gone, else `Deleting:` with the reason it waits |
| `disk list` / `disks` | `GET /disks`, attached VM shown by name |
| `disk show <disk>` | `GET /disks/{id}`: path, backing file, partitions |
| `disk create <name> [--size-gib N] [--image I] [--full] [--raw] [--no-extend] [--datastore D]` | `POST /disks?wait=300` (it may wait for its image to download); `--datastore`: where it goes, else the default for disks (spec/24-storage.md S13) |
| `disk resize <disk> <GiB> [--no-extend]` | `POST /disks/{id}/resize?wait=120`; a refused shrink prints the minimum |
| `disk move <disk> --datastore D [--node N] [--flatten]` | `MoveDisk`, waiting up to 300 s: to another datastore (spec/24-storage.md §8.3); prints the disk, or that it is still moving |
| `disk extend-root <disk> [--on-boot]` | `POST /disks/{id}/extend-root?wait=120` |
| `datastore list` / `datastores` | `ListDatastores`: name, default marker, nodes reaching it, the most free space on one, disks, path |
| `datastore show <datastore>` | `GetDatastore`: path and per-node paths, nodes, overcommit, and each node's view (reachable with free/total and path, else its reason) |
| `datastore create <name> (--path P [--shared] \| --lvm VG/POOL \| --hyperstor API[,API...] --pool N --token-file F) [--node-path NODE=P]... [--nodes N,M] [--default] [--no-overcommit]` | `CreateDatastore`: a directory under `/srv/glidex` (spec/24-storage.md §13), each node's own (driver `dir`), or with `--shared` one filesystem every node mounts (`shared-dir`); with `--lvm` LVM-thin on each node (`lvm`, §11.1), `--node-path NODE=VG` naming a node's own volume group; with `--hyperstor` a hyperstor cluster's pool (`hyperstor`, §11.2), enrolling with the token in F |
| `datastore set <datastore> [--node-path NODE=P]... [--nodes N,M \| --all-nodes] [--default \| --no-default] [--overcommit \| --no-overcommit]` | `UpdateDatastore` with the mask of the flags given; `--node-path` replaces the whole map |
| `datastore rm <datastore>` | `DeleteDatastore`; refused while a disk is on it |
| `disk rm <disk>` | Confirmation prompt → `DELETE /disks/{id}`; prints `Deleting:` instead of `Disk deleted:` when the server deferred it (`202`, an operation on the disk finishes first) |
| `networks` / `network list` | `GET /networks` (project networks show their project) |
| `network create <name> [--project P [--isolated] [--vhost-user]] [--subnet CIDR] [--mtu N]` | With `--project`: `POST /projects/{P}/networks` (NAT, or isolated with `--isolated`; tap ports, or vhost-user with `--vhost-user`; generated bridge); without: as `network-add` |
| `network rm <name>` / `network-rm` / `net-rm` | `DELETE /networks/{id}?wait=60`; prints `Network deleted:` once gone, else `Deleting: <name> (the control plane finishes it)` and `Waiting: <Ready reason>: <message>` (e.g. `NetdUnavailable`, `InUse`) |
| `network share <net> <project-id>` | `POST /networks/{net}/shares {project}` (offer, valid 7 days) |
| `network unshare <net> <project-id>` | `DELETE /networks/{net}/shares/{project}` |
| `network shares <project>` | `GET /projects/{p}/network-shares` (offered / accepted) |
| `network accept <project> <net>` | `POST /projects/{p}/network-shares/{net}/accept` |
| `network leave <project> <net>` | `DELETE /projects/{p}/network-shares/{net}` |
| `health` | `GET /health` |
| `version` | `gxctl <version> (<commit>)`, then `GET /auth/server-info`: `server <version> (<commit>) at <target>`; the commit is left out where the build did not record it. `gxctl --version` / `-V` prints the first line only, without a server |
| `help` / `?` | Command list |
| `exit` | Leave the REPL |

### Access control

| Command | Effect |
|---|---|
| `whoami` | `GET /auth/whoami`: user, method, token, teams, break-glass, host roles, project roles (with the principal they come through), default project |
| `login --oidc [--connector ID]` | TCP only. `POST /auth/oidc/device` (`/auth/c/{ID}/device` with `--connector`; `auth login` takes `--connector` too, also for `--pam-user`) → prints the verification URI and user code → polls `POST /auth/oidc/device/poll {device_code, token_name: "gxctl"}` every `interval` s (`202` pending, `429` slow down: +5 s) until it returns `{token}` or `expires_in` passes; the token is checked with `whoami` and saved |
| `login --token` | TCP only. Reads a token from stdin with echo off, checks it with `whoami`, saves it |
| `login` on the Unix socket | Prints that no login is needed |
| `logout [--revoke]` | Deletes the token file (`--revoke`: `DELETE /tokens/{id}` for the current token first) |
| `auth login [--profile P] (--url U… \| --server U…) [--directory [ID] \| --oidc \| --token \| --pam-user U] [--pin sha256/…] [--insecure] [--rebind] [--use] [--save] [--name N] [--days N] [--non-interactive]`| The `auth` group is the canonical surface; `login`, `logout`, `token …` and `whoami` remain as aliases. Connects to the chosen target (TOFU-pinning an untrusted certificate with confirmation or `--pin`), binds the profile to the server's `cluster_id`, proves the credential with `whoami`, and merges it into `config.json` (`0600`) — this is the command that **generates the config file**. Flags per [17-gxctl-auth.md §6.1](17-gxctl-auth.md). |
| `auth login --directory [ID]` | The directory's device grant (`POST /d/{ID}/device_authorization`, default `local`; the web UI's `/device` page approves it), then `token` with `resource=urn:glidex:cluster:<cluster id>` ([19-tenancy.md](19-tenancy.md) D57). The profile keeps `directory {id, refresh_token, resource, access_expires_at}` and the access token as `token`; before each run gxctl refreshes it when it expires within 2 minutes (the refresh token is replaced each time), with no credential on the request |
| `auth logout [--profile P] [--revoke] [--keep-token]`| Drops the profile's credential (`--revoke` deletes that token server-side first, by `identity.token_id`); pins and CA stay, so a later `login` needs only the credential |
| `auth status` / `auth use P` / `auth profiles`| Where am I: target, cluster, trust mode, token and expiry (also the REPL banner); set / clear `current`; list profiles |
| `auth trust list\|fetch\|remove`| Manage a profile's pinned fingerprints; `fetch` compares the server's claim without sending anything else |
| `ui` | Prints the web UI URL (`GLIDEX_UI_URL`, default `https://localhost:5173`) |
| `token list` | `GET /tokens` |
| `token create <name> [--days N] [--service-account [--project P]] [--role ROLE[@PROJECT]]…` | `POST /tokens {name, expires_in_days, kind, project, roles}`; prints the secret once with a warning |
| `token revoke <id>` | `DELETE /tokens/{id}` |
| `tenant list` / `show <t>` / `create <slug> [--name N] [--operator]` / `rename <t> <name>` / `suspend <t>` / `resume <t>` / `delete <t>` | `TenantService` RPCs (spec/19-tenancy.md §14) through the generated connectrpc client, Connect protocol over gxctl's own connection (api.sock or pinned TLS) |
| `tenant members <t>` / `add-member <t> <principal>` / `remove-member <t> <principal>` | `TenantService.ListMembers` / `AddMember` / `RemoveMember` (explicit members; role links on the tenant and its projects make members too) |
| `tenant bindings <t>` / `bind <t> <tenant-admin\|tenant-auditor> <principal>` / `unbind <t> <link>` | `TenantService.ListBindings` / `AddBinding` / `RemoveBinding` |
| `invite list <tenant>` / `create <tenant> <email> --connector C [--role member\|role.tenant-admin\|role.tenant-auditor] [--days N]` / `revoke <id>` | `InvitationService` ([19-tenancy.md](19-tenancy.md) §6.1); `create` prints the link once |
| `federation list <t>` / `show <t> <id>` / `add <t> <id> --issuer U --audience A (--match K=V… --service-account TOKEN [--ttl S] \| --rules-file F)` / `enable` / `disable` / `remove <t> <id>` | `FederationService` ([19-tenancy.md](19-tenancy.md) §9) |
| `admission offer <t> --directory ISSUER [--days N]` / `offers` / `revoke-offer <id>` / `directories` | `AdmissionService` ([19-tenancy.md](19-tenancy.md) D64, D65): offer an admission to another directory's tenant (prints the `gxo_` token once), list and revoke offers, the directories trusted |
| `tenant clusters <t>` / `opt-in <t> --offer TOKEN` / `opt-out <t> --cluster ID` | `TenantService` (D65, D66): at the tenant's directory |
| `directory keys` / `directory keys rotate` | `SigningKeyService` ([19-tenancy.md](19-tenancy.md) D52, D53): the issuer URL and the token signing keys |
| `directory list` / `create <id> --admin-email E [--name T] [--owner SLUG] [--days N] [--trust-domain NAME]` / `delete <id>` | `DirectoryService` ([19-tenancy.md](19-tenancy.md) D59): the host's operator; `create` prints the first administrator's invitation link once (owner defaults to `<id>-admin`) |
| `directory bindings <dir>` / `bind <dir> <directory-admin\|directory-auditor> <principal>` / `unbind <dir> <link>` | `DirectoryService.ListDirectoryBindings` / `AddDirectoryBinding` / `RemoveDirectoryBinding` ([19-tenancy.md](19-tenancy.md) D101) |
| `admission list` / `set <tenant> [key=value…\|unlimited] [--suspend\|--resume]` / `remove <tenant>` | `AdmissionService` RPCs: which tenants this cluster admits and their caps (spec/19-tenancy.md D9, D19) |
| `network host-api <net> on\|off` | `PUT /networks/{id}/host_api`: a node NAT network's guests reach this host's API, or not ([29-workload-identity.md](29-workload-identity.md) §15) |
| `network grant <host-net> [--project P]… [--tenant T]… [--all-projects]` | `PUT /networks/{id}/grants`: who may use a host network, by project or whole tenant (spec/19-tenancy.md D25); the lists replace the current ones |
| `cluster rotate-secrets-key` | `POST /cluster/rotate-secrets-key`: a new key for the connector secrets, on every server (spec/19-tenancy.md §13) |
| `connector list` / `show <id>` | `ConnectorService.ListConnectors` / `GetConnector`: kind, source, rules, team mappings, and whether each secret is set (never its value) |
| `connector add oidc <id> --issuer URL --client-id ID [--name N] [--scope S]… [--groups-claim C] [--domain D]… [--trust-email] [--allow-email E]… [--mfa-acr V]…` / `add pam <id> [--allow-group G]…` / `add google <id> --client-id ID (--domain D… [--trust-2sv] \| --consumer [--allow-email E]…) [--device-client-id ID]` / `add jumpcloud <id> --client-id ID [--groups-claim C] [--allow-email E]…` (19-tenancy.md §5.1), all with `[--jit\|--no-jit] [--require-group G]… [--mfa\|--no-mfa] [--team GROUP=TEAM]… [--default-tenant T] [--token-max-days N]` | `CreateConnector`; prints the `secret set` command for each secret still to set |
| `connector update <id> [--name N] [--enable\|--disable] [same flags]` | `UpdateConnector` with a field mask of the flags given |
| `connector secret set <id> [field] [--from-file PATH]` | `SetSecret` (default field `client_secret`); the value comes from a hidden prompt, piped stdin or the file, never from argv |
| `connector test <id>` / `remove <id>` | `TestConnector` (one line per step) / `DeleteConnector` |
| `project list` / `show <p>` | `GET /projects`, `GET /projects/{p}` (quotas and usage) |
| `project create <name> [--description D] [--tenant T]` | `POST /projects` (in tenant `default` unless `--tenant` names one, by slug or id) |
| `project delete <p>` | Confirmation → `DELETE /projects/{p}` |
| `project quota <p> [key=value…]` | Without edits: show. With: `GET` the current quotas, apply the edits (`vms`, `vcpus`, `memory_mib`, `disk_gib`, `running_vms`, `networks`; `none` = unlimited) and `PATCH /projects/{p} {"quotas": …}` (the server replaces the whole set) |
| `project use <p>` | `PATCH /users/me {"default_project": p}` (`-`/`none` clears). Where the server has no profile (service-account token, auth disabled) the project is used for this session only |
| `binding list <p>` | `GET /projects/{p}/bindings` |
| `binding add <p> <role> <principal>` | `POST /projects/{p}/bindings {role, principal}` |
| `binding remove <p> <binding-id>` | `DELETE /projects/{p}/bindings/{id}` |
| `system-binding list [--node N]` / `add <role> <principal> [--node N]` / `remove <id>` | `GET/POST/DELETE /system/bindings` (`?node=` / `node` for one node's host) |
| `user list` | `GET /users` (with identities) |
| `user add <email> --tenant T --connector C [--role R] [--name N]` | `CreateUser` with `pending` (19-tenancy.md D77) |
| `team list` / `create <name>` / `delete <team>` | `GET/POST /teams`, `DELETE /teams/{id}` |
| `team add-member <team> <user-id>` / `remove-member …` | `PUT/DELETE /teams/{id}/members/{user}` (team by id or name) |
| `policy list` / `show <id>` | `GET /authz/policies`, `GET /authz/policies/{id}` |
| `policy put <id> <file> [--disable] [--description D]` | `GET` the current `version` (`0` if new; base/role/file policies are refused), then `PUT /authz/policies/{id} {text, description, enabled, version}` |
| `policy delete <id>` | Confirmation → `DELETE /authz/policies/{id}?version=<current>` |
| `policy validate <id> <file>` | `POST /authz/validate {id, text}` |
| `policy history <id>` | `GET /authz/policies/{id}/versions` |
| `policy reload` | `POST /authz/reload` |
| `audit [--project P] [--since <unix-ms>] [--limit N] [--user U]` | `GET /audit?…` (`--project` defaults to the session project) |
| `usage bandwidth\|disk-io\|compute [--month YYYY-MM] [--by k,…] [--project P] [--csv]` | `GET /usage/bandwidth` / `/usage/disk-io` / `/usage/compute`: average, 30-second peak and 95th percentile per group |
| `stats <vm>` | `GET /vms/{id}/stats`: current CPU, memory, NIC and disk rates |
| `bandwidth <vm> \| --network N`, `io <vm> \| --disk D`, `compute <vm>` `[--from D] [--to D]` | The 5-minute series and its 95th percentile |
| `usage [--project P] [--from D] [--to D] [--by k,…] [--granularity hour\|day\|month] [--meters m,…] [--tz Z] [--csv]` | `GET /usage?…`: this billing month by project unless told otherwise; prints each bucket's meters in presentation units (core-hours, GiB, Mbps…), or the raw CSV with `--csv` ([13-metering.md §12](13-metering.md#12-cli-and-ui)) |

Roles are written as `owner` or `role.owner` (a name with a `.` is
taken as is, e.g. `grant.host-paths`). Principals are `user:<id>`,
`team:<id>` (team ids may contain `:`, e.g. `team:unix:glidex-admin`) or
`token:<id>`, sent as the API's entity JSON `{"type": "User", "id": …}`.

### Argument parsing

The REPL line is split into words with single and double quotes and
backslash escapes (`project create lab --description "Lab VMs"`).

### Tab completion

Both the REPL and the path prompts use a rustyline `Editor` with
`GxHelper` (`CompletionType::List`: Tab completes the common prefix, a
second Tab lists candidates). `CompletionMode` picks the behavior:

- **`Command`** (REPL line): the first word completes against
  `COMMANDS` (aliases included; keep it in sync with `handle_words`).
  The second word completes against `SUBCOMMANDS` for commands that have
  them (`image`, `disk`, `ovs`, `login`, `token`, `project`, `binding`,
  `system-binding`, `user`, `team`, `policy`, `network`, …). Later words
  complete as file paths only where `PATH_ARGS` says the command takes
  one (`attach-device <vm> <path>`, `detach-device <vm> <path>`, `policy
  put|validate <id> <file>`); other arguments get no candidates.
- **`Path`** (`prompt_path` / `prompt_path_optional`): firmware, kernel,
  disk image, cloud-init seed, VFIO device and SSH key file prompts.
  Completion applies to the segment after the last comma, since commas
  aren't a rustyline word break and several prompts take lists.

Rustyline's `FilenameCompleter` expands `~` and escapes spaces
(`my\ dir/`); `prompt_path` unescapes the answer so callers get the
real path. When stdin isn't a terminal, `prompt_path` falls back to
plain `read_line`, so piped input keeps working. Ctrl-C/Ctrl-D at a path
prompt answer it with an empty line.

### Credential input

Passwords are read with terminal echo off (`prompt_hidden`, termios
`ECHO` cleared; plain `read_line` when stdin isn't a TTY) and asked twice.
SSH keys are read client-side from `.pub` files; a file containing
`PRIVATE KEY` is refused before anything is sent, and the error never
echoes file contents. Request structs carrying a password don't derive
`Debug`.

### Lifecycle commands wait

`start`, `stop`, `pause` and `delete` change the VM's desired state
([12-reconciliation.md §12.3](12-reconciliation.md#123-waitsecs-d20)), so by
default they send `?wait` and print the VM as the controller left it:
`Success: VM <name> is now <state>`, plus `Not there yet: <Ready
reason>: <message>` when the wait ended before the VM converged (a
`202`: e.g. still starting, crash-loop backoff, disk busy). A failed
reconcile comes back as the usual API error (`Error: …`), as the
synchronous calls of earlier releases did. `--no-wait` returns at once
with `state → desired_state`; `get` or `events` shows how it went.

`disk create`, `resize` and `extend-root` wait the same way
([10-images.md §8](10-images.md#8-rest-api)) and print the disk's size,
format and status, plus `Not there yet: <Ready reason>: <message>` when
it has not converged (e.g. `ImageNotReady` while its image downloads,
`ResizePending` / `ExtendRootPending` while a VM has it open). They have
no `--no-wait`. `events` covers VMs only; disk, image and network events
are on the API (`GET /{disks,images,networks}/{id}/events`).

### `watch`

`watch [kinds]` opens `GET /watch` ([06-rest-api.md](06-rest-api.md#live-stream-get-watch))
and prints `Synced: N objects; changes follow`, then one line per
change: `HH:MM:SS  <kind> <name> <what>`, where `what` is a VM's state
(`state → desired` while they differ), a disk's status, an image's state
(`downloading N%` while it downloads) or a network's phase, prefixed
`deleting (…)` while it is being deleted and followed by
` — <Ready reason>: <message>` while `Ready` isn't `True`. A removed
object prints `deleted` in red. When the server ends the stream (after
5 minutes, or a restart) it reconnects and prints only what really
changed meanwhile. Ctrl-C stops it.

`state → desired` (`format_vm_state`) is printed whenever the two
differ, treating `created` as `stopped`; `failed` and `unknown` are
shown in bold red.

### Name vs id resolution

Every command that takes a `<name|id>` argument goes through
`CliClient::resolve_vm`. It first tries an exact id match by asking
`GET /vms/{arg}`; on 404 it falls back to `GET /vms` and searches for
a unique `name == arg` match. Ambiguous or missing names produce a
clear error before any mutation is attempted.

### `create` prompts

Interactive `handle_create` asks, in order:

1. VM name (required, unique).
2. vCPU count (default 1).
3. Memory in MiB (default 512).
4. Hypervisor choice: `cloudhypervisor | qemu`, default
   `cloudhypervisor`. Aliases: `ch`, `q`. Asked first
   because it decides which of the following prompts appear.
5. UEFI firmware: a firmware image built for the hypervisor
   ([10-images.md](10-images.md#41-firmware-catalog)), defaulting to the newest
   ready one (sent as `firmware`); `none` selects kernel boot; an
   absolute path is sent as `firmware_path` (needs `useHostPath`). With no
   firmware image it says which to pull (`image pull --firmware
   cloudhv-edk2` or `ovmf`) and defaults to `none`.
6. Kernel image path (required, no default) — skipped for firmware
   boot.
7. Boot disk. For firmware boot: `image` / `disk` / `path`, defaulting to
   `image` when a downloaded image is ready. `image` asks for the image
   (first ready one by default) and a root disk size in GiB (default from
   the server, 10); `disk` asks for an existing disk. `path` (and kernel
   boot) asks for a disk image or rootfs path, as before. Then optional
   data disks, comma-separated names.
8. *(firmware boot only)* cloud-init seed image (optional; empty →
   auto-generated at start, see [04-hypervisors.md](04-hypervisors.md#firmware-boot)).
   *(auto-generated seed only)* Login credential: lists the project's
   stored usernames; empty → none, and the VM has no way to log in. If
   the project has a credential named after the signed-in user, that is
   the default instead (`none` for no login). With
   no credentials in the project gxctl says "no login available" and
   doesn't ask.
9. Kernel args (optional — server default `console=ttyS0 root=/dev/vda reboot=k panic=1`,
   `console=ttyAMA0` on aarch64) —
   skipped for firmware boot.
10. Optional VFIO PCI devices, comma-separated sysfs paths.

The request is `POST /vms`. Tilde in paths is expanded server-side
(see [03-data-model.md](03-data-model.md)); the CLI does not do it itself.

### `create` without prompts

`create <name> [flags]` (any argument after `create`) builds the same
request from flags, for scripts. Each prompt has a flag; what isn't given
takes the prompt's default, looked up the same way (newest firmware image
for the hypervisor, the boot image's own kernel, the signed-in user's
credential, the `default` network). Rules:

- Exactly one boot disk: `--image` (with optional `--disk-size`),
  `--root-disk` or `--rootfs`. There is no default image: a script says
  which.
- An unknown flag, a flag without its value, a malformed number or size,
  or flags that don't go together (`--initrd` without a kernel path,
  `--follow-kernel` with a host path, `--kernel` with firmware boot,
  `--network none` with other networks) are refused before any request.
- `--start` sends `power: running`; without it the VM is created
  stopped, as with the prompts.
- A one-shot run (`gxctl create …`) exits 1 when the create fails, so a
  script can tell, as every one-shot command does (below).


### `connect` loop

The VM's console socket is in its private `0700` run directory
(`paths::vm_dir`), so gxctl goes through the API
(`bin/gxctl/console.rs`):

1. `GetConsoleInfo` → `available`; a VM with no instance is refused
   before anything else. A VM whose guest has exited but whose shim is
   not yet released still connects and replays its log.
2. The console is the bidi RPC `VmService.Console`, on an HTTP/2
   connection of its own made like every other (Unix socket, TCP or
   TLS, with the bearer token on TCP). The first message is
   `{open: {id}}`; the server's answer, or its refusal (unknown VM, not
   allowed, no console), comes back before the terminal is touched.
   Local peers and token holders need no console ticket (tickets are for
   browser sessions, 11-security.md §5.6). Browsers use the WebSocket
   instead (gRPC-Web can't stream both ways).
3. stdin goes into raw mode (termios: no `ICANON`, `ECHO`, `ISIG`, so
   Ctrl+C reaches the guest). A thread `poll`s fd 0 every 100 ms and
   `read`s it directly, forwarding chunks over a channel; it stops at
   `0x1D` (`Ctrl+]`), sending what came before it.
4. The async loop writes each `output` message to stdout and sends
   stdin chunks as `input` messages, until `Ctrl+]` ("Detached from
   console") or the server ends the stream ("Console closed").
5. The terminal is restored.

The console proxy behind it supports many clients, so several
`gxctl connect` sessions and browser sessions can share a VM. They all
see the same output and share one input stream (no locking). The
terminal size is not sent ([02-console.md](02-console.md) "Known gaps").

### `log` command

`GetConsoleLog` (`GET /vms/{id}/console/log`, needs `vm.console`) returns the last 1 MiB
of the captured console output, printed as is. Not a follow; to
live-tail, use `connect`. The log spans the VM's earlier instances,
separated by `--- glidex: instance … ---` lines; the rotated
`console.log.1` (`?previous=true`) has no gxctl command yet.
