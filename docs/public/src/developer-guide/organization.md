# Repository and code organization

This page maps the repository: what each crate is, which process runs
where, how the control plane is split into modules, and where the
protos, the web UI, the packaging and the docs live. For how these
pieces work together at run time, see [Architecture](architecture.md).

Links to source files point at `main` on GitHub.

## Top level

```text
glidex/
├── Cargo.toml        workspace: 17 crates, edition 2024, MIT OR Apache-2.0
├── rustfmt.toml      rustfmt's defaults (edition only)
├── crates/           all Rust code, the web UI and its e2e suite
├── spec/             design specs (contributors)
├── docs/
│   ├── public/       this book (mdBook)
│   ├── internal/     book config that builds spec/ as a book
│   └── site/         landing page of the published site
├── packaging/        systemd units, polkit rule, PAM file, config example
├── scripts/          CI lint and dev/test helpers
├── LICENSES/         MIT and Apache-2.0 texts, COPYRIGHT
└── .github/workflows CI: rust.yml, docs.yml; publish.yml (crates.io), release.yml (release files)
```

## Crates

Every crate is in `crates/` and listed in the workspace
[`Cargo.toml`](https://github.com/CMKL-APEX/glidex/blob/main/Cargo.toml).

| Crate | Kind | What it is | Key modules | Used by |
|---|---|---|---|---|
| `glidex-control-plane` | lib + bin | The server: REST and RPC API, auth and Cedar authorization, the store, controllers, hypervisor drivers, scheduler, clustering, metering. | See [below](#glidex-control-plane) | Run as a service; its tests |
| `gxctl` | bin | The CLI: VMs, networks, storage, directory, tenancy and clusters over the control plane's RPC API, as an interactive shell or one command at a time. Published to crates.io. | `main.rs`, `client.rs`, one file per area | The user, on a host or any other machine |
| `glidex-api` | lib | The RPC API: protos, generated messages, services and clients, and the RPC table. | `build.rs`, `proto/` | Control plane (server), `gxctl` (client); the UI through generated TypeScript |
| `glidex-vm-shim` | lib + bin | Per-VM supervisor: parent of the hypervisor, owner of its console (PTY, console socket, log) and exit record. The library half holds the file formats (`launch.json`, `instance.json`) and the `shim.sock` client. | `supervisor.rs`, `proxy.rs` (console), `replay.rs`, `launch.rs`, `state.rs`, `client.rs`, `vsock_relay.rs` (Cloud Hypervisor's hybrid vsock to `glidex-metad`) | Started by the control plane, one per VM |
| `glidex-hv-client` | lib | Blocking clients for Cloud Hypervisor's HTTP API and QEMU's QMP, and KVM's CPUID with the migration fit check. | `ch.rs`, `qmp.rs`, `stats.rs`, `cpuid.rs`; `arm_id.rs` (aarch64's ID registers and their fit), `events.rs` (Cloud Hypervisor's event monitor: a send's passes), `vmm.rs` (which VMM a node runs, from the installer's record) | Shim and control plane |
| `glidex-volume-nbd` | lib | Shows a volume served over vhost-user-blk (`hyperstor-vhost`'s) to `qemu-img` as an NBD export on a private Unix socket (spec/24-storage.md S58). Depends on no other Glidex crate. | `wire.rs` (vhost-user messages), `volume.rs` (the virtio-blk driver), `nbd.rs` (the server) | The control plane, moving disks onto hyperstor (`controller/disk_volume.rs`) |
| `glidex-ovs` | lib | Everything Glidex does to the host network: OVS install, bridges, uplinks, NAT, VM ports, VFIO and SR-IOV, meters, the metadata endpoint's datapath. Depends on no other Glidex crate. | `bridge.rs`, `uplink.rs`, `nat.rs`, `vm_port.rs`, `vfio.rs`, `sriov.rs`, `metadata.rs`, `install.rs` | `glidex-netd`, `glidex-ovn`, `glidex-metad`, `glidex-install`, control plane |
| `glidex-ovn` | lib | OVN northbound database as Glidex uses it: a desired state and a `sync` that touches only rows Glidex owns. | `lib.rs`, `view.rs` | Control plane (cluster networks) |
| `glidex-dpu` | lib | A BlueField DPU as Glidex uses it (spec/31-dpu.md): `ovs-vsctl` and `virtnet` command builders for VM ports on OVS-DOCA, probe parsing, VF allocation. Depends on no other Glidex crate. | `ovs.rs`, `virtnet.rs`, `probe.rs`, `alloc.rs` | `glidex-dpu-agent`, `glidex-netd` |
| `glidex-dpu-agent` | lib + bin | The agent on a BlueField DPU (spec/31-dpu.md §10.2): `glidex-dpu` behind the netd-style protocol over mutual TLS; the library is its protocol and netd's client. | `proto.rs`, `server.rs`, `client.rs`, `tls.rs` | `glidex-netd` |
| `glidex-netd` | lib + bin | Root network helper daemon wrapping `glidex-ovs`; the library is its wire protocol and client. | `proto.rs`, `client.rs`, `server.rs`, `store.rs` (its own state), `supervisor.rs` (dnsmasq), `boot.rs` | Control plane (client), installer |
| `glidex-stord` | lib + bin | Root storage helper for LVM-thin datastores; protocol and client in the library. | `proto.rs`, `client.rs`, `server.rs`, `lvm.rs`, `devices.rs` (per-VM `DeviceAllow=`) | Control plane |
| `glidex-metad` | lib + bin | The metadata endpoint guests reach at `169.254.169.254`: checks each request, then asks the control plane over `metad.sock`, naming only the VM port's peer address. Holds no key. | `lib.rs` (routes, rate limit), `main.rs`, `vsock.rs` (the host's vsock listener, for QEMU guests) | Run as a service, fed by netd's rules |
| `glidex-meta` | bin | The guest helper: in a VM, relays `169.254.169.254:80` to the host over vsock (port 8775), where `glidex-metad` answers for the VM the device belongs to. Only std and libc, built static (musl) for x86_64 and aarch64 (`scripts/build-guest-helper.sh`); the control plane puts it on the seeds it generates, with its unit `glidex-meta.service`, and each release carries both. | `main.rs`, `glidex-meta.service` | Runs in guests, not on the host |
| `glidex` | lib | The crates.io umbrella: re-exports the library crates above, each behind a feature of its name (`api` by default, `client`, `full`). Holds no code of its own. | `lib.rs` | Users of the libraries from crates.io |
| `glidex-ui` | bin + web app | The Rust binary serves the built UI and proxies `/api` to the control plane; `ui/` is the Vite + React app; `kit/` a copy of glidex-commons' `@glidex/ui-kit` at the pinned tag (`scripts/ui-kit-sync.sh`); `e2e/` its Playwright suite. | `src/main.rs`, `src/home.rs`, `src/tailscale.rs` | Run as a service |
| `glidex-install` | bin | Installer and uninstaller: packages, hypervisors (Pylon with `--with-pylon`), firmware, OVS, users and groups, units, the UI build. | `main.rs`, `uninstall.rs`, `sysconfig.rs`, `tailscale.rs`, `ovn_match.rs` | Run by hand |
| `glidex-e2e` | test crate | Helpers and the end-to-end tests that run against a real Glidex: the nested cluster test, which installs Glidex into VMs of the host's own Glidex, and the metadata endpoint test from inside a guest. | `tests/nested_cluster.rs`, `tests/metadata.rs` | `cargo test -p glidex-e2e` |

Each library's crate-level doc (`//!` in `src/lib.rs`) is the place to
start reading it.

### Shared with hyperstor: glidex-commons

Seven libraries, and the web UI kit, live in their own repository,
[glidex-commons](https://github.com/CMKL-APEX/glidex-commons), because
hyperstor uses them too. The workspace pins one release tag of it for all
seven (`[workspace.dependencies]` in `Cargo.toml`); they keep their names,
so code uses them as before. A change to them is a glidex-commons pull
request and a release, then a pull request here moving the tag; to try
one first, point Cargo at a local checkout with an uncommitted `[patch]`
(glidex-commons' README, "Using it"). `glidex-install` still builds
`glidex-authd` with `cargo build -p glidex-authd`.

| Crate | Kind | What it is | Key modules | Used by |
|---|---|---|---|---|
| `glidex-authd` | lib + bin | Root PAM helper that checks local passwords; protocol and client in the library. | `proto.rs`, `client.rs`, `server.rs`, `pam.rs`, `limiter.rs` | Control plane |
| `glidex-auth` | lib | Core authentication, kept free of Glidex's own records so other services can reuse it: secrets (random values, base62, SHA-256, constant-time compare), session and token rules, a Cedar policy engine generic over a `Model` (schema, policies, entity types, break-glass rule), and OIDC login (code flow with PKCE, device grant, JWKS). | `secrets.rs`, `session.rs`, `token.rs`, `cedar.rs`, `oidc.rs` | Control plane (`auth/`, `authz.rs`, `directory/oidc.rs` specialize it for Glidex); hyperstor's management service |
| `glidex-topology` | lib | A host's topology read from sysfs, with no host tools: NUMA nodes and sockets, the PCIe tree with each function's root port and switch, and network ports with their RDMA devices. Depends on no other Glidex crate. | `numa.rs`, `pci.rs`, `net.rs` | Control plane (`topology.rs`, `pci.rs`); `gxctl`; hyperstor |
| `glidex-tls` | lib | HTTPS listeners, self-signed certificates, reloadable certificates chosen by SNI, client trust, the node's Tailscale certificates. | `lib.rs`, `tailscale.rs` | Control plane, `gxctl`, `glidex-ui`, installer |
| `glidex-trust` | lib | The cluster side of trust with another organization's directory, with no records of its own: offer tokens, signed peer assertions and pinned requests, the feed and reports, checks of a redeem and of a directory's tokens; feature `fake`, a directory in-process for tests. | `wire.rs`, `peer.rs`, `key.rs`, `client.rs`, `cluster.rs`, `tokens.rs`, `feed.rs`, `fake.rs` | Control plane (`trust.rs`, `api/trust.rs`, `api/trusted_login.rs`); hyperstor's management service |
| `glidex-raftstore` | lib | A replicated ReDB store on openraft: transactions recorded as write sets, applied as bytes on every member; waits that don't stall a Tokio worker; an in-process test cluster. | `store.rs`, `raft/`, `wait.rs`, `testing.rs` | Control plane (`store/`, `cluster/raft/`); hyperstor's map service |
| `glidex-ops` | lib | Long operations as records in a `glidex-raftstore` table (34-operations.md): the `{meta, spec, status}` record, start (a retried start answers the running one), cancel, update and prune; each project brings its own kinds (`Work`) and runner. | `lib.rs` | Control plane (`operations/`); hyperstor |

## Processes

```text
             browser                     gxctl / scripts
                │ :5173                        │ :8841 or api.sock
                ▼                              ▼
        glidex-ui (glidex-ui) ── ui.sock ─▶ glidex-control-plane (glidex)
                                           │   │   │        ▲
                    ┌──────────────────────┘   │   └──┐     │ :8842, mutual TLS
                    ▼ unix sockets             ▼      ▼     ▼
   glidex-netd · glidex-stord · glidex-authd   systemd   other nodes' control planes
          (root helpers)                       │
                                               ▼
                               glidex-vm@<id>.service (glidex)
                                 glidex-vm-shim ─▶ cloud-hypervisor | qemu | pylon

   guest ── 169.254.169.254 (netd's rules) ──▶ glidex-metad ── metad.sock ──▶ control plane
   guest: glidex-meta ── vsock ──▶ the VM's shim (Cloud Hypervisor) or the host (QEMU) ──▶ glidex-metad
```

| Binary | Runs as | Started by | Notes |
|---|---|---|---|
| `glidex-image-check` | `glidex-check` | `glidex-image-check@<image id>.service`, a oneshot the control plane starts (allowed by the polkit rule) | Built from the control plane's crate (`bin_image_check.rs`): runs `qemu-img` on a downloaded image, confined to its work directory (36-image-service.md I5). |
| `glidex-control-plane` | `glidex` | `glidex-control-plane.service` | REST and RPC on `:8841`, `/run/glidex-cp/api.sock` (local users) and `/run/glidex-cp/ui.sock` (the UI); node API on `:8842` in a cluster. A few flags run a one-off recovery and exit (`--force-new-cluster`, `--leave-removed`, `--detach-offline`). |
| `glidex-vm-shim` | `glidex` | `glidex-vm@<id>.service`, in `glidex-vms.slice`, started and stopped by the control plane through systemd (allowed by a polkit rule) | `--vm <id> --dir /run/glidex-cp/vms/<id>`. Kernel extraction jobs use the same template (`glidex-vm@extract-<uuid>`). `glidex-vm-shim --kvm-cpuid` also runs once per boot, as root, from `glidex-kvm-cpuid.service`. |
| `glidex-ui` | `glidex-ui` | `glidex-ui.service` | `:5173`. `--dev` runs the Vite dev server instead. |
| `glidex-netd` | root | `glidex-netd.service` | Socket under `/run/glidex`. `glidex-netd --boot-devices` also runs once per boot from `glidex-vfio-boot.service`. |
| `glidex-stord` | root | `glidex-stord.service` | Socket under `/run/glidex-stord`; idle until a volume group is allowed. |
| `glidex-authd` | root | `glidex-authd.socket` (socket activation) | `/run/glidex-authd/auth.sock`, group `glidex`. |
| `glidex-metad` | `glidex-metad` | `glidex-metad.service` | Listens on `169.254.169.254:8775`, where netd's rules bring guests' requests; asks the control plane over `/run/glidex-cp/metad.sock`, which only its user may use. Also answers the vsock channel: shims' connections on `/run/glidex-metad/relay.sock`, and QEMU guests' on the host's vsock port 8775. |
| `glidex-meta` | root, in the guest | `glidex-meta.service` in the guest, written by the generated cloud-init seed or installed by hand from a release | Not on the host: the installer builds it static and puts it in `/usr/local/share/glidex/glidex-meta`, and the control plane copies it into seeds. |
| `pylond` | root | `glidex-pylond.service`, only with `glidex-install --with-pylon` | Pylon's core arbiter, from the separate Pylon project, not this workspace. `/run/pylon/pylond.sock`: Pylon VMs register with it; the control plane reads their statistics and sends live policy updates. |
| `gxctl` | you | you | `api.sock` on the host; HTTPS with a token elsewhere. |
| `glidex-install` | you, with `sudo` | `cargo run -p glidex-install` | Fills in the `.in` units (service user, binary paths) and installs them. |

The unit files are in [`packaging/`](#packaging). The [Operator
guide](../operator-guide/README.md#components) describes the same units
from the operator's side.

## glidex-api: protos and generated code

The proto files are the source of truth for every API type
([`spec/18-grpc.md`](https://github.com/CMKL-APEX/glidex/blob/main/spec/18-grpc.md)
G-D3).

```text
crates/glidex-api/
├── build.rs        protox → checks → rpcs.rs, fields.rs → connectrpc-build
├── buf.yaml        buf lint (STANDARD) and breaking (FILE) rules
├── buf.gen.yaml    TypeScript for the UI → ../glidex-ui/ui/src/gen
├── proto/glidex/<area>/v1/<area>.proto
│                   access, auth, cluster, common, directory (connectors,
│                   federations, invitations, settings, signing_keys), host,
│                   network, storage, system, tenancy, usage, vm, watch
├── proto/glidex/api/v1/options.proto   (glidex.api.v1.op), (glidex.api.v1.secret)
├── proto/glidex/api/v1/errors.proto, types.proto
├── proto/google/rpc/error_details.proto   vendored ErrorInfo
└── src/lib.rs      generated modules, RPCS, rpc(), unknown_field()
```

What
[`build.rs`](https://github.com/CMKL-APEX/glidex/blob/main/crates/glidex-api/build.rs)
does on every `cargo build`, with no `protoc` or `buf` needed:

1. Compiles every `.proto` under `proto/` with `protox`.
2. Fails the build if a rule is broken:
   - every RPC has a `(glidex.api.v1.op)` option with an action, a kind
     (`KIND_READ` or `KIND_WRITE`) and, if any, a REST twin in the form
     `"<METHOD> /path"`;
   - every field's JSON name equals its proto name (`json_name`, G-D11),
     so REST stays `snake_case`;
   - no response message reaches a field marked
     `[(glidex.api.v1.secret) = true]`.
3. Writes `rpcs.rs` (`glidex_api::RPCS`: procedure, service,
   method, Cedar action, kind, REST twin, streaming) and `fields.rs`
   (every message's JSON field names, which the server uses to refuse
   unknown fields).
4. Writes a descriptor set (`glidex_api::DESCRIPTOR_SET`, for server
   reflection) and runs `connectrpc-build` for messages (`buffa` types),
   service traits and clients, included as `glidex_api::proto`.

The TypeScript for the UI is not generated by cargo: run `buf generate`
in `crates/glidex-api` (after `bun install` in `crates/glidex-ui/ui`).
Its output in `crates/glidex-ui/ui/src/gen/` is committed, and CI fails
when it is stale.

## glidex-control-plane

The control plane is one library (`src/lib.rs`) and its server binary
(`src/main.rs`). Its tests
are in `tests/`; the Cedar schema and shipped policies in `policies/`.

### Request path

```text
 HTTP request
   │  api/mod.rs      router: global layers (UI socket and target node, authenticate, cluster gate)
   ├─▶ REST route     api/<area>.rs     decode JSON → call service → encode
   └─▶ RPC procedure  api/rpc/<area>.rs decode message → call service → encode
                         │
                         ▼
                      service/<area>.rs   Cedar checks, not-found vs forbidden,
                         │                quotas, names, the store write
                         ▼
                      state.rs (VmManager), store/, images/, datastore/, …
                         │  spec written; controllers woken
                         ▼
                      controller/*        observe the host, take the next step
```

### Module map

| Area | Modules | What is there |
|---|---|---|
| API adapters | `api/mod.rs`, `api/<area>.rs` | The router and the route table (`routes`: method, path, Cedar action, handler), the `Caller`, auth and audit layers, REST handlers. `api/errors.rs` maps internal errors to REST responses. |
| | `api/rpc/` | RPC adapters per proto package (`vm.rs`, `storage.rs`, …) and `unary`, which finds the operation, applies the listener rules, runs the service function and audits. |
| | `api/gate.rs`, `api/relay.rs` | In a cluster: reads after a barrier, writes forwarded to the leader; host-only requests relayed to the node they name. |
| | `api/op.rs`, `api/issuer.rs`, `api/scim.rs`, `api/trust.rs`, `api/exchange.rs`, `api/trusted_login.rs`, … | HTTP-only endpoints: a directory's OpenID provider, SCIM, trust between clusters and directories, token exchange, login at a trusted directory. |
| | `api/metad.rs` | The router on `metad.sock`: finds the running VM on this node behind a VM port's peer address and answers `glidex-metad` for it. |
| Service layer | `service/` | One transport-neutral function per operation (`service::storage::move_disk`, …). Every decision is made here, so REST and RPC can't drift apart. `ServiceError` carries the stable error code both transports send. |
| Admission | `state.rs` | `VmManager`: validates and writes desired state, then wakes the controllers. |
| Controllers | `controller/` | Level-triggered loops on one work queue (`queue.rs`): `vm.rs`, `disk.rs`, `image.rs`, `network.rs`, `ovn.rs`, `placement.rs`, `extract.rs`, `image_cache.rs`, `store_copies.rs`; `startup.rs` for adoption at start. Live migration: `migration.rs` (what may move where), `migration_source.rs` and `migration_target.rs` (each end's steps); `checkpoint.rs` takes and removes a VM's checkpoints. |
| Long operations | `operations/` | Records of actions that outlive a request, on `glidex-ops` (34-operations.md): the leader's runner (`runner.rs`) and one file per kind (`migrate.rs`, `move_disk.rs`, `import_image.rs`, `evacuate.rs`, `detach.rs`, `rotate_ca.rs`). |
| Sandboxes | `sandbox/` | Checkpoints of a running VM and the forks restored from them (33-agent-sandboxes.md): `checkpoint.rs`, `fork_dir.rs` (a fork's restore directory). |
| Store | `store/` | `db.rs`: Glidex's tables (`tables!`) on `glidex-raftstore`. `mod.rs`: the VM envelopes, events, `SCHEMA_VERSION` and `migrate`. Locks held across a store write are taken through `glidex_raftstore::wait` (see [Contributing](contributing.md#rust)). |
| Cluster | `cluster/` | Membership, join tokens, node PKI and CA rotation, server and agent runtimes, import and departure, leadership transfer (`transfer.rs`); `cluster/raft/` wires `glidex-raftstore` to Glidex's schema. |
| Scheduling | `scheduler.rs`, `node.rs`, `topology.rs`, `pci.rs` | Where a VM runs (decided once, then sticky), nodes, the NUMA summary the scheduler needs (read through `glidex-topology`), PCI devices and pools. |
| VM instances | `instance/`, `hypervisor/`, `paths.rs`, `devaccess.rs`, `vsock.rs` | Running the shim (`instance/runner.rs`: a systemd unit, or detached for dev runs and tests), liveness; drivers turning a VM config into a Cloud Hypervisor, QEMU or Pylon command line (`cloud_hypervisor.rs`, `qemu.rs`, `pylon.rs`); per-VM runtime directories; each VM's vsock device and CID (`vsock.rs`). |
| Images and disks | `images/`, `image_settings.rs`, `bin_image_check.rs`, `cloud_init.rs`, `credentials.rs` | Catalog, verified download, firmware, kernel extraction (`extractor.rs`, the appliance), disk create/resize/extend, spare files (`spare.rs`); the images' home setting (`images.home`); the confined image check's binary; cloud-init seeds; guest credentials. |
| Datastores | `datastore/` | Datastore records, the driver trait with file (`dir`, `shared-dir`), LVM and hyperstor drivers (`file.rs`, `lvm.rs`, `hyperstor.rs`), probing on each node. |
| Networking | `network.rs`, `ipam.rs`, `router.rs`, `ovn_settings.rs` | VM networks and the `glidex-netd` client, cluster IPAM, VPC routers, OVN settings. |
| Authentication | `auth/` | Principals from peer uid, sessions, tokens and passkeys; the bridge to Cedar. |
| Authorization | `authz.rs`, `policies/` | Glidex's Cedar `Model` (entities, roles, break-glass) over `glidex-auth`'s engine. `glidex.cedarschema` declares every action and its groups; `base.cedar` and `roles.cedar` are the shipped policies and role templates. |
| Tenancy and directories | `tenancy.rs`, `tenants.rs`, `directory/`, `trust.rs` | Projects and quotas; tenants and admissions, a directory's settings (self-service tenants, the tenant label) and automatic admissions; directory connectors (PAM, OIDC, presets), invitations, SCIM, pull sync (Google Workspace in `google_directory.rs`), federation and token exchange, signing keys (`issuer.rs`), VMs' workload identity tokens (`workload.rs`); trust between clusters and directories. |
| Metering | `metering/` | Samplers and sources, the hourly exactly-once ledger, rates, retention, queries. |
| Metrics | `metrics.rs` | `GET /metrics` for Prometheus: each server's own Raft view, and the leader's cluster-wide gauges (37-metrics.md). |
| Configuration | `config.rs`, `serve.rs`, `restart.rs` | `/etc/glidex/control-plane.json` (or `GLIDEX_CONFIG`), the listeners, restarting into another mode. |
| Shared types | `models.rs` | VM spec, status and phases, and other internal types. |

### gxctl

`crates/gxctl` is the CLI, meant for crates.io (`cargo install
gxctl`), so it depends only on publishable crates: `glidex-api`, and
`glidex-tls` and `glidex-topology` from glidex-commons (the release tag
when built here, crates.io's same version when published); its tests serve a real control plane
(a dev-dependency). `src/main.rs` holds the interactive shell (rustyline) and the
dispatch; each area has its own file (`vm.rs`, `storage.rs`,
`network.rs`, `access.rs`, `cluster.rs`, `host.rs`, `directory.rs`,
`tenancy.rs`, `usage.rs`, `admin.rs`, `op.rs` for long operations,
`dpu.rs` for DPUs; `dirlogin.rs` for logging in at a directory). `client.rs` has the REST client
and the Connect transport that carries the generated RPC clients over
gxctl's own connection; `config.rs` the login profiles; `console.rs`
the console attach loop. Only the global options are clap; commands
are parsed by hand.

### Tests

`tests/` holds one integration test binary per area (`vm_tests.rs`,
`storage_tests.rs`, `datastore_tests.rs`, `cluster_tests.rs`,
`rpc_tests.rs`, `tenancy_tests.rs`, …) with shared helpers in
`tests/common/`. `functional_tests.rs` boots real guests; most of it is
`#[ignore]`d. See [Contributing](contributing.md#tests).

## Web UI

```text
crates/glidex-ui/
├── src/main.rs        serve ui/dist (or GLIDEX_UI_DIR), proxy /api, TLS, Host allowlist; --dev
├── ui/                Vite + React + TypeScript + Tailwind
│   ├── src/App.tsx    routes → pages
│   ├── src/pages/     one file per page: Dashboard, VmDetail, Disks, Datastores, Cluster, …
│   ├── src/components/  forms, dialogs, cards (CreateVmForm, VmActions, PlacementPicker, …)
│   ├── src/api.ts     every API call; rpc() for RPCs, REST for the rest
│   ├── src/session.tsx  the kit's session layer with Glidex's adapter; capability checks (useCan)
│   ├── src/live.tsx   WatchService stream: live updates
│   └── src/gen/       generated by buf generate (committed; don't edit)
├── kit/               @glidex/ui-kit: Modal, TokenReveal, password form, SSO buttons,
│                      step-up dialog, session provider; takes an AuthApi adapter
└── e2e/               Playwright suite, run with bun
```

`api.ts` sends RPCs over gRPC-Web (`createGrpcWebTransport`, base
`/api`) with JSON messages, through `rpc(Service.method.x, req)`, which
returns the proto JSON the REST twin would answer. REST stays for what
has no RPC (health, login and logout, OIDC redirects, CSV exports, the
console WebSocket, `GET /auth/whoami`). The browser reaches the control
plane through `glidex-ui`, which forwards `/api` to `ui.sock`; that is
the only listener that takes gRPC-Web with a session cookie.

The UI is built with bun (`bun install`, `bun run build`), never npm.
`ui/` is the bun workspace root and lists `../kit` as a workspace, so
`bun install` in `ui/` covers both. The kit holds the login and session
pieces that aren't Glidex-specific, for reuse by other management UIs:
it never imports `api.ts` or `types.ts`; the app hands it an `AuthApi`
adapter (`methods`, `whoami`, `login`, `startSso`, `logout`).
Passkeys, accounts, roles and capability checks stay in `ui/`. See
[`kit/README.md`](https://github.com/CMKL-APEX/glidex/blob/main/crates/glidex-ui/kit/README.md).

## Packaging

[`packaging/`](https://github.com/CMKL-APEX/glidex/blob/main/packaging/)
holds what the installer puts on a host:

| File | What |
|---|---|
| `glidex-control-plane.service.in`, `glidex-vm@.service.in` | Control plane and per-VM units; `@USER@` and `@BIN@` filled in by the installer. |
| `glidex-image-check@.service.in` | One confined run of `glidex-image-check` per downloaded image, as `glidex-check`, seeing only its work directory. |
| `glidex-vms.slice` | Slice for every VM unit. |
| `glidex-ui.service`, `glidex-netd.service`, `glidex-stord.service`, `glidex-authd.socket`, `glidex-authd.service`, `glidex-metad.service`, `glidex-vfio-boot.service`, `glidex-kvm-cpuid.service` | The other units. |
| `glidex-pylond.service` | Pylon's `pylond`, installed only with `--with-pylon`. |
| `50-glidex-vm.rules.in` | Polkit rule: the control plane's user may start, stop and kill its own `glidex-vm@` and `glidex-image-check@` units, nothing else. |
| `glidex.pam` | PAM service for `glidex-authd`. |
| `control-plane.json.example` | Every control plane setting with its default; a test keeps it loadable. |

## Scripts

| Script | What |
|---|---|
| `scripts/lint-store-writes.sh` | CI lint: database writes in the control plane go through the store (see [Contributing](contributing.md#conventions)). |
| `scripts/build-guest-helper.sh` | Build `glidex-meta` static for both architectures, with its unit and `SHA256SUMS` (CI's `guest-helper` job, `release.yml`). |
| `scripts/dev/ui-e2e.sh` | Run the UI e2e suite against a throwaway control plane. |
| `scripts/dev/ui-e2e-full.sh` | The same with nothing skipped (needs an image, KVM and `glidex-netd`). |
| `scripts/dev/fake-lan-setup.sh`, `fake-lan-teardown.sh` | A fake LAN in a network namespace for the uplink tests (root). |

## Specs and docs

- [`spec/`](https://github.com/CMKL-APEX/glidex/blob/main/spec/README.md):
  one file per area (`00-architecture.md`, `12-reconciliation.md`,
  `24-storage.md`, `14-clustering.md`, `18-grpc.md`, `11-security.md`,
  `19-tenancy.md`, …). Its README has a table of contents with each
  file's scope and status (design, draft, implemented). Code cites them
  by path, so they are never moved or renamed.
- `docs/public/`: this book. `docs/internal/`: the mdBook config that
  builds `spec/` as a book. `docs/site/`: the landing page.

## Where do I find…

| What | Where |
|---|---|
| A REST route and its Cedar action | `routes` in `crates/glidex-control-plane/src/api/mod.rs` (`.add("POST", "/disks/{id}/move", "moveDisk", …)`); handler in `api/<area>.rs` |
| An RPC | `crates/glidex-api/proto/glidex/<area>/v1/<area>.proto`; adapter in `api/rpc/<area>.rs` |
| The logic of an operation | `crates/glidex-control-plane/src/service/<area>.rs` |
| A Cedar action, its groups and resource type | `crates/glidex-control-plane/policies/glidex.cedarschema` |
| Who may do what by default | `policies/roles.cedar`, `policies/base.cedar` |
| A controller | `crates/glidex-control-plane/src/controller/<object>.rs` |
| A store table | `tables!` in `crates/glidex-control-plane/src/store/db.rs` |
| A schema migration | `migrate` and `SCHEMA_VERSION` in `crates/glidex-control-plane/src/store/mod.rs` |
| A configuration setting | `crates/glidex-control-plane/src/config.rs`; `packaging/control-plane.json.example` |
| A `gxctl` command | `crates/gxctl/src/<area>.rs` |
| A UI page | Route in `crates/glidex-ui/ui/src/App.tsx`; page in `ui/src/pages/` |
| A UI API call | `crates/glidex-ui/ui/src/api.ts` |
| A hypervisor command line | `crates/glidex-control-plane/src/hypervisor/cloud_hypervisor.rs`, `qemu.rs`, `pylon.rs` |
| What happens on the host network | `crates/glidex-ovs/src/`, behind `glidex-netd` |
| A systemd unit | `packaging/` |
| A CI job | `.github/workflows/rust.yml`, `docs.yml`; `publish.yml` (crates.io), `release.yml` (files attached to a release) |
| The design behind any of these | The `spec/…` reference in the file's `//!` header |
