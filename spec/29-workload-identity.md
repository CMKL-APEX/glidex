# Workload identity

Status: **draft**; WI0, WI1a, WI1b-1, WI1b-2's first part, WI1c (vsock) and WI2-k8s (Kubernetes as a relying party) implemented (§13, §15). Extends
[19-tenancy.md](19-tenancy.md) (§7 tokens, §9 workload federation, T6),
[11-security.md](11-security.md) (§7 Cedar) and [09-networking.md](09-networking.md).
§11 lists the changes other documents need once this is accepted.

Glidex already trusts identities from **outside**: a tenant's workload
federation (19-tenancy.md §9, T5) trades a CI job's JWT for a short-lived
token acting as a service account, so the job stores no glidex secret.
Glidex gives **its own VMs** no identity. Software in a guest that has to
call glidex (a Kubernetes node joining a cluster, a storage driver, a
backup agent, an AI agent) or anything else (object storage, Vault, a
cloud provider) needs a long-lived secret placed in the guest: in its
cloud-init user-data, so in the seed image and on its disk, valid until
someone revokes it.

This document makes glidex an **identity provider for its VMs**: a guest
asks a local endpoint for a short-lived, audience-bound token that says
which VM it is, in which project and tenant; glidex itself and outside
systems verify it against the published keys. A VM with a **service
account** attached can also get glidex API tokens for that account, with
nothing stored in the guest. It comes before managed applications
([26-apps.md](26-apps.md)) so that none of them ships secrets into
guests.

| | Today | With this design |
|---|---|---|
| A guest calling the glidex API | An API token (`gxt_`) placed in the guest by hand or in user-data, long-lived | An access token for the VM's service account from the metadata endpoint, ≤ 1 h, rotated by asking again |
| A guest calling an outside service | That service's own long-lived secret | A JWT for that service's audience; the service trusts the directory's issuer (OIDC discovery, JWKS) |
| Which VM made a call | Unknown: the token is the caller | The VM, its project and tenant, in the token and in glidex's audit log |
| Revocation | Revoke the token everywhere it was copied | Detach the service account or delete the VM: no new tokens; existing ones expire within their TTL |

## 1. Scope

- **In:** the directory as the issuer of workload tokens (keys, OIDC
  discovery, JWKS); the guest metadata endpoint over the network and
  over vsock, served by a per-node `glidex-metad`; the token's claims;
  attaching a service account to a VM, and who may; glidex API tokens
  for that service account; exchanging a VM's token at
  `POST /auth/exchange`; audit; how it works before and after T6; the
  token model's room for delegation (§8).
- **Later, designed here:** delegated tokens for agents acting on behalf
  of a user (§8, milestone WI3).
- **Out:** identities for processes or containers inside a guest (a
  Kubernetes cluster gives its pods their own, which it can federate
  through T5); a guest agent the host drives (the vsock helper, W15,
  only relays the guest's own requests and takes no commands); hardware attestation (TPM, SEV-SNP, TDX);
  secrets storage. User-data is not a secret store, and nothing here
  makes it one.

## 2. Decisions

| # | Topic | Decision | Why |
|---|---|---|---|
| W1 | Trust domain | Workload tokens are issued by the VM's **directory**, under its issuer URL (19-tenancy.md D27: `https://<host>/d/<directory>`), with its signing keys. A cluster is never an issuer. | One stable issuer per organization, the same one its people log in with (T6, D11). Outside systems trust it once, however many clusters run the tenant's VMs; an issuer URL written into customers' AWS or Vault configuration can't be moved later. |
| W2 | Who vouches for the VM | The **cluster** running the VM is the only one that knows which VM asks; it attests, the directory's key signs. Before T6 (one control plane, directory `local`) that is one process. With T6 the directory gives each cluster it trusts a **delegated signing key** (§6) that it lists in its own JWKS, so a cluster mints tokens while cut off from its directory, and a relying party still trusts the directory alone. | Clusters keep running workloads through a partition (19-tenancy.md T6 staleness); the directory stays the single root and can withdraw a cluster's key at once. |
| W3 | Delivery | A **link-local metadata endpoint** at `169.254.169.254:80` on every network a VM has, answered by a per-node daemon, **`glidex-metad`** (W11). It identifies the VM by the **port** a request arrives on, never by a source address alone. Requests need the header `Metadata-Flavor: Glidex`; replies leave with IP TTL 1. vsock is a second channel (W12). | Works from any cloud image with `curl`, on every network the VM has, with no agent. The port is what OVN and the node bridge already bind to the VM, so a guest can't claim to be another VM; the header and TTL defeat request forgery (SSRF) through a proxy in the guest and forwarding beyond it. |
| W4 | Every VM has an identity | Any running VM may fetch its **identity token** (§4.2) for any audience; it grants nothing in glidex by itself. Rights come only from an attached service account (W5). | Identity is safe to give: an outside service decides what a VM's identity may do, as with any OIDC issuer. |
| W5 | Service account on a VM | A VM may name **one service account** (`service_account`: a `SERVICE_ACCOUNT` token of a project of the VM's tenant). Setting it needs `useServiceAccount` on that service account's project (§7), not only `updateVm`. It can change while the VM runs and applies to the next token. | Without its own action, anyone who can create VMs could act as every service account in reach (the escalation GCP guards with `iam.serviceAccountUser`). |
| W6 | Glidex tokens for the VM | `GET /v1/glidex/token` on the metadata endpoint returns an **access token for the cluster** (`aud` = cluster id, 19-tenancy.md §7.3) acting as the VM's service account: a federated token (D48) with origin `vm`, TTL 15 min by default, at most 1 h, never past the service account's own expiry. No service account, no token (`404`). | The guest never holds a `gxt_` secret; rights stay on the service account's role links, as for T5. |
| W7 | Outside relying parties | The directory publishes `/.well-known/openid-configuration` and its JWKS (already needed for T6 logins). An identity token's `aud` is what the guest asks for; there is no default audience. | AWS IAM OIDC providers, Vault's JWT auth, Google workload identity federation and Kubernetes accept any issuer that publishes these. |
| W8 | Lifetimes and revocation | **Identity tokens 15 min** by default; a guest may ask for 10 min to 1 h. **Glidex tokens 15 min** (T5's default, D48), at most 1 h. `glidex-metad` hands out the same token until 80% of its lifetime has passed, then a new one, so a guest that asks again always holds one with time left (§4.4). Deleting or stopping the VM, detaching or revoking its service account, or (T6) withdrawing the cluster's key, stops new tokens at once; issued tokens live until `exp`. | Short lifetimes are the revocation; relying parties need no revocation list. Shorter than GCP's and Kubernetes' 1 h because asking is local and cheap; longer than SPIRE's 5 min JWT-SVIDs so a guest that caches naively doesn't fail; well short of Azure's 24 h tokens that can't be revoked (§4.4). |
| W9 | Claims | `sub` is a SPIFFE ID, `spiffe://<trust domain>/tenant/<t>/project/<p>/vm/<vm id>` (trust domain: W13); glidex-specific claims sit under one `glidex` object (§4.2). | SPIFFE JWT-SVIDs require a SPIFFE ID as `sub`, so SPIFFE-aware software accepts the token as is (19-tenancy.md §20); one namespace keeps claims from colliding with relying parties' own. |
| W10 | Delegation (agents) | Tokens and audit records carry an **actor chain** from the start: a token obtained by an agent acting for a user names the user as `sub` and the agent in `act` (RFC 8693 §4.1). Issuing such tokens is milestone WI3 (§8). | Retrofitting "who acted for whom" into a token format and the audit later is a breaking change; carrying the field costs nothing now. |
| W11 | `glidex-metad` | One **per-node daemon** serves the endpoint for every VM on its node. **netd** steers `169.254.169.254:80` from each VM port to it and tells it which port is which VM (§7.1). It never signs: it asks the control plane, authenticated as its node, to mint for a VM, and the control plane refuses a VM that isn't running **on that node**. | netd already owns every VM port and the node's datapaths, so steering stays where networking is (11-security.md §8) and metad needs no network privileges. One daemon per node, not per VM. A compromised node can mint only for the VMs it runs, which it controls anyway. |
| W12 | vsock | A **second channel**: the same HTTP API over virtio-vsock, for VMs with no network, or whose networks the guest firewalls off. Every VM gets a vsock device; the guest connects to the host (CID 2) on a fixed port. The VM is known from the device the connection came through, with no address at all (§7.2). Needs a vsock-capable client in the guest: the `glidex-meta` helper (W15) relays `169.254.169.254` to it, so guest software sees one endpoint. WI1c comes before the OVN datapath (W14). | Isolated and network-less VMs still get identity, and an identity that depends on no network setting is the strongest binding glidex can offer. |
| W13 | Trust domain | Each directory has a **trust domain**, a SPIFFE name with no path: by default `<directory slug>.<issuer host>` (`local.glidex.example.org`); a directory owner may set one under a domain the organization owns (`acme.com`, `glidex.acme.internal`) when the directory is created. It is **fixed once the first token is issued**. It need not resolve in DNS. A directory whose issuer has no public URL still issues tokens: glidex verifies them itself, and relying parties that can take keys directly (Vault's static JWKS, Kubernetes) are given the JWKS; those that fetch discovery themselves (AWS) need a public issuer. | SPIFFE trust domains carry no path, so hosted directories sharing a host (D27) need distinct names; every `sub` embeds it, so changing it would break every relying party's rules. |
| W14 | vsock first | **WI1c (vsock) is built before WI1b-2's second part** (the tc/eBPF datapath, §15). With the helper in the guest, every VM gets identity whatever its networks: OVN, isolated, bridged, DPDK or none. The network endpoint stays for guests without the helper (stock images, Windows), and the eBPF datapath follows WI1c to bring those to OVN networks too. *Decided 2026-12-19.* | vsock binds the VM by the device its connection comes through, which no network setting, address or OVS restart changes. It needs no BPF code in netd and no particular host kernel, and it covers vhost-user (DPDK) ports, which eBPF can't. Its cost is a binary in the guest, which W15 keeps small. |
| W15 | `glidex-meta`, the guest helper | A small static binary (x86_64 and aarch64, musl) run by a systemd unit in the guest. It puts `169.254.169.254/32` on a dummy interface `glidex-meta0`, listens on its port 80 and relays each connection, byte for byte, to the host (CID 2) on vsock port **8775**. It adds no header, holds no token and keeps no state; it takes no connection from the host. If the VM has no vsock device it exits and the network endpoint (§7.1) answers as before. | Unchanged guest software (`curl`, cloud SDKs, Vault Agent) keeps using `http://169.254.169.254`. The address is local in the guest, so the guest's routes and firewalls don't matter. A pure relay leaves every rule of the endpoint (the header, `Forwarded` refused, the rate limit) to metad, in one place. |
| W16 | Delivering `glidex-meta` | glidex puts the helper (the guest's architecture, about 1 MiB) on the **cloud-init seed it generates**, with a unit that installs and starts it at first boot. **On by default** wherever glidex generates the seed; a VM field `metadata_helper: false` leaves it out. It is also published as a release file for images built elsewhere. *Decided 2026-12-19.* | Stock cloud images get it with no network and no package repository; a VM whose owner doesn't want it says so once. |
| W17 | `/dev/vhost-vsock` for QEMU | The kernel's own device, opened through the **`kvm` group**, as `/dev/kvm` is: systemd's udev rules already give `/dev/vhost-vsock` to `kvm` (`0660`), the VM units already have that group, and they gain `DeviceAllow=/dev/vhost-vsock rw`. A host whose VMs can't open it starts QEMU VMs without the device. *Decided 2026-12-19 as a udev rule for the `glidex` group; changed in task 1 once the device turned out to be `kvm`'s already.* | The kernel's vhost-vsock needs no extra process per VM (unlike `vhost-device-vsock`, §7.2), and no rule of glidex's own. |
| W18 | `glidex-meta` outside the seed | Each **GitHub release** carries the helper: a workflow run when a release is published builds it from the release's tag for both architectures and attaches `glidex-meta-x86_64`, `glidex-meta-aarch64`, the unit `glidex-meta.service` and `SHA256SUMS`. The unit has one source, `crates/glidex-meta/glidex-meta.service`, which the seed embeds too. A VM whose seed never installed it (it first booted before its host had the helper, or its image was built elsewhere) gets it **by hand**, by the user guide's procedure; glidex never reinstalls it on an existing guest. **The web UI** sets `metadata_helper` when a VM is created, on by default, and the VM's page shows it. *Decided 2026-12-20.* | cloud-init installs files once per instance id, and changing the id would redo the guest's first boot (new SSH host keys and more); reinstalling at every boot would depend on cloud-init rereading user-data it has cached. A release file and a short procedure cover both cases with no change to how guests boot. |
| W19 | Kubernetes as a relying party (WI2) | A Kubernetes API server trusts a directory's issuer through its **JWT authenticator** (structured authentication configuration, `apiserver.config.k8s.io/v1`, `--authentication-config`), as it trusts any OIDC issuer; nothing changes in glidex's tokens. The guest asks for a token whose `aud` is the API server's URL (or another audience the cluster names) and sends it as a bearer token. | Kubernetes has accepted outside issuers this way since its OIDC flags; the structured configuration allows several issuers, CEL mappings and validation, and reloads without a restart. |
| W20 | Mapping in Kubernetes | User name **`glidex:` + `sub`** (the SPIFFE ID: unique, never reused). Groups **`glidex:tenant:<tenant>`** and **`glidex:project:<tenant>/<project>`**, from `glidex.tenant` and `glidex.project`, so RBAC can bind a whole project as well as one VM. A claim validation rule requires `sub` to start with `spiffe://<trust domain>/`. | Settled 2026-12-21. Groups use slugs, as the claims carry them (§4.2): renaming a tenant or project changes its group, and its bindings must follow. Binding one VM (by user name) never changes. |
| W21 | The generator | glidex prints the **authenticator configuration** for a directory: `GET /directory/kubernetes-authentication?audience=<aud>` (the caller's directory, beside `/directory/keys`) answers the `jwt` entry (issuer URL, audience, the W20 mappings and rule) and an example `RoleBinding` of a project's group; `gxctl directory kubernetes-auth` prints it (`--audience`, `--ca-file` to embed the issuer's CA when it isn't publicly trusted), and the directory's page in the UI has a **Kubernetes** copy button. Any signed-in user of the directory may read it: it holds no secret, and the issuer is public in the discovery document anyway. | Settled 2026-12-21 (docs, check and generator). Like the federation card's exchange snippet: the mapping in W20 is easy to get wrong by hand (prefixes, CEL quoting). |
| W22 | The Kubernetes check | **k3s in a glidex VM** on the test cluster, its API server given W21's configuration; a second VM calls it with its identity token. Nothing outside glidex is needed, and both VMs are deleted afterwards. | Settled 2026-12-21. |
| W23 | Vault as a relying party (WI2) | Vault, and OpenBao, its fork with the same API, trust a directory's issuer through a **JWT auth mount** (`auth/jwt`, `role_type=jwt`); nothing changes in glidex's tokens. The mount reads the keys by **discovery**: `oidc_discovery_url` is the directory's issuer URL, `bound_issuer` the same, and `oidc_discovery_ca_pem` its CA when that isn't publicly trusted. The guest asks for a token whose `aud` is the role's audience and logs in with `write auth/jwt/login role=<role> jwt=-`, the token on standard input. | Settled 2026-12-31. Discovery follows the directory's key rotation (§4.4) with no change in Vault; static `jwt_validation_pubkeys` would have to be updated by hand at each rotation. Vault must reach the issuer over HTTPS. |
| W24 | Mapping in Vault | **One role per project**: `user_claim` **`sub`**, so each VM is its own entity alias, never reused; `bound_audiences` the role's audience; `bound_claims` **`/glidex/tenant`** and **`/glidex/project`** (JSON pointers into the `glidex` claim, §4.2); `claim_mappings` of `/glidex/tenant`, `/glidex/project` and `/glidex/vm/name` to alias metadata `tenant`, `project` and `vm_name`, so one templated policy can serve every project. One VM is bound by adding `bound_subject` (its SPIFFE ID). `token_ttl` is no longer than the identity token's lifetime by default (15 min); the role keeps Vault's expiration leeway. | Settled 2026-12-31 (a role per project). The claims carry slugs (§4.2): renaming a tenant or project changes what the role must match, as with W20's groups. |
| W25 | The Vault generator | `GET /directory/vault-authentication?audience=<aud>&tenant=<t>&project=<p>` (the caller's directory, beside W21's route) answers two JSON request bodies: the mount's **config** (W23) and the project's **role** (W24), with `role` (default `<tenant>-<project>`) and `policies` (comma-separated; default the role's name, so one policy per project) as options. `gxctl directory vault-auth` prints them as two commands, `bao write auth/jwt/config -` and `bao write auth/jwt/role/<role> -`, each reading its body from a heredoc (`--audience`, `--tenant`, `--project`, `--ca-file`, `--role`, `--policy`, `--mount` for a mount other than `jwt`, `--cli vault` for the `vault` command); the directory's page in the UI has a **Vault** card beside the Kubernetes one. Any signed-in user of the directory may read it, as W21. | Settled 2026-12-31 (docs, check and generator). JSON pointers, the audience list and the PEM's escaping are easy to get wrong by hand; the bodies hold no secret. |
| W26 | The Vault check | **OpenBao in a glidex VM** on the test cluster, a dev server whose root token never leaves that VM, given W25's config and role; VMs of two projects log in with their identity tokens. Nothing outside glidex is needed, and the VMs are deleted afterwards. The docs say the steps apply to Vault as well. | Settled 2026-12-31. OpenBao is under the MPL, so a public repository's test can install it without a licence question; its `auth/jwt` is Vault's. |

## 3. Relation to tenancy (T5, T6, T7)

This design takes T6's direction instead of competing with it.

- **The directory stays the identity provider** (D11, D27). People get ID
  and access tokens from it (T6 §7); VMs get workload tokens from it.
  Both use the directory's signing keys and the same JWKS. Building the
  issuer here (milestone WI0) is work T6 needs anyway.
- **T5 federation is reused, not duplicated.** A VM's glidex token (W6)
  is a federated token (D48) whose origin is the VM instead of an outside
  issuer: the same record, principal (the service account's `Token`),
  TTL rules and audit. A directory trusts its own workload tokens
  without a federation record; another directory's can be trusted
  through an ordinary T5 federation (its issuer is a public `https` URL).
- **Audience binding (§7.3) holds:** glidex tokens are addressed to one
  cluster; identity tokens to the audience the guest names, never to a
  directory or a cluster unless asked, and glidex refuses an identity
  token presented as a bearer token.
- **Service accounts stay directory records** (§7.4). Attaching one to a
  VM is a reference from the cluster's VM record to the directory's
  token; with T6 the service account must list the VM's cluster in its
  `clusters`, or attaching it is refused.
- **Admission (D9):** a cluster mints for a VM only while the VM's
  tenant is admitted there; a suspended tenant's VMs get no tokens.
- **Fleets (T7)** pin a directory's long-term key (D36). The token
  signing keys and the clusters' delegated keys are short-lived keys
  that long-term key endorses, so rotating them is routine and never a
  D36 key change (§6).
- **Hosted directories (D27):** the host can mint any hosted
  directory's workload tokens, as it can already read its records. An
  organization that won't accept that runs its own directory.
- **Cluster operators** can always act as the VMs they run (they run
  them). Tokens carry `glidex.cluster`, so a relying party that trusts
  only some clusters can say so, and with T6 a directory withdraws a
  cluster's delegated key.

## 4. Tokens

### 4.1 Issuer and keys

- `iss`: the directory's issuer URL. Discovery at
  `<issuer>/.well-known/openid-configuration` (issuer, `jwks_uri`,
  `id_token_signing_alg_values_supported: ["ES256"]`); JWKS at
  `<issuer>/jwks.json`.
- Keys: ES256, rotated every 30 days, the previous key published until
  every token it signed has expired; private keys sealed with the
  directory's data key (19-tenancy.md §13), like connector secrets.
- Before T6 there is one directory, `local`; its issuer URL is the
  control plane's public URL plus `/d/local`, so it doesn't change when
  T6 arrives. An install that has no public URL configured serves
  identity only to glidex itself (W6) until it has one.

### 4.2 Identity token

```json
{
  "iss": "https://glidex.example.org/d/local",
  "sub": "spiffe://local.glidex.example.org/tenant/acme/project/web/vm/6f1c…",
  "aud": "sts.amazonaws.com",
  "iat": 1792800000, "nbf": 1792800000, "exp": 1792800900,
  "jti": "…",
  "glidex": {
    "tenant": "acme", "project": "web",
    "vm": { "id": "6f1c…", "name": "web-1" },
    "cluster": "<cluster id>",
    "service_account": "<token id>"
  }
}
```

- Trust domain: the directory's (W13), `local.glidex.example.org` above.
- `glidex.service_account` only when one is attached. Owner references
  ([26-apps.md](26-apps.md)) add `glidex.owner` later. No node name, IP or MAC: they
  change with placement and say nothing a relying party should match on.
- Names in claims are slugs; a relying party should match on `sub` or
  ids, which never change.

### 4.3 Glidex access token

What W6 returns: a `gxt_` federated token (D48) with origin `vm`,
recording the VM id, the cluster and the token's `jti`, acting as the
service account. The metadata endpoint mints it in one step; it is the
exchange of §5 done for the guest.

### 4.4 Lifetimes

| | Default | Range | Served |
|---|---|---|---|
| Identity token | 15 min | 10 min to 1 h (`ttl`) | Cached per VM and audience; a new one after 80% of its lifetime |
| Glidex token | 15 min | up to 1 h, never past the service account's expiry | Cached per VM; a new one after 80% |
| Directory signing key | rotated every 30 days | | Published until every token it signed has expired |
| Cluster key certificate (T6, §6) | 48 h | | Renewed daily |

What others do, for comparison (checked October 2026):

| System | Token | Default lifetime | Refresh |
|---|---|---|---|
| Google Compute Engine metadata server | Service account access token, ID token | 1 h | Clients refetch near expiry |
| Kubernetes projected service account token | Audience-bound JWT | 1 h (`expirationSeconds`, at least 10 min) | kubelet rotates at 80% of the lifetime or after 24 h |
| AWS EC2 instance metadata | Role credentials | Hours | New credentials at least 5 min before the old expire |
| AWS STS `AssumeRoleWithWebIdentity` | Session | 1 h (15 min to the role's maximum, up to 12 h) | Assume again |
| SPIRE | JWT-SVID / X.509-SVID | 5 min / 1 h | Agent rotates at half the lifetime |
| Azure managed identity | Access token | 24 h, cached by the platform | Can't be forced; changes take up to 24 h |

## 5. Exchange

`POST /auth/exchange` (19-tenancy.md §9) accepts a VM's identity token as
`subject_token` with `federation=<tenant>/vm` (a built-in name, no
record): the token must be the directory's own, unexpired, with
`aud` = this cluster's id, for a VM that still exists, runs, and has a
service account attached; the answer is the token of §4.3. The metadata
endpoint makes this unnecessary inside glidex; it is there for a guest
that forwards its identity to a component off the VM (a CI runner VM
handing a token to a build container, say), and is what T6 clusters use
for VMs of another directory's tenants.

## 6. Delegated cluster keys (T6)

When directory and cluster are apart:

1. During the handshake (19-tenancy.md §12) and then daily, the cluster
   sends the directory a public key it generated; the directory signs a
   **cluster key certificate**: the key, the cluster id, the tenants the
   cluster may mint for (those admitted there and opted in), valid
   48 h.
2. The directory adds the key to its JWKS (with `kid` =
   `<cluster id>:<n>`) and removes it when it expires or the cluster
   loses trust.
3. The cluster signs workload tokens with it, `iss` still the
   directory's. A relying party fetching the JWKS sees one issuer.
4. A cluster cut off from its directory keeps minting until its
   certificate expires (48 h, longer than T6's default staleness), then
   stops.

## 7. API, policy and audit

- **VM field** `service_account` (create and update, `UpdateVm` mask
  `serviceAccount`); shown on the VM page and by `gxctl get`.
- **Cedar:** `action useServiceAccount in ["project.members"] appliesTo
  { principal: [User, Token], resource: [Project], context: ProjectCtx }`:
  on the service account's project (the `Token` entity carries no
  project), `context.project` the VM's. It is in the group of
  `manageServiceTokens`, so whoever may give a VM a service account could
  already make that service account's tokens (project owners; not
  editors). `base.service-account-same-tenant` forbids one of another
  tenant; a site policy can narrow it further.
- **Audit:** each glidex token minted for a VM (`issueVmToken`, actor
  `system:vm:<vm id>`, the service account, the cluster) and every call
  made with it (the service account's `Token` as principal, with
  `federated` naming the VM). Identity tokens are not audited one by
  one; a per-VM counter is (13-metering.md).
- **Metadata API** (both channels; all `GET`, header `Metadata-Flavor: Glidex`,
  no redirects, `Content-Type: application/json` except tokens):
  - `/v1/identity?audience=<aud>[&ttl=<secs>]`: the identity token, as
    `application/jwt`.
  - `/v1/glidex/token`: `{access_token, expires_in, token_type,
    endpoint}`, `endpoint` being the cluster's API URL.
  - `/v1/instance`: `{vm_id, name, project, tenant, cluster}`.
  - `/v1/` lists them. Rate limit: 10 requests a second per VM.
  - A request carrying `X-Forwarded-For` or `Forwarded` is refused
    (`403`), as is one from a VM that isn't running.

### 7.1 The network channel

- **Node NAT networks** (WI1b-1): the port's identity travels as a
  packet mark, then as an address only netd hands out.
  1. netd gives each VM port on a NAT bridge a **metadata index**
     (1–16383 per node, kept across re-attaches) and an OpenFlow rule on
     its bridge: `in_port=<port>,tcp,nw_dst=169.254.169.254,tp_dst=80 →
     set pkt_mark 0x6d000000|index, NORMAL`. Only that rule sets such a
     mark, and only for its port.
  2. `inet glidex` (netd's table): a `prerouting` NAT rule DNATs marked
     requests from NAT bridges to `169.254.169.254:8775`, where metad
     listens (the address is on `lo`); an `input` NAT rule SNATs them to
     the port's **peer address** `169.254.192.0/18 + index` (a map
     generated from the port records). The `input` filter accepts only
     marked connections to metad's port and drops everything else for it,
     host processes included. Behind ufw, `GLIDEX-INPUT` gets the same
     marked accept.
  3. metad, unprivileged, reads the peer address `accept` gives it and
     sends only that to the control plane; the control plane finds the
     running VM on its own node whose NIC status has that index
     (`NicStatus.metadata_index`, recorded from netd's `AttachResult`).
  - The guest's source address is never trusted: a guest on another port
    can spoof it but has no mark, and can't complete a handshake for an
    address that isn't its own.
  - Not used: `net.ipv4.tcp_fwmark_accept` (host-wide, it would change
    other services' sockets), a network namespace for metad (a mark
    doesn't cross namespaces), `100.64.0.0/10` (Tailscale's).
  - OVS keeps no OpenFlow rules across a restart: netd puts them back at
    start; a port that had none (attached before this) gets one when it
    is attached again.
- **Isolated and bridged node networks, DPDK bridges** (WI1b-3): no host
  address on the bridge, or a userspace datapath where the mark doesn't
  reach the host stack; to design.
- **OVN networks:** on each node, a local port per network with VMs
  there answers `169.254.169.254` (the OpenStack OVN metadata agent's
  design) and hands requests to metad. OVN port security binds each
  VM port's MAC and addresses, so on such a network the (network,
  source address) pair names one port; glidex's OVN ports get address
  port security for this (checked in WI1b-2).

### 7.2 The vsock channel

The guest connects to the host (CID 2) on vsock port 8775, usually
through `glidex-meta` (W15), and speaks the same HTTP/1.1 API as on the
network. The VM is known from the device the connection came through.

- **Cloud Hypervisor** (`--vsock cid=<cid>,socket=<VM dir>/vsock.sock`):
  Cloud Hypervisor's vsock is hybrid: a guest connection to port 8775
  becomes a connection to the Unix socket `<VM dir>/vsock.sock_8775`.
  The VM's shim listens there and relays each connection to metad's
  relay socket (`/run/glidex-metad/relay.sock`), after one line naming
  the VM (`vm <id>`). metad answers that socket only for the owner of
  the control plane's `metad.sock` (`SO_PEERCRED`), the user the VMs'
  shims run as. A guest connection to any other port finds no socket
  and is refused. A shim relays at most 16 connections at once.
- **QEMU** (`-device vhost-vsock-pci,guest-cid=<cid>`): metad listens on
  the host's vsock port 8775 and reads the caller's CID from `accept`.
  The control plane maps the CID to the running VM on its node that
  holds it.
- **CIDs.** Cloud Hypervisor's vsock never registers the guest's CID
  with the host kernel, so **every Cloud Hypervisor (and Pylon) VM has
  CID 3**, and a live migration or a fork's restore, which carry the
  VM's devices unchanged, keep it. Only **QEMU**'s `vhost-vsock` holds a
  CID on the host: each QEMU instance gets the lowest one, from 3, that
  no other recorded instance and no launch in progress holds, kept in
  its instance record (`vsock_cid`) and its launch file (for adoption),
  and free again when the instance ends. QEMU has neither live
  migration nor forks in glidex. Answers are kept by VM, never by CID
  (as by index on the network, §15), so a CID given to the next VM
  carries nothing of the last one's.
- **Asking.** metad sends the control plane `vm` (Cloud Hypervisor)
  or `cid` (QEMU) in place of `peer`; the control plane takes exactly
  one. The VM must be running or paused on this node with an instance,
  and a CID must name exactly one such VM. The rest is as on the
  network: answers kept by VM, or the leader's answer for a VM placed
  here (WI1b-2's first part). The rate limit is per VM (`vm`) or per
  CID, as per port on the network.
- **In the guest** (W15, W16): the seed writes `/usr/local/sbin/glidex-meta`
  and its unit `glidex-meta.service`, and enables it once, at the
  instance's first boot. The unit starts only when `glidex-meta --check`
  finds a vsock device (the guest's own CID from `/dev/vsock`); it then
  makes the dummy interface `glidex-meta0` with `169.254.169.254/32`
  (iproute2's `ip`), runs the relay, and deletes the interface when it
  stops, so a guest without the relay running keeps the network
  endpoint. It runs as root (the address and port 80) with only
  `CAP_NET_ADMIN` and `CAP_NET_BIND_SERVICE`, and relays at most 32
  connections at once. The host's installer builds the helper static
  for the host's architecture (the guest's) and puts it in
  `/usr/local/share/glidex/glidex-meta`, where the control plane reads it
  for each seed; on a host without it, seeds go without it.
- **Every VM gets the device**, as it gets an identity (W4). A VM
  without a service account still gets identity tokens and nothing
  more.
- **Live migration** (32-live-migration.md, Cloud Hypervisor only): the
  target has the same VM id, so the same socket path, in its own VM
  directory, and the same CID. **Forks** (33-agent-sandboxes.md D18):
  the restore directory's `config.json` gets the fork's own socket; a
  socket the mapping doesn't know refuses the fork.
- Not used: `vhost-device-vsock` (rust-vmm's vhost-user vsock) for
  QEMU, which would give QEMU Cloud Hypervisor's per-VM socket at the
  cost of one more process per VM; reconsidered if §9's note on host
  vsock listeners becomes a problem. virtio-serial, which has no
  connections, only one stream per channel.

## 8. Agents (WI3)

An agent is a workload, usually in a VM: it has the VM's identity and
the rights of the VM's service account. Acting **for a person** is
different, and uses delegation:

- The person approves, once, an agent (named by its VM or service
  account) to act for them with chosen roles and a lifetime.
- The agent exchanges (`POST /auth/exchange`, `subject_token` = the
  person's grant, `actor_token` = its identity token) for a token whose
  `sub` is the person and `act` the agent. Its rights are the
  intersection of the person's and the grant's; at most 1 h, renewable
  only while the grant lasts.
- Cedar's context gains `auth.actor` (the agent's principal) so site
  policies can treat delegated calls differently: refuse destructive
  actions, or require the person's step-up.
- The audit names both, person and agent, for every call.

W10 keeps the token and audit formats ready for this; the grants
(storage, UI, revocation) are milestone WI3's design.

## 9. Security considerations

- **Port identity.** On node networks metad learns the port a request
  came in on; on OVN networks address port security makes (network,
  source address) name one port (§7.1); over vsock the device names the
  VM (§7.2).
- **Host vsock listeners.** Under QEMU's `vhost-vsock` a guest can
  connect to every vsock listener on its host, not only metad's. glidex
  opens no other; the installer's preflight warns when the host has
  other vsock listeners. Cloud Hypervisor's guests reach only the
  sockets in their own VM directory. Neither lets a guest reach another
  guest. A spoofed source address reaches nothing it could use; a request
  from a port or device that belongs to no running VM gets `403`.
- **metad** holds no signing key and can only ask for the VMs running
  on its node (W11); netd remains the only process that changes the
  datapath.
- **Inside the guest** every process can fetch the VM's tokens, as on
  any cloud. A Kubernetes cluster on glidex must keep its pods from the
  endpoint (a network policy, or the cluster's own per-pod identity) or
  every pod acts as the node (the GKE metadata concealment problem).
  The Kubernetes app does this ([26-apps.md](26-apps.md) §9).
- **Request forgery.** Required header, no redirects, `Forwarded`
  refused, TTL 1 on replies: a guest web application that can be made
  to fetch a URL can't be made to fetch a token without also setting a
  header (AWS IMDSv1's weakness).
- **Exfiltrated tokens** are bound to an audience and expire within
  minutes; glidex tokens to one cluster.
- **Operators and hosted-directory hosts** can mint tokens for what they
  run or host (§3); the tokens say which cluster minted them.
- **Key compromise** of a cluster's delegated key reaches only its
  admitted tenants for at most 48 h; the directory removes it from the
  JWKS at once.

## 10. Testing

- Unit: claims, lifetimes, key rotation and JWKS contents; the endpoint's
  header, `Forwarded` and rate-limit rules; `useServiceAccount`.
- API: attach and detach a service account; tokens refused without one;
  revoking the service account ends minting; audit records.
- Functional: a VM on a node network and one on an OVN network fetch an
  identity token with `curl`, verify it against the JWKS, get a glidex
  token and list their own project; a request on another VM's port
  can't get the first VM's token.
- Functional over vsock (WI1c): on each hypervisor, a VM gets its
  instance and an identity token through `glidex-meta` with its NIC
  down, so with no network (the test reaches the guest over SSH before
  and after); and one on an OVN network on an agent node (reached through a jump VM,
  as no host reaches an OVN guest); a VM that
  started after another stopped and took its CID gets only its own
  tokens (`glidex-e2e`'s `metadata_vsock.rs`).
- Interop checks (spec/20-idp-checks.md style): AWS `AssumeRoleWithWebIdentity`
  and Vault's JWT auth accept an identity token; a Kubernetes API server
  (k3s in a glidex VM) authenticates a guest with it and its RBAC binds
  it by VM or by project (WI2-k8s, K1–K4 in §13); OpenBao in a glidex
  VM logs a guest in by its project's role and its policy reads only
  that project's secrets (WI2-vault, B1–B4 in §13).

## 11. Changes to other specs (on acceptance)

- **19-tenancy.md:** §9 gains the built-in `vm` origin and §5; §7 notes the
  shared signing keys; §20's SPIFFE item points here; T6's task list
  gains §6.
- **11-security.md:** `useServiceAccount`; the metadata endpoint in the
  threat model.
- **09-networking.md:** serving `169.254.169.254` on node networks and OVN
  networks.
- **03-data-model.md:** `Vm.service_account`; directory signing keys;
  federated token origin `vm`.

## 12. Settled questions

| Question | Answer |
|---|---|
| Where the endpoint is served | A per-node `glidex-metad` fed by netd (W11, §7.1). |
| vsock | A second channel beside the network one (W12, §7.2), milestone WI1c, built before the OVN datapath (W14), with the `glidex-meta` relay in the guest (W15). |

| How `glidex-meta` reaches a guest | On the generated seed, on by default (W16). |
| QEMU's access to `/dev/vhost-vsock` | Through the `kvm` group, as `/dev/kvm` (W17). |

## 13. Milestones

| # | Scope | Acceptance |
|---|---|---|
| **WI0** issuer *(done)* | Directory signing keys, rotation, discovery and JWKS (built as 19-tenancy.md T6 task 2, D52–D53); minting identity tokens in the control plane | Unit tests; an outside verifier (a JWT library) accepts a token against the published JWKS. |
| **WI1a** VMs' service accounts *(done)* | `service_account` on VMs; `useServiceAccount`; glidex tokens (W6); exchange (§5); audit; UI and gxctl | §10 API tests. |
| **WI1b-1** the endpoint on NAT networks *(done)* | `glidex-metad`, the control plane's `metad.sock`, netd's steering on node NAT networks (§7.1); installer; user guide | The e2e test from inside a guest (§15). |
| **WI1b-2** OVN networks and clusters | First part *(done)*: on a node that isn't the leader, metad's asks forwarded to the leader as that node. Second part, **after WI1c** (W14): the tc/eBPF datapath (§15) on OVN networks, for guests without `glidex-meta` | A guest without the helper on an OVN network, on an agent node. |
| **WI1b-3** isolated and bridged node networks | The eBPF datapath there too; DPDK ports are served by vsock only | With WI1b-2's second part. |
| **WI1c** vsock *(done, W14, W18)* | The tasks below | The functional tests over vsock (§10). |
| **WI2** outside | Docs and checks for AWS, Vault, Google and Kubernetes as relying parties; per-VM metering of tokens | The interop checks of §10. |
| **WI2-k8s** Kubernetes *(done, W19–W22)* | The generator, the docs and the check: the tasks below | K1–K4 (below) pass on the test cluster. |
| **WI2-vault** Vault and OpenBao *(done, W23–W26)* | The generator, the docs and the check: the tasks below | B1–B4 (below) pass on the test cluster. |
| **WI3** delegation | Agent grants, the actor exchange, `auth.actor` in Cedar, audit | Design review, then its own tests. |
| **WI4** T6 | Delegated cluster keys (§6) | Lands with T6: tokens minted on a cluster apart from its directory verify against the directory's JWKS; a withdrawn cluster key stops verifying. |

WI1c's tasks, one PR each:

1. **The device** *(done)*. CIDs (§7.2), `vsock_cid` in the instance
   record; the vsock device on Cloud Hypervisor, Pylon and QEMU; access
   to `/dev/vhost-vsock` (W17); a fork's socket.
2. **The host side** *(done)*. The shim's relay (Cloud Hypervisor) and
   metad's relay socket; metad's vsock listener (QEMU); `api::metad`
   looks a VM up by id or CID; the same rules as on the network.
3. **`glidex-meta`** *(done)*. The crate, static builds for both architectures,
   the guest unit; its delivery (W16); the installer and packaging.
4. **Checks and docs** *(done; the host check passed, §15)*. §10's vsock functional tests on both
   hypervisors, an OVN network on an agent node among them; the user
   guide's page on workload identity; 09-networking.md and
   11-security.md (§11).
5. **The release file** *(done)* (W18). The unit in its own file; a workflow
   that attaches the helper, the unit and their checksums to a
   published release; the user guide's procedure for a guest without it.
6. **The UI control** *(done)* (W18). `metadata_helper` on the create-VM form,
   and on the VM's page.

WI2-k8s's tasks, one PR each:

1. **The generator** (W21). The API route, its RPC, `gxctl directory
   kubernetes-auth`, and the UI's copy button. Tests: unit tests of the
   document (the issuer, the audience, the mappings' CEL, the rule with
   the trust domain; refused without an issuer URL or an audience), an
   API test (a plain signed-in user may read it; signed out is refused),
   a UI e2e of the button.
2. **The docs**. A section in the operator guide (workload federation's
   page, or a page of its own): the API server's flag and file (k3s's
   `--kube-apiserver-arg`), reaching the issuer from the API server and
   its CA, RBAC by VM or by project, the audience; and in the user
   guide's workload identity section, a guest calling `kubectl` with its
   token.
3. **The check** (W22). On the test cluster:
   - **K1**: the API server takes the configuration; `kubectl auth whoami`
     with the guest's token shows `glidex:spiffe://…` and the two groups.
   - **K2**: with a `RoleBinding` of the project's group, the guest lists
     pods in that namespace; without one, it is refused (`403`).
   - **K3**: a token with another audience, and an expired one, are
     refused (`401`).
   - **K4**: a VM of another project gets its own user and groups, which
     the binding doesn't cover (`403`).

WI2-vault's tasks, one PR each:

1. **The generator** (W25). The API route, its RPC, `gxctl directory
   vault-auth`, and the UI's **Vault** card. Tests: unit tests of the two
   bodies (the issuer as discovery URL and bound issuer, the CA when
   given, the audience, the JSON pointers, the mappings, the default role
   name; refused without an issuer URL, an audience, a tenant or a
   project), an API test (a plain signed-in user may read it; signed out
   is refused), a UI e2e of the card.
2. **The docs**. A section in the operator guide (beside *From a
   Kubernetes pod* in workload federation's page, or a page of its own):
   the mount and the role, reaching the issuer and its CA, a templated
   policy on the alias metadata (`{{identity.entity.aliases.<accessor>.metadata.project}}`),
   one VM by `bound_subject`, OpenBao and Vault alike; in the user guide's
   workload identity section, a guest logging in with its token and
   reading a secret.
3. **The check** (W26). On the test cluster:
   - **B1**: the mount takes the config by discovery; a project's VM logs
     in with a token for the role's audience; the Vault token's entity
     alias is the VM's `sub`, with metadata `tenant`, `project` and
     `vm_name`.
   - **B2**: with a policy templated on `project`, the guest reads a KV
     secret under its project's path, and is refused (`403`) under another
     project's.
   - **B3**: a token for another audience, and an expired one (past the
     role's leeway), are refused.
   - **B4**: a VM of another project can't log in with the first
     project's role (`bound_claims`).

## 14. References

- Google Compute Engine metadata server: instance identity tokens
  (`…/service-accounts/default/identity?audience=`), the
  `Metadata-Flavor` header.
- AWS EC2 IMDSv2: session tokens and hop limits against request forgery.
- Kubernetes service account token projection: audience- and
  time-bound tokens; the service account issuer's OIDC discovery.
- SPIFFE: SPIFFE IDs and JWT-SVIDs; SPIRE.
- RFC 8693 (OAuth 2.0 Token Exchange): `actor_token` and the `act`
  claim; RFC 7519 (JWT); OpenID Connect Discovery 1.0.
- IETF WIMSE working group (Workload Identity in Multi-System
  Environments).
- OpenStack Neutron/OVN metadata agent: serving `169.254.169.254` on
  OVN networks.
- Lifetimes (§4.4): [EC2 instance metadata credentials](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instance-metadata-security-credentials.html),
  [STS AssumeRoleWithWebIdentity](https://docs.aws.amazon.com/STS/latest/APIReference/API_AssumeRoleWithWebIdentity.html),
  [SPIRE server configuration](https://spiffe.io/docs/latest/deploying/spire_server/),
  Kubernetes `ServiceAccountTokenProjection` and kubelet token rotation,
  Google Compute Engine metadata server tokens, Azure managed identity
  token caching.

## 15. Implementation status

**WI0** is implemented. The directory's keys, discovery and JWKS came
with 19-tenancy.md T6 task 2 (D52, D53); on top of them:

| Spec | Code |
|---|---|
| Identity token claims, lifetimes, SPIFFE ID, trust domain names, audiences (§4.2, §4.4, W9, W13) | `directory/workload.rs` (`identity_claims`, `ttl`, `spiffe_id`, `valid_trust_domain`, `default_trust_domain`, `valid_audience`) |
| Minting for a VM (W4) | `api::issuer::vm_identity` (a running VM's tenant, project and directory; `409 not_running`), `api::issuer::sign_identity` (typed `JWT`, signed with the directory's keys through `api::issuer::sign`) |
| Trust domain per directory (W13) | `Directory.trust_domain`, fixed by `TenantStore::set_trust_domain` at the first identity token or at creation (`CreateDirectoryRequest.trust_domain`, gxctl `directory create --trust-domain`, the Hosting page); `HostedDirectory.trust_domain` shows it, or the default it would get |
| Never a bearer token (§3) | `api::op::access_principal` takes only `typ: at+jwt` |
| Tests | `directory::workload` unit tests; `connector_tests.rs`: `vm_identity_tokens_verify_against_the_directory_jwks` (verified with `jsonwebtoken` against the served discovery and JWKS), `a_directory_keeps_the_trust_domain_it_was_created_with` |

Nothing calls `sign_identity` for guests yet: the metadata endpoint is
WI1.

**WI1a** (the API half of WI1) is implemented; the metadata endpoint is
WI1b.

| Spec | Code |
|---|---|
| `service_account` on VMs (W5) | `VmConfig.service_account`; `service_account` in `CreateVmRequest`, `Vm` and `VmChange` (mask `service_account`, `null` removes it); not launch-relevant, so no `RestartRequired` |
| `useServiceAccount` (§7) | `policies/glidex.cedarschema`, `base.service-account-same-tenant` in `policies/base.cedar`; `service::vm::check_service_account` (a live `SERVICE_ACCOUNT` token, else `400`) on create and on a changed `service_account` |
| Glidex tokens for a VM (W6) | `api::issuer::vm_glidex_token`: a `FederatedToken` with `federation` `vm:<tenant id>` and `rule` `vm:<vm id>`, 15 min, never past the service account's expiry; `AuthService::federated_principal` checks only the service account for those (W8); audited `issueVmToken` as `system:vm:<id>` |
| Exchange (§5) | `directory::exchange::exchange_vm` for `federation=<tenant>/vm`: `api::issuer::verify_identity` (typed `JWT`, the directory's keys and issuer, `aud` this cluster), a running VM of that tenant, each token once (`replay_key` `jti:<jti>`); `vm` is refused as a federation id |
| UI and gxctl | the create form's *Service Account* picker and the VM page's `VmServiceAccount`; gxctl `service-account <vm>` |
| Tests | `connector_tests.rs`: `giving_a_vm_a_service_account_needs_use_service_account`, `a_vm_gets_glidex_tokens_for_its_service_account`, `the_vm_exchange_takes_only_a_running_vms_identity_token`; UI e2e `vm-identity.spec.ts`. An exchange that succeeds needs a running VM: WI1b's functional test |

**WI1b-1** (the endpoint on node NAT networks) is implemented; §7.1
describes the datapath.

| Spec | Code |
|---|---|
| Marks, peer addresses, the OpenFlow rule, the `inet glidex` rules (§7.1) | `glidex-ovs`: `metadata.rs` (`mark`, `peer_address`, `index_of`, `allocate`, `flow`, `add_flow`, `del_flow`, `ensure_address`, `nft_chains`, `input_rules`), `nat::nft_script`'s `metadata_ports`, `iptables_input_rules` |
| Indexes per VM port | `glidex-netd`: `VmPortRecord.metadata_index` and `AttachResult.metadata_index`; `attach` (kept across re-attaches), `remove_port` and `move_port` drop the rule; `reconcile_startup` puts the rules back |
| The control plane's side (W11) | `api::metad` on `metad.sock` (`metad_socket`, only `metad_user`): `/v1/instance`, `/v1/identity`, `/v1/glidex/token`, for the running VM on this node with that index (`NicStatus.metadata_index`); answers kept until 80% of their life, by VM (`reuse`, `remember`); `503 not_leader` where writes don't go (WI1b-2 forwards) |
| `glidex-metad` | the crate: `Metadata-Flavor: Glidex`, `Forwarded`/`X-Forwarded-For` refused, peer addresses only, 10 requests a second per port, IP TTL 1, `application/jwt` identity tokens; `packaging/glidex-metad.service` (its own user, no capabilities) |
| Installer | the `glidex-metad` user and group, binary and unit, with networking and services; uninstall removes them |
| Tests | `glidex-ovs` (`metadata`, the ruleset goldens, checked with `nft -c`), `netd_tests.rs::nat_ports_get_a_metadata_index_and_rule`, `glidex-metad`'s own, `connector_tests.rs::metad_socket_answers_metad_alone_and_only_for_vm_ports`; `glidex-e2e`'s `metadata.rs` from inside a guest, the successful exchange included |

Known limits of WI1b-1:
- **A NAT guest reaches the host's API only where allowed**: netd's
  `input` chain drops everything from NAT bridges to the host but DHCP,
  DNS, ping and the metadata endpoint. A network's `host_api`
  (`SetNetworkHostApi`, `setNetworkHostApi` in `host.network`: host
  network administrators, never a project's own) or a host's
  `nat_host_api` opens the API's `listen` ports from that bridge (on
  every host address, `inet glidex` and `GLIDEX-INPUT`); the network
  controller keeps netd's `NatState.host_api_ports` as they should be.
- In a cluster, nodes that can't write (followers, agents) forward to the
  leader since WI1b-2's first part, below.
- The control plane keeps each answer until 80% of its lifetime (§4.4),
  keyed by the VM, its service account and the question, never by the
  peer address: netd hands a freed index to the next VM, and an answer
  kept by address would reach it (the e2e test checks this). A changed
  service account gets a fresh token at once (W5).

**WI1b-2, first part: answers from the leader.** A node that can't write
(a follower server or an agent) finds the VM behind the peer address in
its own cache (an agent's holds only its VMs, so only the id) and asks
the leader as itself: `POST /cluster/v1/metadata` on :8842 with its node
certificate, `{vm_id, kind, audience, ttl}`. The leader answers only
about a running VM **placed on the asking node** (spec/14-clustering.md
§12.3), signs and records as it would for itself (D53), and keeps its
answers by VM as before.

| Spec | Code |
|---|---|
| Asking | `api::metad::answer` (local when `can_write`, else `ask_leader` through `NodeLink::post_leader` or `Cluster::post_leader`), `Question`, `Kind` |
| Answering | `cluster::server::metadata` (`caller`, leader only), `api::metad::leader_answer` (`not_placed_here` unless the VM's placement is the node's); `Cluster::app`, set by `VmManager::set_api_app` |
| Agents | `main.rs`: an agent serves `metad.sock` too |
| Tests | `cluster_tests.rs::an_agents_metadata_tokens_come_from_the_leader` (an agent's identity token signed by the leader; a VM of another node refused) |

**WI1b-2, second part: OVN and isolated networks (design, prototyped).**
Their guests' requests never reach the host stack (OVN switches them in
its pipeline; isolated bridges have no host address), so netd's rules
can't catch them. Two designs:

- **tc/eBPF at the VM's port** (prototyped,
  `scripts/dev/spikes/metadata-ebpf/`). A tc ingress program on every
  VM's tap sees its packets before OVS or OVN. For `169.254.169.254:80`
  it rewrites the source to the port's peer address and the port to
  metad's, remembers the VM's address and MAC in a map, and redirects
  the packet into the host stack through a dummy device; a tc egress
  program on that device rewrites replies back and redirects them out of
  the right tap. The spike, on a bridge with no host address or route,
  identified two VMs by their ports, kept a VM spoofing the other's
  address as itself, and dropped a port without an index. One mechanism
  for node NAT, OVN, isolated and bridged networks (any kernel-datapath
  tap), unaffected by OVS restarts, identity from the tap. Costs: BPF
  code in netd (aya or libbpf), a recent kernel, harder debugging; no
  help for vhost-user/DPDK ports (WI1c's vsock). Guests still need a
  route to `169.254.169.254` (a gateway, or an on-link route and an ARP
  answer for it, which the program would give).
- **OVN localports** (OpenStack's design): a namespace with a proxy per
  OVN network on each node, identity from (network, source address)
  under port security. More processes and namespaces, and isolated node
  networks would still need something else.

Recommendation: tc/eBPF, replacing the OpenFlow mark on node NAT
networks too, once it handles ARP for `169.254.169.254` and the
DPDK-port exclusion. It comes after WI1c (W14): with `glidex-meta`,
vsock already serves OVN guests, and eBPF is for guests without it.

**WI1c** (vsock): tasks 1 to 6 implemented, and its host check passed (below); designed in §7.2 and W14–W18.

| Spec | Code |
|---|---|
| The device and CIDs (§7.2) | `crate::vsock` (`HYBRID_GUEST_CID`, `METADATA_PORT`, `allocate`, `assign`: a launch's CID is held until its instance record holds it or its VM is gone); `VmConfig.vsock` (`VsockBinding`, never persisted), filled by `VmManager::vsock_binding` at launch; `--vsock cid=3,socket=<VM dir>/vsock.sock` (`cloud_hypervisor::args`, so Pylon too) and `-device vhost-vsock-pci,guest-cid=<cid>` (`qemu.rs`); `InstanceRef.vsock_cid` and `LaunchFile.vsock_cid` (QEMU's only), read back by `adopted_ref`; `LaunchFile.vsock_socket`, which the shim clears before and after the hypervisor |
| Access (W17) | `DeviceAllow=/dev/vhost-vsock rw` in `glidex-vm@.service`; `devaccess::vm_can_open` decides whether a QEMU VM gets the device |
| Forks | `ForkMapping.vsock`, rewritten in `fork_dir::rewrite` |
| Tests | `vsock::tests`, `the_vsock_device_is_on_the_command_line` (Cloud Hypervisor), `the_vsock_device_has_the_instances_cid` (QEMU), `cloud_hypervisor_parses_the_full_command_line` (with the device), `the_vsock_socket_is_the_forks` |

**Task 2**, the host's side:

| Spec | Code |
|---|---|
| The shim's relay | `glidex-vm-shim`'s `vsock_relay` (`spawn`, `port_socket`): `<VM dir>/vsock.sock_8775`, `0600`, the `vm <id>` line, 16 connections at once; `LaunchFile.vsock_relay` (`crate::vsock::relay`), on a launch with Cloud Hypervisor's socket and on a migration's target |
| metad | `Caller` (`Port`, `Vm`, `Cid`) in `glidex_metad::handle`, sent as `peer`, `vm` or `cid`; the relay socket (`RELAY_SOCKET`, `relayed_vm`; answered only for `metad.sock`'s owner, by `SO_PEERCRED`); the vsock listener (`glidex_metad::vsock`, any CID, port 8775, over `socket2` and tokio's `AsyncFd`); rate limits per caller; `--relay`, `--vsock-port` (0: none); the unit's `RuntimeDirectory=glidex-metad` and `AF_VSOCK` |
| The control plane | `api::metad::Ask` takes one of `peer`, `vm`, `cid`; `vm_id_of`, `vsock_owner` (a running or paused VM with an instance; two claims answer for neither) |
| Tests | `vsock_relay::tests` (a guest's bytes after the VM's line, the answer back); `glidex_metad::vsock::tests` (over the kernel's loopback vsock: the caller's CID and bytes both ways; skipped where the kernel has none); `glidex_metad` `relayed_vm` and `Caller` routing; `api::metad::tests::a_vsock_caller_is_one_live_instance`; `connector_tests.rs::metad_socket_answers_metad_alone_and_only_for_vm_ports` (unknown `vm`, `cid`; two callers or none refused) |

**Task 3**, `glidex-meta`:

| Spec | Code |
|---|---|
| The helper (W15) | `crates/glidex-meta` (std and libc only): `--check` (`IOCTL_VM_SOCKETS_GET_LOCAL_CID` on `/dev/vsock`), the relay from `169.254.169.254:80` to CID 2 port 8775, 32 connections at once; `[profile.release.package.glidex-meta]` (`opt-level = "s"`, stripped): about 0.5 MB static on each architecture |
| The guest unit | `cloud_init::METADATA_HELPER_UNIT`: `ExecCondition=glidex-meta --check`, `glidex-meta0` made before and deleted after, the capabilities above |
| Delivery (W16) | `SeedConfig.metadata_helper`, written with the Pylon agent's `write_files`/`runcmd`; `VmManager` reads `vsock::GUEST_HELPER` for each seed unless `VmConfig.metadata_helper` is `Some(false)`; `metadata_helper` on `CreateVmRequest` and `Vm`; `gxctl vm create --no-metadata-helper` |
| Installer and packaging | `glidex-install` builds it for `<arch>-unknown-linux-musl` with `rust-lld` and installs it `0644` in `/usr/local/share/glidex/glidex-meta`, with metad only; a failed build is a note, not a failed install. CI's `guest-helper` job builds both architectures, checks they are static and under 1 MiB, and keeps them and their `SHA256SUMS` as the run's artifact |
| Tests | `glidex-meta`'s own (over the kernel's loopback vsock: bytes both ways; skipped where the kernel has none); `user_data_installs_the_metadata_helper_beside_the_agent`; `seed_image_holds_the_pylon_guest_agent` (both in one seed image); `the_guest_helper_is_built_static_for_the_hosts_arch`; gxctl's `create_flags` |

**Task 4**, checks and docs:

| Spec | Code |
|---|---|
| The functional test (§10) | `glidex-e2e/tests/metadata_vsock.rs` (ignored): the helper active, `169.254.169.254/32` on `glidex-meta0` and routed locally, the guest's CID (3 under Cloud Hypervisor); `/v1/instance` and an identity token with the guest's NIC down; a second VM after the first is deleted gets its own identity and, under QEMU, the freed CID. `GLIDEX_E2E_HYPERVISOR`, `GLIDEX_E2E_FIRMWARE`, `GLIDEX_E2E_NODE` and `GLIDEX_E2E_NETWORK` pick the hypervisor, the node and the network; with `GLIDEX_E2E_VIA` (a network this host reaches) it makes a jump VM on both networks and reaches the VMs through it (`Ssh.jump` in `glidex-e2e`), since no host reaches a guest on an OVN network |
| A move to a node without the relay (#928) | The instance records whether the guest has a vsock device (`InstanceRef.vsock`; false from a release before vsock). The migration check refuses such a VM a target below `vsock::RELAY_FEATURE_LEVEL` (7, v0.0.10), whose control plane starts no relay for a received VM: the guest would run there with no metadata. Tested by `migration::tests::a_vsock_guest_is_refused_a_node_without_the_relay`; not on hosts (no node runs v0.0.9 now) |
| A deleted VM's CID given again | The host check found a QEMU launch's CID held in `VmManager.vsock_cids` until the control plane restarted, so a new VM never got a deleted one's; `vsock::assign` now forgets it. Tested by `vsock::tests::a_deleted_vms_cid_is_given_again` |
| Docs | The user guide's workload identity section (vms.md: the two channels, `metadata_helper`); the operator guide's `glidex-metad` row; organization.md; 11-security.md §3 (how the endpoint knows the VM); 09-networking.md §9 (metadata per network kind) |

### Host check (WI1c task 4)

2026-12-19, 21:19–22:48 +07, glidex `9102dd0e` (main at #912) on the
three-server test cluster with one agent, run from one of the servers
with `metadata_vsock.rs` at #913's head (the test, not the control plane,
changed since). Each run made its own credential, service account and
VMs (`ubuntu-26.04`, project `default`) and deleted them. The full logs
are in glidex-apex.

| # | Run | Result |
|---|---|---|
| V1 | Cloud Hypervisor, on a node NAT network of the server | **Pass:** helper active, `169.254.169.254/32` on `glidex-meta0` and routed locally, CID 3; `/v1/instance` and an identity token for the VM and its service account with the NIC down; a second VM after the first was deleted got only its own identity, CID 3. (A first attempt didn't start: the cluster has no network named `default`, the test's default then.) |
| V2 | QEMU (OVMF), same network | **Pass but for CID reuse:** CID 3, the instance and identity with the NIC down; the second VM got its own identity (checked in a rerun, after the test was changed to check the identity before the CID), but CID 4 (and 6 after 5 in the rerun), not the freed one: fixed in #913 (`vsock::assign`). |
| V4 | QEMU again (V2), 2026-12-20 09:40 +07, glidex `c3ed725b` (main at #913, with the fix) on all four nodes | **Pass:** CID 3 both times; each VM got only its own instance and identity with the NIC down. |
| V3 | Cloud Hypervisor on the agent node, on an OVN network, reached through a jump VM on the server | **Pass:** as V1, the guest on the agent node, CID 3 both times. (A first attempt without the jump VM timed out on SSH: no host reaches an OVN guest.) |
| V5 | aarch64: Cloud Hypervisor on an aarch64 host of the other test cluster, 2026-12-20, glidex `c3ed725b`, on a throwaway node NAT network, `ubuntu-24.04` (arm64) | **Pass** (70 s): helper active with `169.254.169.254/32`, CID 3; the instance and an identity token with the NIC down; a second VM got only its own identity, CID 3. QEMU on aarch64: not supported. glidex drives only `qemu-system-x86_64` (`HypervisorType::Qemu`, `hypervisor/qemu.rs`), and the installer installs QEMU on x86_64 only; checking it needs QEMU on aarch64 first (`qemu-system-aarch64`, machine `virt`, AAVMF). |

**Task 5**, the release file (W18):

| Spec | Code |
|---|---|
| One unit | `crates/glidex-meta/glidex-meta.service`, which `cloud_init::METADATA_HELPER_UNIT` embeds (`include_str!`) |
| The build | `scripts/build-guest-helper.sh`: both architectures, static and under 1 MiB, with the unit and `SHA256SUMS`; run by CI's `guest-helper` job and by `release.yml` |
| The release files | `.github/workflows/release.yml`: on a published release (or by hand with a tag), builds from the tag and attaches `glidex-meta-x86_64`, `glidex-meta-aarch64`, `glidex-meta.service` and `SHA256SUMS` (`gh release upload --clobber`); the only workflow with `contents: write` |
| By hand | The user guide's procedure (vms.md, "Workload identity"): download, check, install, enable; a stop and a start first for a VM that has run since before its host had vsock |
| Tests | `user_data_installs_the_metadata_helper_beside_the_agent` (the seed's unit, now from the file); the script run locally; the workflow runs at the next release (not run yet) |

**Task 6**, the UI control (W18):

| Spec | Code |
|---|---|
| The create form | `CreateVmForm`: **Metadata helper**, ticked, shown where glidex generates the seed; unticked sends `metadata_helper: false`, ticked leaves it out (the server's default) |
| The VM's page | `VmDetail`: *Metadata Helper*, on the seed or left out |
| Tests | UI e2e `vm-identity.spec.ts`: `the create form leaves the metadata helper on unless unticked`, `the VM page says whether the seed has the metadata helper` |

**WI2-k8s task 1**, the generator (W21):

| Spec | Code |
|---|---|
| The entry | `directory::workload::kubernetes_authentication`: the `jwt` entry (issuer URL, the one audience, `certificateAuthority` when given), the claim rule on the trust domain, the W20 mappings as CEL (user `'glidex:' + claims.sub`, the two groups, `uid` the `sub`), every scalar a JSON-quoted YAML string; an example `RoleBinding` of `glidex:project:<t>/<p>` to `view` |
| The API | `SigningKeyService.GetKubernetesAuthentication`, `GET /directory/kubernetes-authentication` (`audience`, `certificate_authority`, `tenant` and `project`); action `readKubernetesAuthentication`, in `shared`, permitted to anyone by `base.read-kubernetes-authentication`; `409 no_issuer` without an issuer URL |
| gxctl | `directory kubernetes-auth --audience AUD [--ca-file PEM] [--tenant --project] [--with-binding]`, YAML on stdout |
| UI | The directory's Overview tab: a **Kubernetes** card (audience, an optional `tenant/project`), the configuration and binding shown, **Copy** |
| Tests | `the_kubernetes_entry_maps_a_vm_to_its_user_and_groups` (the entry, the CA's indentation, placeholders, refusals, a quoted audience); `a_directory_publishes_its_issuer_and_keys` (REST and RPC as a plain user, `400`s, `401` signed out); UI e2e `directory-kubernetes` |


**WI2-k8s task 2**, the docs:

| Spec | Docs |
|---|---|
| Operator guide | `docs/public/src/operator-guide/kubernetes.md`, *VMs in Kubernetes*: the mapping, what the API server needs (v1 from Kubernetes 1.34; the issuer reachable over HTTPS, its CA; the audience), the generated file, `--authentication-config` (k3s's `kube-apiserver-arg`, kubeadm), RBAC by project group or by VM, keeping it safe |
| User guide | `vms.md` *Calling Kubernetes*: a guest asks for a token with the cluster's audience and calls `kubectl --token` |
| Checked | What the pages say of the API server: by the check K1–K4 (task 3, below) |

**WI2-k8s task 3**, the check (W22):

| Spec | Code, tests and result |
|---|---|
| The check | `crates/glidex-e2e/tests/kubernetes_auth.rs` (ignored): a VM running k3s given the directory's configuration with `kube-apiserver-arg`; a guest of the test's project and one of a project made for the test, on the same network by a share; `kubectl` reads each identity token through a kubeconfig's `tokenFile`. A glidex without the generator's route takes the configuration from a file (`GLIDEX_E2E_K8S_AUTH_FILE`). |
| Run | 2026-12-22, on the three-server test cluster, the VMs on a server's node NAT network: glidex `c3ed725` installed, which predates the generator's route, so the configuration came from main's (`0a6c76d6`) `kubernetes_authentication` with a fixed audience; k3s v1.37.4+k3s1 from its stable channel. **Pass**, 709 s. |
| K1 | **Pass**: `kubectl auth whoami` shows `glidex:spiffe://<trust domain>/tenant/<t>/project/<p>/vm/<id>` in `glidex:tenant:<t>` and `glidex:project:<t>/<p>` (and `system:authenticated`). |
| K2 | **Pass**: `Forbidden` without a binding; with the project's group bound to `view` in the namespace, the guest lists its pods. |
| K3 | **Pass**: a token for another audience, and a 10-minute token 30 s past its `exp`, are `Unauthorized`; a fresh token still works. |
| K4 | **Pass**: the other project's VM is its own user, in its own project group, and `Forbidden` in the namespace. |
| The route, run | 2026-12-23, on the other test cluster (aarch64), glidex v0.0.10-rc1 (`05161f07`) on its leader and in gxctl, over HTTPS as a signed-in user: `gxctl directory kubernetes-auth --audience x` exits 0 with a v1 `AuthenticationConfiguration` of one `jwt` entry (the directory's issuer, `audiences: ["x"]`, the rule on its trust domain, the W20 mappings); with `--tenant --project --with-binding` it adds the project group's `RoleBinding` to `view`. **Pass.** |
| Not yet | The route's output given to a real API server (K1–K4 used main's function, the same code, offline); the UI's **Kubernetes** card on a real cluster (its UI e2e covers it). |

**WI2-vault task 1**, the generator (W25):

| Spec | Code |
|---|---|
| The bodies | `directory::workload::vault_authentication` (`VaultRole`): the config (`oidc_discovery_url` and `bound_issuer` the issuer, `oidc_discovery_ca_pem` when given, ending in a newline); the role (`role_type` `jwt`, `user_claim` `sub`, `bound_audiences`, `bound_claims` on `/glidex/tenant` and `/glidex/project`, `claim_mappings` to `tenant`, `project`, `vm_name`, `token_policies` (default the role's name), `token_ttl` 900); role and policy names of letters, digits, `-`, `_`, `.` |
| The API | `SigningKeyService.GetVaultAuthentication`, `GET /directory/vault-authentication` (`audience`, `certificate_authority`, `tenant`, `project`, `role`, `policies`); action `readVaultAuthentication`, in `shared`, permitted to anyone by `base.read-vault-authentication`; `409 no_issuer` without an issuer URL (`service::signing_keys::issuer_facts`, shared with W21's route) |
| gxctl | `directory vault-auth --audience --tenant --project [--ca-file] [--role] [--policy] [--mount] [--cli bao\|vault]`: a comment with `auth enable`, then `write auth/<mount>/config -` and `write auth/<mount>/role/<role> -`, each body in a quoted heredoc |
| UI | The directory's Overview tab: a **Vault and OpenBao** card (audience, `tenant/project`), the same commands for the `jwt` mount, **Copy** |
| Tests | `the_vault_role_admits_one_projects_vms` (the bodies, names, policies, the CA, refusals); `vault_auth_prints_two_writes_with_their_bodies` (gxctl); `a_directory_publishes_its_issuer_and_keys` (REST and RPC as a plain user, `400` without a project, `401` signed out); UI e2e `directory-vault` |
| Accepted by OpenBao | By the check B1–B4 (task 3) |

**WI2-vault task 2**, the docs:

| Spec | Docs |
|---|---|
| Operator guide | `docs/public/src/operator-guide/vault.md`, *VMs in Vault and OpenBao*: the mapping, what it is for, what Vault needs (the issuer over HTTPS, its CA, the audience), the generated commands, one VM by `bound_subject`, a policy per project and a templated one on the alias metadata, limits, keeping it safe |
| User guide | `vms.md` *Reading secrets from Vault*: a guest logs in with its token on standard input and reads a KV secret; `concepts.md` points to the page |
| Checked | By the check B1–B4 (task 3): the generated commands' bodies, the login with `jwt=-`, the templated policy on the alias metadata, `bao kv get` from the guest |

**WI2-vault task 3**, the check (W26):

| Spec | Code, tests and result |
|---|---|
| The check | `crates/glidex-e2e/tests/vault_auth.rs` (ignored): a VM running an OpenBao dev server (its root token in a root-only file and an environment file, its banner discarded), given the mount's config and the project's role from W25's route, with a policy templated on the alias metadata; a guest of the test's project and one of a project made for the test, on the same network by a share; each logs in with `bao write auth/jwt/login jwt=-`, the token on standard input, and keeps the Vault token in a file. A glidex without the route takes the bodies from files (`GLIDEX_E2E_VAULT_CONFIG`, `GLIDEX_E2E_VAULT_ROLE`). |
| Run | 2026-12-31, on the three-server test cluster, the VMs on a server's node NAT network: glidex v0.0.10-rc1 installed, which predates W25's route, so the bodies came from this branch's `vault_authentication` (the policy `glidex-project`); OpenBao 2.7.4 from its release. **Pass**, 1070 s. The dev server had no `secret/` mount; the test made one. |
| B1 | **Pass**: the login's Vault token has `glidex-project`; its entity's alias on the mount is the VM's `sub`, with metadata `tenant`, `project` and `vm_name` (and the login's `role`). |
| B2 | **Pass**: the guest reads `secret/<tenant>/<project>/db`; under another project's path, `permission denied`. |
| B3 | **Pass**: another audience, `invalid audience (aud) claim`; a 10-minute token 240 s past its `exp`, `token is expired`; a fresh token still logs in. |
| B4 | **Pass**: the other project's VM, `claim "/glidex/project" does not match any associated bound claim values`. |
| Not yet | W25's route on a real cluster (its API test covers it; the cluster runs it at its next rollout). |

