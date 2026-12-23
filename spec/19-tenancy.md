# Tenants, directories and operators (design)

Status: **design**; T0–T5 are implemented on one directory and one
cluster (§23). Builds on
[11-security.md](11-security.md) §5–§7 (authentication, projects and teams,
Cedar) and [14-clustering.md](14-clustering.md) §12 (cluster authorization).
It lifts the "federation and SCIM provisioning" item of
[11-security.md §12](11-security.md#12-out-of-scope).

This document separates the organizations that **use** glidex from the
organizations that **operate** it, and lets each keep its own identity.

- A **tenant** is an organization's account. A **user tenant** owns
  logical resources: projects, and the VMs, disks and networks those
  projects allocate from one or more clusters. An **operator tenant**
  owns physical resources: clusters, their nodes, OVN, host networks,
  devices, images and site policies. One tenant may be both.
- A **directory** is where a tenant's people and logical records live:
  users, teams, connectors to the organization's own IdP (Entra,
  Google, GitHub, JumpCloud, LDAP, OIDC, PAM), and the tenants it holds,
  with their projects, role links and tokens. Every tenant is in exactly
  one directory; users log in at their directory, against their own
  IdP. Tenants that want single sign-on between them share a directory.
- A **cluster** is run by one operator tenant. It **trusts** the
  directories of the tenants it admits (and its operator's), each
  through an explicit handshake, and accepts their users' credentials
  addressed to it. There is no global registry: trust is pairwise,
  between one directory and one cluster.
- A **fleet** brokers that trust at scale. A fleet operator keeps a
  **registry** of directories, tenants and clusters; organizations
  register their own directories and tenants (self-service), operators
  register their clusters. A cluster in a fleet can admit tenants by
  policy, e.g. "any user tenant registered in this fleet", instead of
  one offer per tenant. A cluster belongs to at most one fleet and can
  move to another. A fleet has its **own directory**: fleet admins and
  the fleet's users (the tenant admins and cluster operators who
  register things) log in there, each organization with an **account**
  that owns its registrations (and, later, its consolidated billing).
  It holds none of the registered tenants' users or projects.
- A directory runs on a glidex control plane, the organization's own
  (it need run no VMs) or one an operator **hosts** for it, kept apart
  from every other directory on that host; operators can offer this
  as a service. A standalone host is a
  cluster that hosts one directory, whose `admin` tenant operates it;
  that is what an upgraded host looks like (§16).

```
 directory "acme"  (acme's Entra)          directory "uni"  (uni's LDAP + GitHub)
   tenant acme (user)                         tenant uni-ops (operator)
   users, teams, projects: web, data          tenant cs-lab (user)  ← SSO with uni-ops
        │ trusts / feed                         tenant bio-lab (user)
        │                    ┌──────────────────┘ │ trusts / feed
 ┌──────┴───────────────┐    │     ┌──────────────┴─────────┐
 │ cluster north        │◄───┘     │ cluster south          │
 │ operator: uni-ops    │          │ operator: dc-co (its   │
 │ admits acme, cs-lab  │          │   own directory "dcco")│
 └──────────────────────┘          │ admits acme            │
   acme/web: VMs in north + south  └────────────────────────┘
```

## 1. Starting point (17946fc)

| Area | Today | Problem |
|---|---|---|
| Hierarchy | `Project in Cluster`; teams and users are global (`11-security.md` §6.1). | No boundary between organizations: whoever holds `system.identity` or `system.projects` manages everyone, and nobody else can manage users at all. |
| Operators | One set of host roles; the operator and the people managing users are the same. | Hardware owned by one organization can't be offered to users of others. |
| Login sources | One PAM config and **one** OIDC issuer in `control-plane.json`. | A second organization can't bring its IdP; changing it needs a root-edited file and a restart. |
| Login scope | Users, sessions and tokens are per cluster. | A user of two clusters is two users with two logins. |
| Provisioning | JIT at login; team sync from the `groups` claim at login. | A user removed from the IdP keeps their session and **personal tokens (up to 365 days)**. |
| Names | Project, disk and network names are unique cluster-wide. | A name collision tells one tenant that another's object exists. |
| Machine identity | Service-account tokens are long-lived bearer secrets. | CI stores `gxt_` secrets instead of using the OIDC/STS identity it has. |
| Secrets | The only IdP secret is the systemd credential `oidc-client-secret`. | Connectors created through the API need secrets stored by the control plane. |

## 2. Decisions

| # | Topic | Decision | Why |
|---|---|---|---|
| D1 | Tenant boundary | Every project, VM, disk, network, router, guest credential, service account and federation belongs to **exactly one** tenant. Projects never span tenants. | The tenant is the organizational boundary for resources; Cedar checks it on every request. |
| D2 | Directories | Each tenant is in **exactly one directory**; a directory holds one or more tenants. A directory holds its users, identities, teams, connectors, and its tenants' projects, guest credentials, tenant and project role links, API tokens and federations. | Organizations keep their own identity and their own logical records; nothing about one organization is stored in another's directory. |
| D3 | Users and SSO | A user belongs to one directory and can be a member of any of that directory's tenants (by role links or team membership). Two tenants share logins exactly when they share a directory. A user is never a member of a tenant of another directory. | Single sign-on is a choice the organizations make by sharing a directory, not something glidex arranges across organizations. |
| D4 | User and operator tenants | A **user tenant** has projects; an **operator tenant** (`operator: true`) operates clusters. A tenant may be both. Only members of a cluster's operator tenant pass the **host-scoped** actions there (every `host.*`, `image.manage`, the cluster's `policy.*`, `quota.exceed`, `node.drain`, `host.cluster*`, admissions), enforced by a `forbid` in `base.cedar`. | Physical resources stay under their owner's control; a role link given to anyone else by mistake hands out nothing. |
| D5 | Where records live | **Directory:** users, identities, teams, connectors, tenants, projects, guest credentials, links on a `Tenant` or `Project`, API tokens, federations. **Cluster:** nodes, host networks, devices, images, site policies, admissions, trusted directories, links on the `Cluster` or a `Host`, and the VMs, disks, networks and routers that run there. | Logical records follow the organization; physical ones and what runs on them follow the hardware. |
| D6 | Projects span clusters | A project allocates VMs, disks, networks and routers in any cluster that admits its tenant (D9). Each of those is in one cluster and one project. Project role links apply in every cluster. | A service can run in several datacenters, on several operators' hardware, under one set of roles. L2 networks, disks and placement still stop at a cluster. |
| D7 | Directory owner | Each directory has an **owner tenant** (`owns_directory`). Its members, through directory roles, create the directory's tenants, assign domains and manage its connectors and users. They have no rights on any cluster beyond what its operator gives them. | The organization that runs its identity manages it; that confers nothing on hardware. |
| D8 | Pairwise trust | A cluster trusts a directory only after a **handshake** (§12): the operator offers admission to a tenant with a one-time token; the tenant's admin redeems it at its directory, which pins the cluster and registers it as an OIDC client; the cluster pins the directory. No fleet, no shared registry. | Independent organizations each decide whom they trust; adding a cluster or a directory touches only the pairs involved. |
| D9 | Admission, both sides | A tenant's projects can use a cluster only when the cluster's operator **admits** the tenant (with a cap, D18) and the tenant **opts in** to the cluster (the redeemed handshake). The cluster's site policies can refuse more (`useCluster`). The operator's side is an offer (§12.1) or, in a fleet, an admission policy (D34). | The operator decides whom it serves; the tenant decides which operators see its users and projects. |
| D10 | Per-cluster site policies | Each cluster keeps its own site policies (11-security.md §7.6), written by its operator. A directory has its own, for directory actions, written by its owner. | Each operator sets its own rules: accepted tenants, console network ranges, device passthrough. |
| D11 | Login at the user's directory | Users log in at their directory, which is an OIDC provider. A cluster accepts directory-issued tokens **addressed to it** (`aud`) from directories it trusts, and checks them against its replica (§7). Cluster-local credentials remain for the operator's host accounts and break-glass. | People authenticate against their own organization's IdP; no cluster holds a tenant's IdP secrets or a credential valid elsewhere. |
| D12 | Feeds, not shared stores | A cluster keeps a read-only replica of what each trusted directory sends it: the records of the tenants admitted on both sides. There is no Raft across clusters or directories and no write forwarding: directory writes are made at the directory with the caller's own credential. | Organizations and datacenters fail and partition independently; a cluster, compromised or not, can't write a directory on anyone's behalf. |
| D13 | Partitions | A cluster cut off from a directory keeps running workloads and serving credentials it can verify; new logins need the directory. Past `max_staleness` for that directory (the operator's setting, default 1 h) the cluster stops accepting its credentials, because a revocation may be missing; cluster-local credentials keep working. | Workloads must not depend on a WAN link; "removed from the IdP" must not stay ineffective indefinitely. Each operator chooses the balance. |
| D14 | Tenant administration | Role `tenant-admin` on a `Tenant`: projects and their per-cluster quotas, members, teams used by the tenant, links, opt-ins, federations. Role `tenant-auditor`: read everything in the tenant, its audit and usage. | Organizations run themselves without asking an operator or the directory owner. |
| D15 | Crossing the boundary | Members of the directory owner may be linked to tenant or project roles of that directory's tenants (delegation). Members of a cluster's operator reach the resources **running on that cluster**, of every tenant, through their cluster roles (support). Both are visible to the tenant and in its audit. Nobody else crosses a tenant boundary, and nobody crosses a directory boundary. | The owner bootstraps and helps its tenants; an operator supports what runs on its hardware; tenants can see both. |
| D16 | Connectors | A **connector** is one configured IdP or user source of a directory. It may do any of: **login**, **provisioning** (users and groups created, updated and disabled ahead of login), **attributes** (SSH public keys, display name, email). Presets (Google, Entra, GitHub, JumpCloud) are fixed configurations of four protocols: PAM, LDAP, OIDC/OAuth 2.0, SCIM 2.0. | Every "provider" is a preset, not a new code path; the security-critical parsing exists once. |
| D17 | Identity key | `(connector_id, subject)`, with the provider's **immutable** subject (`sub`, Entra `oid`, GitHub numeric id, LDAP `entryUUID`/`objectGUID`). Emails and login names are attributes, never keys. `unix:`/`pam:` keys keep the node suffix of 14-clustering.md D13. | Emails get reassigned; GitHub logins get renamed. |
| D18 | Group → team | IdP groups map to teams of the directory (`group_teams`), or auto-create one team per group (`group_mode: auto`, `managed_by`). Teams carry rights only through role links. | One rights mechanism (links), visible in one place. |
| D19 | Quotas | Each admission carries the tenant's **cap on that cluster**, set by the operator. Tenant admins set each project's quota per cluster. Both are checked by the cluster at create, start and resize. Exceeding a cap needs `exceedQuota` from the operator. | Capacity belongs to whoever owns the hardware; the tenant splits its share. |
| D20 | Deprovisioning | A user disabled or removed by provisioning is **disabled at once** in the directory: sessions and tokens revoked, managed team memberships dropped; clusters drop the user's sessions as their feed delivers it. Connectors without provisioning clamp tokens to `token_max_days` (default 30). | Closes the "removed from the IdP, still has a 365-day token" gap. |
| D21 | Connector secrets | Stored **only in the directory**, encrypted with a key of that directory (§13). Write-only. Never in a feed. SCIM bearer tokens stored as SHA-256 only. | Clusters don't need them: logins happen at the directory. |
| D22 | Owner and operator connectors | Connectors of an owner tenant or an operator tenant must restrict who gets in (`jit: false`, non-empty `required_groups`, or provisioning) and require MFA by default (`amr`/`acr`). Google sends no `amr`: a `google` connector there needs `accounts: workspace` and `trust_2sv` (§5.1), and consumer accounts are refused. | A connector admitting "anyone in the IdP" would make every employee of that organization a directory or cluster administrator. |
| D23 | PAM and peer | Unix accounts exist on one cluster's hosts. A `pam` connector belongs to a directory **hosted on that same control plane** and checks that cluster's accounts; PAM and peer logins give sessions valid on that cluster only. Root and `glidex-admin` resolve to the operator tenant. `glidex-authd`'s `allowed_groups` stays the outer fence. | Host accounts can't be a credential for other clusters, or for an organization whose directory lives elsewhere. |
| D24 | Names | In a directory: tenant slugs, and per tenant the names of projects, service accounts and guest credentials. In a cluster: VM names per project, disk and project network names per tenant. Ids stay global UUIDs; flat REST paths stay (11-security.md decision 8). | No cross-tenant existence oracles; no id-based path changes. |
| D25 | Grants | Operators grant host networks and PCI devices on their cluster to a **tenant** (`tenant_grants`) or to projects. Project networks are shared only between projects of one tenant, within one cluster. | One grant per customer; cross-tenant L2 sharing stays an operator decision. |
| D26 | Machine identity | **Workload federation** at the directory: a tenant trusts an external JWT issuer (GitHub Actions, GitLab CI, any OIDC workload issuer) or AWS STS and maps matching claims to a service account; `POST /auth/exchange` returns short-lived (≤ 1 h) tokens (D48–D51; one cluster until T6). | CI uses the identity it already has. |
| D27 | Hosted directories | A control plane can host several directories, and operators can offer that as a service. Each has its own issuer URL (`https://<host>/d/<directory>`), signing keys, secrets key, connectors and audit, and none sees another's records. The host's operator can read what it hosts; an organization that won't accept that runs its own directory. | Small organizations shouldn't need to run a server to have an account; larger ones keep full control by self-hosting. |
| D28 | No tenant-authored Cedar | Site policies belong to operators (per cluster) and directory owners (per directory). | Tenant-authored Cedar would need per-tenant validation scopes and lock-out rules. |
| D29 | Two transports | Every operation is served over REST/JSON and gRPC from one service function (§14.1, [18-grpc.md](18-grpc.md)); only protocol-fixed endpoints (OIDC/OAuth, SCIM) are HTTP-only. | Built on the service layer from the start. |
| D30 | No SAML | Connectors speak OIDC/OAuth 2.0, LDAP, PAM and SCIM only; a SAML-only IdP connects through an OIDC front. | Every IdP listed offers OIDC; XML signature verification is a long-running source of bypasses. |
| D31 | Creating tenants and directories | A directory's owner creates its tenants. A host's operator creates the directories it hosts, each with its owner tenant and a first-admin invitation. No self-service signup. | Signup would need abuse controls and defaults nobody asked for. |
| D32 | Upgrade | An existing host becomes a cluster hosting one directory; tenant `admin` owns the directory and operates the cluster; existing projects move to tenant `default` in the same directory (so existing users keep one login), admitted on the cluster (§16). | The tenant boundary holds from the first start, and nothing a user does today changes. |
| D33 | Fleets broker trust | A **fleet** is a registry run by a fleet operator: registered directories (issuer and key pins), tenants (with their kind and the fleet's labels) and clusters (endpoint, CA pin, operator, admission terms). Members follow it on a signed feed. The fleet has its own directory (D38) for the people who run and use the registry; it holds none of the registered directories' users, teams, projects or credentials. | Pairwise offers don't scale to many tenants and many operators; a broker that holds registration data and its own users' accounts adds no new place where tenants' users or secrets live. |
| D34 | Admission policies | An operator whose cluster is in a fleet can admit by policy: Cedar site policies on `admitTenant`, evaluated when a tenant of the fleet opts in, create the admission with the policy's default cap and labels. A shipped template, `fleet.open`, admits every user tenant registered in the cluster's fleet. Without a matching policy the opt-in waits for the operator. | "Allow any user tenant of the fleet" becomes one setting instead of one handshake per tenant, and the operator can still narrow it. |
| D35 | Labels by provenance | A tenant carries three kinds of labels, each a separate Cedar attribute: `self_tags` (set by its directory owner), `fleet_labels` (set by the fleet operator, e.g. `verified`), `operator_labels` (set by this cluster's operator on the admission). Site policies say which they trust by naming the attribute. | An operator decides whose word it takes; a tenant can't label itself into a cluster that trusts only fleet or operator labels. |
| D36 | Self-service registration | A fleet user registers, in its **account** (D38), a directory, tenant or cluster and gets a one-time **claim code**; the owner of that directory, the tenant's admin or the cluster's operator redeems it **there**, which sends the registration signed with the directory's or cluster's own key. Fleet admins decide what each account may register (directories, user tenants, operator tenants, clusters) and whether registrations need approval (`approval`, the default, or `open`). Approval is needed once per directory and once per operator tenant: user tenants of an approved directory, and clusters of an approved operator tenant, are active as soon as they are claimed; fleet admins can still suspend any registration. A registered directory's key can afterwards change only by a rotation signed with its previous key, never by the fleet. | Organizations join without a person at the fleet in the loop; holding a fleet account isn't enough to claim someone else's directory or cluster, and a compromised or careless fleet can add new directories but can't take over existing ones. |
| D37 | Moving clusters | A cluster belongs to at most one fleet. Leaving keeps every established admission and directory pin as pairwise trust (the operator may instead end the ones the fleet's policy created, with notice to those tenants); joining another fleet applies that fleet's registry and the operator's policies from then on. Directories and tenants may register in several fleets. | Operators can change brokers without evicting tenants; tenants can use clusters of several fleets. |
| D38 | The fleet's directory and accounts | A fleet runs a directory of its own (the same directory software, D27), owned by the fleet operator's tenant: **fleet admins** are its members. Each organization that uses the fleet has an **account**, a tenant of that directory whose members (**fleet users**: mostly tenant admins and cluster operators of that organization) manage the account's registrations. An account can add a connector for its own IdP, so its people log in with their usual identity. Fleet admins manage accounts and their registry rights. Consolidated billing will attach to accounts (§20). | The registry needs owners and administrators like anything else; reusing the directory and tenant model gives logins, connectors, roles, audit and Cedar boundaries without a second system. |
| D39 | Google accounts | The `google` preset serves **Google Workspace** (`accounts: workspace`, the default) and **consumer Google accounts** (`accounts: any`). Workspace logins are allowed by the ID token's `hd` claim, which must be one of `settings.domains`, never by the email's domain. A consumer connector admits only people the directory already knows: an invitation (D40), an address in `allowed_emails`, or (with `jit: false`) a linked identity. It needs `email_verified`. No tenant claims a public mail domain (`gmail.com`, `googlemail.com`). | Anyone can open a consumer Google account under any email address, so only `hd` proves Workspace membership. Consumer logins are a way in for known people, not signup (D31). |
| D40 | Invitations | A directory owner or a tenant admin invites an **email address** to a tenant, with a tenant role, through one connector. The invitation is a link with a secret. The first login through that connector that brings the secret, with a **verified** email equal to the invited one, takes it: once, within 7 days. Only a hash of the secret is stored. It works with `jit: false`. | A gated connector needs a way in that doesn't need the IdP's subject in advance. The invitation names the tenant and the role up front. |
| D41 | A SCIM user meets its login | A user created by SCIM is a **managed user** of that connector, keyed by the SCIM `id` glidex assigns, with the IdP's `externalId` when it sends one (JumpCloud doesn't), `userName` and primary email. The first login through the **same** connector with no identity yet is matched to the one enabled managed user whose `external_id` equals the token's subject, else whose `userName` or primary email equals the token's **verified** email (case-insensitive). The identity `(connector, subject)` is then linked (D17) and later logins use it; a managed user that has an identity of the connector already isn't matched again. A connector with `provisioning: scim` lets in only its managed users: no JIT, no invitations and no added sign-ins (§6.2) through it. A `POST /Users` whose `userName` or email is that of an existing, unmanaged user who logs in through the same connector (one that had JIT before SCIM) adopts that user instead of making a second. | The login and the provisioning come from one IdP, through one connector, so its verified email is the same person; the IdP's SCIM and OIDC ids differ in general. Letting only provisioned users in makes the IdP the one place that decides who has an account. |
| D42 | SCIM removal | `active: false` disables the user (D20, `disabled_reason: scim`); `active: true` enables it again, unless an administrator disabled it. `DELETE /Users/{id}` also disables it and ends the SCIM link (the SCIM `id` is gone; the user, its links and audit history stay). An administrator may then delete the user (§6.2). | An IdP deletes a user when it is unassigned from the app, which isn't a decision to erase its records; disabling closes the access at once either way. |
| D43 | SCIM groups | Every SCIM group is kept (`scim_groups`: id, `displayName`, members), so the IdP's view round-trips. With `group_mode: auto` each group is a managed team (`managed_by`, `external_id` = the group's id, named after `displayName`); with `mapped`, members of a group named in `group_teams` (by `displayName` or id) are members of that team. Those memberships have `source: connector:<id>`, for enabled managed users only, and never replace a manual one. A group that is deleted leaves its `auto` team in place, unmanaged and without the connector's members, so the team's role links give nobody anything until an administrator decides. A SCIM connector doesn't sync groups at login (§6 step 2): SCIM is their source. | One source per membership; an unmapped group isn't an error, since IdPs push whatever is assigned. |
| D44 | Who a pull brings in | A pulled connector names **Google groups**. Their members, nested groups' members included, are its **managed users**. They are keyed by the Directory API user `id`, which is the subject Google's ID tokens carry, so `external_id == sub` and a login is matched exactly, with no email match. Logins through it reach managed users only (as D41): no JIT, no invitations, no added sign-ins (§6.2). A user who logged in before the pull, with that subject, is adopted. Nobody outside the groups gets an account. | Pulling a whole Workspace domain would give every employee a user; the groups the administrator names are who is meant to use glidex. |
| D45 | Leaving, in a pull | A managed user no longer in the groups, or **suspended** or **archived** in Google, or deleted there, is disabled (D20, `disabled_reason: sync`) and stays managed. One back in the groups and active is enabled again, unless an administrator disabled it. | A pull sees only the current state, so leaving and a group change look alike; staying managed lets the person come back without an administrator, while D20 closes the access at once. |
| D46 | A pull that fails or would remove many | An error from Google (or one it can't read) changes nothing: the run is recorded as failed and the next one tries again. A run that would disable more than `sync.max_disable` of the managed users (default 10 %, at least 5) applies nothing else either and sets the connector `blocked` until a directory administrator confirms (`POST /connectors/{id}/sync {confirm: true}`, a step-up action): that runs once more, reading the directory again, without the stop. | An outage, a renamed group or an expired key must never read as "everyone left". |
| D47 | Google credentials | A **service account** with **domain-wide delegation**, granted only the read-only scopes `admin.directory.user.readonly` and `admin.directory.group.readonly`, impersonating `sync.admin_email` (a Workspace administrator, or a delegated admin with directory read). Its JSON key is the connector's write-only secret `service_account_key`, sealed like the client secret (§13); access tokens are kept in memory only. | The Directory API is read only through an administrator's delegated identity. Keyless workload identity federation needs glidex to be an issuer Google trusts (T5, T6). |
| D48 | What an exchange gives | `POST /auth/exchange` turns a workload's JWT into a **federated token** that acts **as one service account** (the Cedar principal is that service account's `Token`, so only its role links count): at most the rule's `ttl_secs` (default 900, at most 3600), not renewable, no refresh token. Revoking the service account, or deleting the federation or the rule, ends the tokens it gave at once. Each workload token is exchanged **once** (its `jti`, or its hash without one, is remembered until it expires). | Rights stay in one place, the service account's links, and a leaked exchanged token is short-lived and tied to one job. |
| D49 | Trusting an issuer | A federation of kind `jwt` names an `https` issuer (discovery and JWKS, as for OIDC logins) and one **audience**, which the workload asks its issuer for (GitHub's `audience` input, GitLab's `id_tokens.aud`). The token must be signed (RS256 or ES256) by the issuer's current keys, carry that issuer and that audience, and be valid now (60 s leeway, at most 1 h long). | Without the audience check, a token GitHub minted for another service would be accepted. |
| D50 | Rules | A federation's rules are ordered; the **first** whose `match` holds maps the token. A rule matches **exact** string claim values only (no wildcards) and must name at least one of `repository`, `project_path` or `sub`; each rule names one service account of a project of the federation's tenant. A token that matches no rule, or fails any check, gets the same `400 invalid_grant` whatever the reason; the reason goes to the audit log. | An exact repository (and usually a branch or environment) is what a CI system vouches for; prefix matching has let other repositories in elsewhere. |
| D51 | Who manages federations | A federation belongs to a tenant (D1). Tenant administrators manage their tenant's (`manageTenantFederations`, step-up), directory administrators any; tenant auditors read them. A federation is disabled or deleted at once. | Trusting a CI system is giving its jobs the service account's rights in the tenant. |
| D52 | Issuer URL | A directory's issuer is `<base>/d/<directory id>`, written into the directory record the first time it issues a token and fixed after that. `<base>` is `auth.issuer_base` when set, else the host's published web UI address ([28-host-page.md](28-host-page.md) W3: `cluster.ui_url`, else what glidex-ui reports). glidex-ui serves `/d/…` from the control plane, beside `/api`. Changing it later (`gxctl directory set-issuer`, step-up) warns that every client and relying party must be reconfigured. | One stable URL per organization, the one its people and its workloads' relying parties use ([29-workload-identity.md](29-workload-identity.md) W1); behind a load balancer, the load balancer's. |
| D53 | Signing keys | Each directory signs with **ES256** keys of its own (`kid` = `<directory>:<n>`), rotated every 30 days and on demand. A retired key stays in the JWKS until every token it signed has expired. Private keys are sealed with the directory's data key (§13) and used only on the host's leader. Discovery and JWKS at `<issuer>/.well-known/openid-configuration` and `<issuer>/jwks.json`. | One key set for people's tokens and workload tokens (29-workload-identity.md §4.1); ES256 is small, and `p256` is already in the tree. |
| D54 | Clients | A directory's OAuth clients: **`gxctl`**, built in and public (device grant, RFC 8628; authorization code with PKCE and a loopback redirect, RFC 8252), and **clusters**, confidential, which authenticate with a key of their own (`private_key_jwt`). The cluster on the directory's own control plane is registered at first start; other clusters are registered by the handshake (§12.1). | Native apps can't keep a secret; a cluster's key never leaves it. |
| D55 | Tokens a directory issues | **ID tokens** (`aud` = the client). **Access tokens**: JWTs with `aud` = one cluster's id, `sub`, `sid`, `auth_time`, `amr`, valid `access_token_ttl` (default 1 h, at most 12 h). **Refresh tokens**: opaque, stored hashed, rotated on every use; reusing an old one revokes the whole chain. They last 30 days unused and ≤ 90 days in all, clamped by `token_max_days` (D20), and end with the user's sessions, when the user is disabled (D20), and at logout. | Audience-bound, short-lived tokens are verified offline (§7.3); a stolen refresh token is caught by rotation. |
| D56 | A cluster and its own directory | Until the handshake exists (T6.5), a cluster accepts access tokens only from a directory hosted on its own control plane, verified against that directory's keys with no feed. Such a token acts as its user, like a session: method `directory`, `mfa` from `amr`. A browser on that cluster keeps logging in directly, with no redirect: the authorization flow serves gxctl, and later the clusters whose directory is elsewhere. | T6.2–T6.3 are useful on one host, and nothing changes for today's UI. |
| D57 | gxctl and directories | `gxctl auth login --directory <issuer>` logs in at the directory with the device grant (or the browser and a loopback redirect, `--browser`) and keeps the **refresh token** in the profile (17-gxctl-auth.md A3). Before calling a cluster it gets an access token for that cluster from the directory's token endpoint (`resource` = `urn:glidex:cluster:<cluster id>`, RFC 8707; the id, not a URL, since a cluster has several), cached until shortly before `exp`. The directory lists the clusters its user can reach (§7.2). | One login reaches every cluster; what gxctl holds can't be replayed to another cluster (§7.3). |
| D58 | Whose a record is | Every user, team, identity, session, API token, passkey and refresh token is in **one directory**: users and teams carry `directory_id` (records from before T6 are `local`); the rest follow their user, project or tenant. A principal's directory is its user's, or its service account's project's. Every request about a directory's records (`/users`, `/teams`, `/connectors`, `/tenants`, …) is about the **caller's** directory, and its lists hold only that directory's records. A user is a member only of its own directory's tenants and teams (D3). | Hosted directories (D27) share one database; nothing an organization keeps may show up in another's answers. |
| D59 | Creating a directory | The host's operator (`manageDirectories` on `Cluster`, step-up) creates a directory with an id (`[a-z0-9-]{1,32}`, its issuer path `/d/<id>`), a name, its owner tenant's slug and the email of its first administrator; glidex makes the directory, its data key and signing key, the owner tenant, and an **invitation** for that email to the owner tenant with `role.tenant-admin` and `role.directory-admin`, shown once. The operator can list and delete directories (an empty one: no project with resources on any cluster), never read inside one through the API. | The organization's administrator takes over from the first login; the operator handles no IdP secret of theirs and holds no account in their directory (D15). |
| D60 | Passkey-first invitations | An invitation may say `sign_in: passkey`: its page registers a **passkey** (spec/25-passkeys.md) as the new user's first sign-in method, user-verified and bound to the invitation's one-time secret, and logs them in. They add their organization's connectors afterwards. | A new directory has no connector yet; a passkey needs no IdP and no password. |
| D61 | Reaching one's directory | The login page asks for an email first: `/auth/discover` finds the directory (and its connector) by the verified domains of its tenants. Each directory also has its login page at `/login/<directory id>`, showing only its methods. A passkey works from either: its user handle names its user, and so its directory. No answer lists the directories a host serves, and an unknown email gets the same answer as one of a directory with no matching connector. | People of different organizations share a host without seeing each other's names; nobody types an organization id they don't know. |
| D62 | The host and its directories | The cluster on the host trusts every directory it hosts (D56); their tenants still need its operator's admission (D9) to use it. The host's own directory stays `local`, and its operator tenant operates the cluster. | Hosting is a service of the operator; using the hardware is the operator's separate decision. |
| D63 | Peers authenticate by signature | Between a directory and a cluster of different organizations there is no shared CA. Each request either way carries a **signed assertion** (`Authorization: GlidexPeer <JWT>`, ES256, ≤ 60 s, single use by `jti`): a directory signs with its signing keys (D53), a cluster with its **cluster key**, an ES256 key it makes, seals with the host's KEK and rotates like a directory's. The other side checks it against the key it pinned at the handshake (and the keys the feed brings later). HTTPS server certificates are **pinned** by SHA-256 fingerprint: the cluster's from the offer, the directory's from the redeem. It all runs on the API port (8841); no client certificates. | Uses what each side already has; one mechanism for the handshake, feeds and reports; nothing new to issue or rotate on the TLS side. |
| D64 | The offer token | `gxo_` + base64url of `{cluster_id, cluster_name, api, tls_sha256, tenant, directory, offer, secret, expires_at}`: the cluster's API address and certificate fingerprint, the tenant slug and directory issuer it is for, the offer's id and a one-time secret (stored hashed), 7 days. Shown once. It is not a credential to the cluster's API: it only lets that directory redeem that offer. | Everything the directory needs to reach and pin the cluster, in one string an operator can send by email or chat. |
| D65 | Redeeming | At the directory, the tenant's admin runs `gxctl tenant opt-in --offer <token>` (`optInCluster` on the tenant, step-up). The directory checks the token names its issuer and this tenant, connects to `api` pinning `tls_sha256`, and posts `POST /trust/v1/redeem {offer, secret, issuer, directory, tenant, jwks, tls_sha256}` signed with its key. The cluster checks the secret (once), that issuer and tenant match the offer, and that the assertion verifies against the `jwks` sent; it stores a **`TrustedDirectory`** (`issuer`, `directory`, its keys, its TLS pin) and marks the admission `admitted`. It answers `{cluster_id, cluster_key}` (the cluster's public JWK). The directory stores a **`TrustedCluster`** (`cluster_id`, name, `api`, TLS pin, the cluster key, the tenant's opt-in) and registers the cluster as its client (D54, `private_key_jwt` with that key). Either fails: nothing is kept on either side. | One round trip, initiated by the side whose administrator decides to opt in; both pins and both keys exchanged at once. |
| D66 | Ending trust | Either side removes its record (`gxctl admission remove` at the cluster, `gxctl tenant opt-out --cluster <id>` at the directory) and tells the other (`POST /trust/v1/end`, signed); the other side drops its record when told, or when the other next refuses it. A cluster with no admitted tenant of a directory left forgets that `TrustedDirectory`. | Each organization can leave without the other's cooperation. |
| D67 | The feed, as snapshots | A cluster pulls `POST /d/<dir>/feed/v1 {cluster_id, revision}` from each directory it trusts every 30 s (and when told to), signed with its key (D63). The answer is the **filtered snapshot** of that directory for that cluster (the tenants opted in to it and admitted there; their projects; the users and teams who are members of them, with id, name and `disabled`; the role links on those tenants and projects; the directory's JWKS; the `sid`s ended in the last 12 h), with a `revision` (its SHA-256), or `304` when the cluster's `revision` is current. Never a connector secret, an identity, a credential or another tenant's record. Incremental write sets may come later behind the same endpoint. | Simple, self-healing (each answer is complete), and small for tenants of up to thousands of users. |
| D68 | The replica | The cluster keeps the snapshot in its own tables as records of the trusted directory (`directory_id` = its `trusted-<hash>` id, D65): users, teams, memberships, tenants, projects and links, replaced in one write per new revision; nothing writes them but the feed. Authorization then works for those users as for local ones. A user missing from the replica, or `disabled` there, has no session or token on the cluster; an ended `sid` ends the cluster sessions made from it. | One authorization path; a cluster cut off keeps what it last knew (D13, task 7). |
| D69 | Tokens and sessions from a trusted directory | The cluster accepts access tokens (D55) of a trusted directory, checked against the JWKS of its last feed, `aud` its cluster id, the user in the replica and enabled. The directory's token endpoint gives access tokens for a cluster in its `TrustedCluster` records to members of the tenants opted in to it. For the browser, the cluster is the directory's OIDC client `cluster:<id>`: its login page offers "Sign in with `<directory>`" for each trusted directory, the code flow (PKCE) goes to the directory with the cluster's callback, and the token request is signed with the cluster key (`private_key_jwt`); the ID token gives a **cluster session** bound to its `sid`. The callback is registered at the handshake (the redeem sends `ui_callback`). | gxctl and browsers reach other organizations' clusters with one login at their own directory (§7.1, §7.2). |
| D70 | Reports back | With each feed pull the cluster posts what it holds for each of the directory's tenants: admission status and cap, and counts of VMs, disks and networks (`POST /d/<dir>/feed/v1/report`, signed). The directory keeps the last report on its `TrustedCluster`, and the tenant's page shows it. | A tenant sees where its resources are without logging in to every cluster. |
| D71 | Accounts in one browser | A browser may hold sessions in several directories of the host it uses (its hosted directories, and the cluster sessions of its trusted directories, D69): **one account per directory, one active**. The active one is `gx_session`; the others are in **`gx_accounts`** (HttpOnly, SameSite=Strict, Secure over TLS, `Path=/api/auth/accounts`: only the account endpoints see it), with at most 5 entries. A directory whose session ended stays listed, by its id only, to sign in again. The server keeps no record of which accounts a browser holds together, and logs none: `GET /auth/accounts` answers from the cookies its request carries, and only with each directory's name and the account's display name. Switching makes another live account active; adding moves the active account into the list and opens the login page; removing ends that session and forgets the directory; logging out ends the active session and keeps its directory listed; signing out of all ends every session and forgets all. | People with accounts in several organizations switch without signing in again. The list is the browser's own: no one else sees it, and the host doesn't learn which accounts go together beyond the requests that carry them. |
| D72 | Logging out at a cluster | When a cluster session from a trusted directory's login ends (logout, an account removed, sign out of all), the cluster posts `POST /d/<dir>/trust/v1/logout {cluster_id, sid}`, signed with its key (`purpose: logout`), and the directory ends that chain if it is that cluster's (`cluster:<id>`). The person's session at the directory, and other clusters' chains, stay. Best effort: a chain not ended lapses unused (D55). | Logging out should leave nothing at the directory that could make the cluster session again; but one cluster's logout is not a decision to sign out of the organization. |
| D73 | A changed web UI address | The cluster sends its current web UI callback with each report (D70); the directory takes it as the `ui_callback` of that `TrustedCluster` when it is an `http(s)` URL and differs, and audits the change (`registerCallback`). | The report is already signed with the cluster key that the handshake pinned, the same trust the redeem gave the first callback; asking the tenant to opt in again for a moved web UI was work for nothing. |
| D74 | Audit per directory | A hosted directory's audit is its own (D27): entries whose principal is that directory's (or a system actor acting for it: its OIDC endpoints, its connectors' SCIM and sync, its tenants' federations) are kept in `directory_audit` (directory scope, keyed `<directory>/<time>-<seq>`), and in the cluster's `audit` only when they name a project of this cluster. Its directory auditors and administrators read it (`readDirectoryAudit` on its `Directory`; `ReadAudit` with `directory`, theirs by default); nobody else does, the host's operator included. It follows the cluster's retention and goes when the directory is deleted. `local` and trusted directories' replicas keep the cluster's audit. | Each organization's record of who did what stays its own, as its users and connectors do (D58); what happened to this cluster's resources stays in the cluster's audit for its operator. |
| D75 | Verified addresses on `oidc` connectors | An `oidc` connector's login rules that read the email (`allowed_domains`, `allowed_emails`, invitations, pre-added users) need a **verified** one: `email_verified: true` in the token, or, with the connector's `trust_email: true` ("the IdP verifies its users' addresses", off by default), no `email_verified` claim at all. `email_verified: false` is always believed. A token without a verified email is refused at a connector with `allowed_domains`, as an email outside them is. | Some IdPs let a user type any address into their profile; a domain or address rule on an address nobody checked lets anyone in. Others (Entra ID) never send the claim, because the organization assigns its users' addresses: the operator says so for that connector, as the `jumpcloud` preset does for JumpCloud. |
| D76 | An allowlist on `oidc` connectors | `oidc` connectors get `allowed_emails`, as `google` and `jumpcloud` have (D39): with it, JIT creates accounts for those verified addresses only. `allowed_domains` still gates every login through the connector; `allowed_emails` gates which logins may create an account. | "Anyone at our domain, but only these people get an account" without SCIM or invitations. |
| D77 | Pre-added users | A directory administrator adds a user **by email** before they ever sign in: email, tenant, role and connector (`CreateUser` with `pending`). The user is created at once (display name the address's local part, `email` set), with its tenant membership and role, and a **pending login** `{connector, email}`. The first login through that connector whose verified email (D75) equals it, and that has no identity yet, binds its identity to that user and clears the pending login, even with `jit: false`. One pending login per connector and address in a directory; the address must pass the connector's `allowed_domains`. Connectors as for invitations (§6.1): an enabled OIDC kind (`oidc`, `google`, `jumpcloud`), not a provisioned one, and into the owner's or an operator's tenant only through one that requires MFA (D22). Removing is what it is for any user: disable, or delete. | The directory's administrators decide who is in from the Access page, with no link to send. Taking an account by verified email alone is what `allowed_emails` with JIT already allows; here the administrator also fixes the tenant and role. An invitation (D40) stays the way in for an address the administrator doesn't want to bind ahead, or for a person who may sign in with another address. |
| D78 | Self-service tenants | A directory's administrators can let its users create **user tenants** themselves (§11.1), off by default. They choose who (`all`, or members of some teams), how many per user and in all, whether a directory administrator approves each, and a slug prefix. The creator becomes the tenant's `tenant-admin`. Only users who signed in through the directory's connectors may; the tenant is never an operator or owner tenant. This narrows D31: there is still no signup, since only people the directory already lets in can create tenants. | An organization (a university's labs) wants its people to organize themselves without asking IT for each tenant. The connectors already decide who is a user; the limits, the approval switch and site policies bound the rest. |
| D79 | Automatic admission and the default cap | A cluster's operator can admit, as they become active, the self-service tenants (or all new user tenants) of a directory the cluster **hosts**, with a **default cap** and labels (`AutoAdmission`, per directory). An admission made so follows later changes to the default cap until the operator sets that tenant's cap by hand. Tenants of trusted directories of other organizations are not admitted this way; fleets do that (D34). | A tenant nobody admits can make projects but no VMs, which defeats self-service. Following the default lets IT raise every lab at once and still give a special lab its own cap. |
| D80 | Open pools | A `pci.allow` entry with `"tenants": ["*"]` grants its pool to every tenant admitted on the cluster. It is a grant like any other: VM requests, tenant pools (§9.1a of 22-host-topology.md) and the project's pool listing see it. How much each tenant takes is its cap's `devices.<pool>`. | A site policy that permits `usePciPool` lets VMs use a pool, but tenant pools check `pci.allow` grants only; one place for grants keeps both right. |
| D81 | The display label | A directory sets what its users' web UI calls a tenant (`tenant_label`, singular and plural, default *Tenant*). The API, gxctl, audit, errors and docs keep *tenant*. | Each organization has its word (lab, team, workspace); one model underneath keeps the policies, the API and the docs the same. Per directory, because a host's directories are different organizations. |
| D82 | A tenant at first sign-in | With `self_service.auto_create` on, a user who signs in through one of the directory's connectors, may create tenants (D78), and is a member of no tenant (the connector's `default_tenant` aside) gets one made for them, as if they had created it: the same limits, prefix, approval and automatic admission. Once per user: deleting it doesn't bring it back. Its slug is the prefix and the user's sign-in name (the address before `@`), made a valid slug, `-2`, `-3`… when taken; its display name is *&lt;name&gt;'s &lt;label&gt;*. A failure doesn't stop the sign-in; it is audited. Off by default. | Onboarding in one step: a new user lands in a tenant of their own, ready for projects, without finding the create form. A user invited to a lab, or added to one before signing in, is already a member and gets none. Once, so a user who deletes theirs isn't handed another at every sign-in. |
| D83 | Members by email | Where a request adds a user to a tenant (`AddMember`, a tenant role) or gives a user a project role (`AddProjectBinding`), the user may be named by email instead of id (`EntityRef.email`). It matches, ignoring case, the addresses an identity provider verified at the user's sign-ins, the addresses of users an IdP provisions, and pre-added users' addresses (D77), of enabled users of the caller's own directory only; it is resolved after the caller is authorized. No match answers as an unknown id does; two users with the address are refused (`409 ambiguous`). Identities record whether their address was verified, refreshed at each IdP sign-in. | Ids are UUIDs nobody knows; only directory readers see the user list, so a lab's administrator had to ask each person for theirs. A verified address is what invitations and pre-adding already trust. Resolving only for those allowed to add, in their directory, and answering a miss as an unknown id, keeps the form from becoming a way to look people up. |
| D84 | The cluster side of trust as a crate | `glidex-trust` holds what crosses between a cluster and a trusted directory, and the cluster's side of it: the wire types (offer token, redeem, end, feed, report and logout bodies, the `TrustedDirectory` record, snapshots and feed state), peer assertions and pinned requests (D63), the cluster's calls (feed, report, ending trust, logout, a browser login's code exchange), its checks of a redeem and an end, freshness (D13), and checking a trusted directory's access, ID and API tokens. It signs through a `Signer`: the control plane's sealed keys, or a `ClusterKey` held in memory. It keeps no records; each cluster stores them its own way. Feature `fake` adds a directory in-process, over HTTPS on loopback, serving the rows a test gives it. Nothing on the wire changes. | Hyperstor's management service trusts glidex directories as a cluster does (hyperstor's 19-administration.md §23.12, D306). One implementation of the protocol keeps the two from drifting apart, and the fake directory lets hyperstor test it without a glidex host. The directory's side stays in the control plane: only glidex hosts directories. |
| D85 | Storage in reports | Each tenant's entry in a cluster's report (D70) may carry `storage`, the totals a storage cluster holds of that tenant: `volumes`, `volume_gib` (provisioned), `volume_used_bytes` (the space they actually take), `buckets`, `bucket_bytes` and `s3_keys`. The VM counts (and `suspended`, `cap`) default to zero, so a storage cluster sends only `storage`; a report without it reads as before. `TenantClusterReport.storage` carries it, and the tenant's page shows it, provisioned and used side by side, when a cluster sent it. Settled by the owner on 2026-11-13. | A tenant sees its storage on hyperstor clusters where it sees its VMs (hyperstor's 19-administration.md §23.12). Provisioned and used both: thin volumes make the two differ, and each answers a different question (what was asked for, what it costs). Totals only: per-project usage comes from the storage cluster's own API. |
| D86 | The storage relay | The web UI reads a tenant's storage on a trusted hyperstor cluster through glidex's own server, never from the cluster: `POST /tenants/{id}/clusters/{cluster}/storage/{call}` takes the browser's session and CSRF value as any call here, and forwards one of five reads, `hyperstor.v1.ClusterService/ListVolumes`, `S3Service/ListS3Buckets`, `S3Service/ListS3Keys`, `TenantService/ListTenants` and `GET /auth/whoami`, to the cluster's API: the `api` its redeem gave, its certificate pinned as the trust pins it (D63). The call carries an access token (D55) the control plane mints inside the relay for the session's person, `aud` the cluster's id, at most 15 minutes, kept per session and cluster until a minute before it expires, and never returned to the browser. Only a member of the tenant from the tenant's own directory, from a browser session, while the tenant isn't suspended and uses that cluster (D69); the cluster then answers under that person's grants. Its answers and errors come back as they are, except that its `401` comes back as `403` (a `401` here ends the session); a request over 64 KiB is refused, an answer over 8 MiB or slower than 15 s is `502 cluster_unreachable`, as is a cluster that doesn't answer. Relayed calls are audited as any other. Settled by the owner on 2026-11-14. | The browser talks only to glidex: no cross-origin calls, no CORS on the cluster, no change to the UI's `Content-Security-Policy`, and no bearer token in the page's JavaScript. The pin, not the operator's word, ties the relay to the cluster the tenant trusted. A short token per session is what D69 already gives a cluster's own UI; minting it in the server keeps it there. The allowed list keeps the relay a window on reads, not a proxy to the cluster's whole API. |
| D87 | A tenant's storage on the tenant page | The tenant page's clusters card opens a storage cluster's storage (one that sent `storage`, D85): usage per project (volumes, provisioned bytes, buckets and their data, S3 keys), then the volumes, buckets and S3 keys, read through the relay (D86), of the cluster's tenant whose `glidex_id` is this tenant. Rows go by glidex project: the cluster's project linked to it, named as this person sees it here, else the cluster's name; a volume, bucket or key of no project counts to the tenant's default project. Volumes are listed with `pool` 0, every pool the person reaches there (hyperstor I401), each naming its pool. Read-only; administering the cluster stays in its own UI, linked from the datastore (24-storage.md S33). Used space isn't shown until hyperstor counts it per project. Settled by the owner on 2026-11-14. | Tenants work where their VMs are, and both UIs read the same API under the same grants (hyperstor's 19-administration.md §23.12, D310). |
| D88 | A cluster's renewed certificate | A cluster's report (D70) may carry `next_tls_sha256`, the pin of the certificate it will serve next. The directory keeps it on the `TrustedCluster` (normalized; junk, or the pin it holds, is ignored; a report without one leaves it), audits a change (`announcePin`), and accepts either pin on its calls to the cluster: ending trust, and the storage relay (D86). The first call that sees the announced certificate makes it the pin and drops the old one. A new offer's pin replaces both. A cluster announces before switching and keeps serving the old certificate until the directory has had a report with it, or that certificate's expiry is near. Only the directory's side and `glidex-trust`'s (`push_report_announcing`, the fake directory) are built: hyperstor announces its own renewals; a glidex cluster doesn't announce its renewals yet (#507). Settled by the owner on 2026-11-15. | A renewed certificate (Let's Encrypt every 60–90 days, Tailscale's, a cluster CA's) broke the directory's calls until the tenant was offered the cluster again. The report is signed with the cluster key the handshake pinned, so the directory can believe it, as with D73's callback. The calls the other way pin the directory's certificate and were never affected. |
| D89 | A project holding storage on a trusted cluster isn't deleted | A tenant's entry in a storage cluster's report (D70, D85) may carry `project_storage`: per project of the tenant that holds any, its id here and the same totals as `storage`. The directory keeps only entries for the tenant's own projects. Deleting a project is refused (`409 conflict`, naming each cluster and its volumes, buckets and S3 keys) while a trusted cluster's last report lists a volume, a bucket or an S3 key of it. The field is `project_storage`, not `projects`: a VM cluster's entry already has `projects`, a count. The report is the cluster's last word, up to one report interval old, so it may be stale either way: something just emptied there still blocks until the next report, and something just created there doesn't yet. A project no report lists, and a cluster that never reported, don't block. When trust with the cluster ends, its record and its report go, and it no longer blocks. Settled by the owner on 2026-11-15. | hyperstor unlinks a project that leaves the feed while it still holds storage (hyperstor D316): the data is safe, but the tenant loses sight of it there. Refusing the delete keeps a project's storage visible to its tenant until it is emptied, as glidex already refuses deleting a tenant that still holds projects. The report already crosses, signed, and works when the cluster is out of reach; asking the cluster at delete time would need a new call both ways and would block deletes while a cluster is down. |
| D90 | A glidex cluster holds a renewed API certificate until its directories know it | A node whose API certificate files are replaced (a certificate of the operator's, Tailscale's written to files, ACME's) keeps serving the old one and holds the new one. It publishes both pins in its node record (`status.api_pin`, `api_pin_pending`). The leader, each feed round, connects to the cluster's API address, matches the certificate it presents to the node serving it, and announces that node's pending pin in its reports (D88). For each trusted directory it records the pin it met there and the renewal the directory accepted (table `trusted_directory_pins`). The node switches once every directory that met its certificate has accepted the renewal, or when the old certificate expires within 7 days, whichever comes first. A node no directory met switches at once, as before: with no trusted directories, before the leader's first round, and on nodes not behind the API address. When the API address presents no node's certificate (a proxy in front, the address unreachable), nothing is announced and it is logged; renewals then wait for the 7-day fallback. `GET /auth/server-info` and new offers give the pin served, not the file's. A self-signed certificate is made only at startup, so it isn't held. Settled by the owner on 2026-11-15 (#507). | D88 let a directory follow a renewal, but a glidex cluster switched at once, and the directory's calls failed until the tenant was offered the cluster again. Holding the old certificate until the directory knows the new one leaves no gap. The leader pushes the reports but the pin is whichever node serves the API address, so nodes publish their pins and the leader matches by what the address presents, with no setting to keep in step. The 7-day fallback keeps a directory that is out of reach from making the cluster serve an expired certificate. |
| D91 | A directory offer | An offer token (D64) may carry `scope: "directory"` and no `tenant`: it offers trust to the whole directory, not admission to one tenant. A token with no `scope` is a tenant offer, as before, so tokens already sent keep working. The rest of the token is unchanged (`cluster_id`, `cluster_name`, `api`, `tls_sha256`, `directory`, `offer`, `secret`, `expires_at`). Amends D64; hyperstor's D345. | A directory with many tenants (a university and its labs) took one offer per tenant, each sent and redeemed by hand. One offer per directory removes that. |
| D92 | Redeeming a directory offer | The directory's owner redeems it, not a tenant's admin: `gxctl directory trust-cluster --offer <token>` (`trustCluster` on the directory, `directory.tenants`, step-up). The directory checks the token names its issuer, then posts the D65 redeem with no `tenant`. The cluster checks the secret once and the assertion, stores the `TrustedDirectory` with no admitted tenant, and answers `{cluster_id, cluster_key, ui_callback, admit}`, where `admit` (`open` or `approval`) is how it will treat opt-ins. The directory stores one **directory-wide `TrustedCluster`** (`scope: directory`, no tenant) and registers the cluster as its OIDC client once, here. A cluster this directory already trusts through tenant offers keeps its record and tenants, which becomes directory-wide; its address, pin and key are the redeem's, as after any redeem. Amends D65. | The trust is the directory's, as its tenants are, so its owner decides. Registering the client once replaces one registration per tenant. |
| D93 | A tenant opts in without an offer | For a cluster its directory trusts directory-wide, a tenant's admin opts in from the directory: `gxctl tenant opt-in <t> --cluster <id>` (`optIn` with `{cluster}`, `tenant.clusters`, step-up), as fleets' opt-in already takes (§12.2). The directory posts `POST /trust/v1/admit {tenant: {id, slug, display_name}}`, signed with its key (`purpose: admit`, D63), over the pinned certificate. The cluster answers `{status: "admitted" \| "pending"}`, by its admission setting (hyperstor's D346), or refuses (`403 trust_refused`). The directory records the opt-in with that status. A pending tenant's status changes later through the reports (D70), which carry each opted-in tenant's `admission` (`admitted`, `pending`, `refused`). Only an admitted tenant is in the feed (D67) and gets tokens and sessions for the cluster (D69); a pending or refused one sends nothing about its members. | Each tenant still decides whether its members and projects go to the other organization; the operator decides once, by policy, rather than once per tenant. Learning a later decision from the reports needs no new call from the cluster to the directory. |
| D94 | Ending a directory's trust | A tenant leaves as in D66. The whole directory's trust ends from either side: the directory's owner (`gxctl directory untrust-cluster <id>`) or the cluster's operator, each telling the other with `POST /trust/v1/end` with no `tenant`. That ends every admission of the directory on that cluster. A directory trusted directory-wide stays trusted when its last tenant leaves: D66's forgetting applies only to trust made from tenant offers. Amends D66. | Either organization can still leave alone. Keeping the trust with no tenant lets the next tenant opt in without a new offer. |
| D95 | The feed with no admitted tenant | A cluster trusted directory-wide pulls the feed (D67) even with no admitted tenant. The answer then carries the directory's keys and ended `sid`s and no tenant. | The cluster has the directory's current keys when the first tenant is admitted, and can check its signed `admit`. |
| D96 | A glidex cluster takes directory offers too | Glidex's control plane holds the cluster side of D91–D95 as hyperstor does. `gxctl admission offer --directory ISSUER [--admit open\|approval] [--cap key=value,…] [--days N]`, with no tenant, makes a directory offer (`cluster.admissions`, step-up). Its redeem stores a directory-wide `TrustedDirectory` with its **admission setting** (`admit`, default `open`) and **default cap** (as D79's). An admit is answered by the setting: `open` admits the tenant with a copy of the default cap; `approval` records it pending until `gxctl admission approve\|reject <directory> <tenant>` or the Admissions page. A change to the default cap applies to later admissions only (hyperstor's D347). `gxctl admission directories` shows each trusted directory's scope, setting and default cap; `gxctl admission untrust <directory>` ends a directory's trust as a whole (D94). Settled by the owner on 2026-11-17. | One way to share a glidex cluster with another organization's tenants, whichever kind of cluster it is; the cluster-side checks are glidex-trust's (D84) either way. |
| D97 | Asking again | A tenant whose opt-in was refused, or is pending, may opt in again at any time. A cluster keeps one pending request per tenant (a second replaces the first's time); a refusal is not remembered against a later request. Settled by the owner on 2026-11-17. | The operator can always end the directory's trust; remembering refusals would add a state to clear by hand. |
| D98 | Every tenant may opt in | Any tenant of a directory trusted as a whole may opt in, by its admin (`tenant.clusters`); the directory's owner doesn't limit which. A cluster that wants to choose sets `approval`. Settled by the owner on 2026-11-17. | Opting in is the tenant's consent; which tenants a cluster takes is the cluster's choice, which `approval` gives. |
| D99 | The directory opts its tenants in by itself | For a cluster it trusts as a whole, the directory's owner may turn on **automatic opt-in** (`gxctl directory trust-cluster --auto-opt-in`, `cluster-set <id> --auto-opt-in on`; `TrustedCluster.auto_opt_in`, `trustCluster`, step-up). The directory then opts in each of its tenants with no opt-in there (not pending approval at the directory, not suspended), at once and, for new tenants, every feed round (30 s) on the leader; each is audited (`autoOptIn`). A tenant the cluster refused isn't asked again by the directory (D97: it may ask itself); a tenant that opts out is asked again at the next round while it stays on, so the owner turns it off to let tenants choose. The cluster still admits by its own setting. Settled by the owner on 2026-11-17. | For a cluster the directory's own organization runs (its storage cluster), a click per tenant is friction with no one to consent to: the owner consents for its tenants. Off by default, so D93's per-tenant consent stays the rule. |
| D100 | The pin given with the API address is the certificate that address presents | An offer (D64) and a redeem (D92) carry the API address (`cluster.api_url`, else the web UI's host) with a pin. In a cluster, servers forward those calls to the leader, which needn't be the node behind the address, and each server has its own certificate, so the pin is the certificate the address presents, provided a node of the cluster publishes it as its `api_pin` (D90); otherwise the call is refused with the address named. A standalone host that can't reach its own address, or meets another certificate (a proxy's), pins its own, as before (2026-11-18; glidex#554). | The leader's own certificate, which the cluster met only when the leader was the node behind the address: found when a storage cluster's feed pulls failed the pin check after leadership moved. |
| D101 | Directory roles are given, removed and listed on the directory | `directory-admin` and `directory-auditor` are role links on `Ent::Directory`, as tenant roles are on a tenant, and are managed the same way: `listDirectoryBindings` (`GET /directories/{id}/bindings`, `directory.read`), `addDirectoryBinding` (`POST`, `{role, principal}`) and `removeDirectoryBinding` (`DELETE …/bindings/{link}`), both `directory.users` and **step-up**; all three are `directory-scoped`, so only members of the directory's owner tenant pass them (D7). The principal is a user (by id or verified email, D83) or team of that directory and a member of its owner tenant, else `422 not_owner_member`. Removing the last `directory-admin` link of a directory is refused (`409 last_admin`), as deleting its last holder already is. Each change is audited with the role and principal. `gxctl directory bindings|bind|unbind <dir>`, and a **Directory roles** card on **Users & roles**. `{id}` is the directory's id; `local` is a host's own. | Until now only the first start's bootstrap (`make_administrator`), the one-time migration and `directory create --admin-email` gave these roles: a cluster whose first administrators weren't in `glidex-admin` at install had no way to name one without removing `system-admin` and restarting (#964). |
| D102 | `system-admin` doesn't bring `directory-admin` | Giving `system-admin` on a cluster gives no directory role, also on its own directory: one role runs hardware (D4), the other identity (D7). `gxctl system-binding add system-admin <principal>` says when that principal holds no directory role on `local`, with the `gxctl directory bind local directory-admin <principal>` to run (D101). The first start's bootstrap and the one-time migration still give both, as before. | Settled 2026-12-23 (#964). Linking it automatically would outlive the `system-admin` binding it came with, and blur who operates and who owns the directory. |

## 3. Threat model additions

| Actor | Trusted for |
|---|---|
| A directory (and its owner) | The identity of its users and the membership and roles of its tenants. A compromised directory compromises its own tenants' access to every cluster that trusts it, and nothing of other directories' tenants or of any operator's hosts. |
| The host of a hosted directory | What it hosts (D27). |
| An operator | Its clusters' hosts, and the resources of admitted tenants **running there** (D15). Not any directory, not other clusters, not tenants it doesn't admit. |
| A cluster's control plane | Its resources, and the replicas its trusted directories send it: records of tenants admitted on both sides (D9). Never connector secrets (D21), never a credential valid elsewhere (§7.3), no directory writes (D12). |
| Tenant administrators | Their tenant's projects, resources, members, links and opt-ins. Nothing on hosts; nothing in other tenants. |
| An organization's IdP | Identities and groups for the directory connected to it. A compromised IdP yields at most that directory's users' rights. |
| CI issuers trusted by a federation | Claims matching its rules, mapped to one service account. |
| A fleet user | Its account's registrations, as far as the fleet admins allow; never a registration it can't also claim from the directory or cluster itself (D36). |
| A fleet operator | Its registry and its directory: accounts and their rights, which directories, tenants and clusters are registered, their first pins, and `fleet_labels`. A compromised fleet can register rogue directories and tenants (bounded by each cluster's admission policies) and mislabel; it can't change a registered directory's keys (D36), see any user or project, or act on any cluster or directory. |

New assets: connector secrets, SCIM tokens, each directory's signing
keys and secrets key, provisioning state, admissions, trust pins. New
boundaries: IdP → directory (SCIM and pull-sync responses are untrusted
input), directory ↔ cluster (handshake, feed, tokens), and tenant ↔
tenant, directory ↔ directory and operator ↔ operator.

**Invariants:**
- nothing a tenant configures can produce a principal outside its
  directory, give a member of another directory any right, or reach a
  host-scoped action;
- nothing an operator configures affects another cluster or any
  directory;
- a credential a cluster receives is valid on that cluster only;
- a cluster acts on a directory's records only for tenants admitted on
  both sides;
- a fleet can't change the keys of a directory it already registered.

## 4. Data model

Every table is marked **directory** or **cluster** (`TableId::scope()`).
Directory tables carry a `directory_id` key prefix, so one control
plane can host several directories (D27) without mixing them. New
tables: `directories`, `tenants`, `connectors`, `connector_secrets`,
`connector_sync`, `scim_tokens`, `federations`, `trusted_clusters`
(directory side); `trusted_directories`, `admissions`, `feed_state`,
`fleet_membership` (cluster side); `fleet_directories`, `fleet_tenants`,
`fleet_clusters`, `fleet_accounts` (each account's registry rights),
`fleet_claims`, `fleet_settings` (on a control plane that runs a fleet,
next to the fleet's own directory tables).

| Record | Scope | Contents |
|---|---|---|
| `Directory` (new) | directory | `id`, `name`, `issuer` (`https://<host>/d/<id>`), `owner_tenant`, signing key ids, `trust_domain` ([29-workload-identity.md](29-workload-identity.md) W13), `created_at`. |
| `Tenant` (new) | directory | `id`, `directory_id`, `slug` (`[a-z0-9-]{1,32}`, unique in the directory), `display_name`, `owns_directory`, `operator`, `suspended`, `self_tags` (D35), `domains` (assigned by the owner), `limits {projects, members, connectors}`, `created_at`. |
| `TrustedCluster` (new) | directory | per tenant opt-in: `tenant_id`, `cluster_id`, `endpoint`, `ca_fingerprint`, OIDC client registration, `admitted` (as the cluster reports it), `feed_revision`. |
| `TrustedDirectory` (new) | cluster | `directory_id`, `issuer`, `ca_fingerprint`, JWKS (from the feed), `max_staleness`, `feed_revision`, `last_sync`. |
| `Admission` (new) | cluster | `tenant_id`, `directory_id`, `cap` (D19), `labels` (the operator's, D35), `status` (`offered` \| `pending` \| `admitted` \| `suspended`), `source` (`offer` \| `fleet:<id>`), `by`, `at`. |
| `FleetMembership` (new) | cluster | `fleet_id`, registry endpoint, fleet key pin, `joined_at`, registry revision. At most one. |
| `FleetDirectory`, `FleetTenant`, `FleetCluster` (new) | fleet | each with `account_id` (the account tenant in the fleet's directory that registered it) and the claim's state; directory: `issuer`, key pin, CA pin, `registered_at`, `status`; tenant: `directory_id`, `tenant_id`, `slug`, kind (`user` \| `operator`), `fleet_labels`, `status`; cluster: `cluster_id`, `endpoint`, CA pin, operator tenant, published admission terms (which tenants it admits by policy, default cap), `status`. Public registration data only. |
| `Project` | directory | + `tenant_id` (immutable), `quotas: {cluster_id → quotas}`. Name unique per tenant. |
| `Credential` (guest) | directory | moves from cluster to directory, so a project's guest logins serve its VMs in every cluster. Key `(project_id, username)`. |
| `Vm`, `Disk`, `Network`, `Router` | cluster | + `tenant_id` (from the project, immutable). |
| `User` | directory | + `directory_id` (immutable), `managed_by`, `external_id`, `email`, `disabled_reason`. Tenant membership comes from links and teams (D3). |
| `Identity` | directory | `provider` becomes `conn:<connector_id>`, or `pam`/`unix` with the node in the subject (D23); old `oidc:<issuer>` rows are re-keyed at migration. |
| `Team`, `TeamMember` | directory | + `directory_id`, `managed_by`, `external_id`; `source: manual \| connector:<id>`. |
| `LinkRecord` | both | links on a `Tenant` or `Project` are directory records; links on a `Cluster` or `Host` are cluster records, and take members of the operator only. |
| `Token` | directory | `gxt_` personal and service-account tokens + `tenant_id` (service accounts), `clusters: [cluster_id]` (§7.4). |
| `Network`, `PciDevice` | cluster | + `tenant_grants: [tenant_id]`. |
| `AuditEntry` | both | + `directory`, `tenant` (actor's) and `target_tenant` (resource's). |
| `Connector` | directory | below. |

```json
{
  "id": "6c1e…", "directory_id": "…", "kind": "azure",
  "display_name": "Acme Entra ID",
  "enabled": true,
  "login": true,
  "provisioning": "scim",          // none | scim | pull
  "jit": false,
  "required_groups": ["glidex-users"],
  "require_mfa": true,
  "group_mode": "mapped",           // mapped | auto
  "group_teams": { "<group id or name>": "<team id>" },
  "token_max_days": 30,
  "settings": { "tenant_id": "…", "client_id": "…" },
  "secrets": { "client_secret": { "set": true, "updated_at": 1760000000 } },
  "cluster": null,                  // pam only: the co-hosted cluster (D23)
  "source": "api",                  // api | file
  "created_at": 1760000000
}
```

`settings` is validated per kind (§5). `secrets` are never returned,
only whether each is set and when.

## 5. Connector kinds

| Kind | Login | Provisioning | Attributes | Subject | Notes |
|---|---|---|---|---|---|
| `pam` | `glidex-authd` on the co-hosted cluster | JIT at login | `~/.ssh/*.pub` via authd | `<name>@<node>` | D23. |
| `ldap` | simple bind over LDAPS / StartTLS (never plain) | pull: users and groups by filter | `sshPublicKey`, `mail`, `displayName` | `entryUUID` / `objectGUID` | AD, FreeIPA, OpenLDAP, JumpCloud LDAP. Bind with the user's DN after a search with the service account; password never stored. |
| `oidc` | Authorization Code + PKCE; device grant for gxctl | JIT; optional SCIM | claims | `sub` | Generic: Keycloak, Okta, Authentik, Auth0, Dex, Zitadel. Today's `auth.oidc` behavior (11-security.md §5.4) unchanged. |
| `google` | OIDC preset (§5.1). Workspace: `hd` must be one of `settings.domains`; consumer accounts gated (D39) | Workspace: pull via the Admin SDK Directory API (domain-wide delegation, read-only scopes, T4); consumer: none | custom schema field for SSH keys (Workspace, T4) | `sub` | Google ID tokens carry no groups and no `amr`. |
| `azure` | OIDC preset (`…/<tid>/v2.0`); `tid` checked | SCIM (Entra provisioning) or pull via Microsoft Graph (delta) | — | `oid` (not the pairwise `sub`) | Group overage is resolved through Graph when pull is configured; otherwise the login is refused rather than mapping no groups. Later: not in T2 (§18). |
| `github` | OAuth 2.0 web and device flow (not OIDC) | pull: org members and teams via a GitHub App | public SSH keys | numeric user id | Login requires membership of `settings.org`, checked at every login and sync. Later: not in T2 (§18). |
| `jumpcloud` | OIDC preset | SCIM or LDAP | via LDAP `sshPublicKey` | `sub` | |
| `scim` | — (pair with a login connector via `login_connector`) | SCIM 2.0 push | — | SCIM `externalId` | For IdPs that provision by SCIM but log in through another connector. After T3, which puts `provisioning: scim` on the login connector itself. |

**Presets** are stored with their kind for the UI's fields and checks;
their code is `oidc` or OAuth 2.0 plus a short validation and
claim-mapping module. Adding one (Okta, OneLogin, Keycloak) is a
settings schema and a claim map.

### 5.1 Presets in T2

A preset fixes what the IdP fixes (endpoints, scopes, the subject
claim) and checks the rest. Each has a module under
`src/directory/presets/`, over the `oidc` code.

| Preset | `settings` | Fixed | Checks at login | MFA |
|---|---|---|---|---|
| `google` | `accounts` (`workspace` default \| `any`), `client_id`, `domains` (Workspace: one or more), `allowed_emails`, `device_client_id`, `trust_2sv` (Workspace) | issuer `https://accounts.google.com`, scopes `openid email profile` | Workspace: `hd` ∈ `domains` (the `hd=` request parameter is only a hint for Google's account chooser). Consumer: `email_verified`, then an invitation, `allowed_emails`, or an existing identity | `trust_2sv: true` (the operator says the Workspace domain enforces 2-step verification) makes every login count as MFA; otherwise none does. Consumer: none |
| `jumpcloud` | `client_id`, `groups_claim` (the name set under the app's *Include group attribute* in JumpCloud; default `memberOf`), `allowed_emails` | issuer `https://oauth.id.jumpcloud.com/`, scopes `openid email profile` | as `oidc`; an email the token says nothing about counts as verified (the organization sets its users' addresses), `email_verified: false` is believed | `amr`/`acr` as `oidc` |
| `oidc` | as today, plus `allowed_emails` (D76) and `trust_email` (D75) | — | as today; an email rule needs a verified address (D75) | `amr` `mfa`, or `acr` ∈ `mfa_acr_values` |

- **Two Google clients.** Google allows the device grant (gxctl) only
  for an OAuth client of type *TVs and Limited Input devices*. A
  `google` connector therefore has the browser's client (`client_id`,
  secret `client_secret`) and optionally a device client
  (`device_client_id`, secret `device_client_secret`). Without one,
  device login answers `400 device_flow_unsupported`.
- **A consumer connector that would admit anyone is refused** at
  create and update: `accounts: any` with `jit: true` needs a
  non-empty `allowed_emails`. Invitations work either way.
- **Where users land.** Neither consumer accounts nor Workspace ID
  tokens carry groups, so `group_teams` maps nothing for `google` until
  T4's pull sync. New users join `default_tenant`, or the invitation's
  tenant with its role.
- **Consent screen.** For Workspace, the OAuth client's user type
  *Internal* limits it to the organization on Google's side too. The
  wizard says so; glidex can't check it.
- `domains` and `allowed_emails` are compared case-insensitively.
  `domains` never holds a public mail domain.

**AWS.** IAM Identity Center offers SAML, not OIDC, to applications like
glidex (D30); AWS users log in through the IdP Identity Center itself
federates from. AWS *workload* identity (STS) is federation (§9).

**URLs** are per connector, on the directory:
`<issuer>/auth/c/<connector_id>/callback` and `<issuer>/scim/v2/c/<id>/`.

**Test.** `POST /connectors/{id}/test` checks discovery and JWKS, LDAP
bind with the service account, and Directory/Graph/GitHub API access,
per step. Never returns secrets or directory contents beyond counts.

## 6. Logging in at a directory

1. **Discover.** At a directory, `POST /auth/discover {hint}` with a
   tenant slug or an email address returns the tenant and its
   connectors, or `{connectors: []}` after the same delay. At a
   **cluster**, the same call looks the hint up in the domains its
   trusted directories have sent (§12) and names the directory to go
   to. Unknown hints reveal nothing.
2. **Login** through a connector of the directory. Each connector
   produces an `ExternalIdentity {connector_id, subject, email, name,
   groups, mfa}`. The common path then:
   - refuses if the connector is disabled;
   - looks up `(connector_id, subject)`;
   - if absent: takes the invitation the login brings (its secret, and
     a verified email equal to the invited one, §6.1), else binds to the
     user pre-added for this connector and verified email (D77, §6.3),
     else JIT-creates the user in the directory
     when `jit` and `required_groups`/domain/`allowed_emails` rules
     pass; refused otherwise (same error and timing as a wrong
     password);
   - refuses `require_mfa` connectors without `mfa`;
   - syncs managed team memberships from `groups` (D18);
   - creates a **directory session** (browser) or a refresh token
     (gxctl), with `auth_time` and `amr`.
3. The user then works in any tenant of the directory they are a
   member of (D3); the UI and gxctl ask which when there are several.

### 6.1 Invitations (D40)

`{id, tenant_id, email, role, connector_id, invited_by, created_at,
expires_at, secret_hash, taken_by?, taken_at?}`, a directory record.

- **Who.** Tenant admins (`tenant.members`) invite to their tenant with
  any role they may link; directory owners (`directory.tenants`) to any
  tenant of the directory, including the first `tenant-admin` at tenant
  creation (§11). Actions `readTenantInvitations` and
  `manageTenantInvitations`; creating one also takes `manageTenantMembers`,
  and `manageTenantBindings` unless the role is `member`.
- **Role.** `member` (membership only), `role.tenant-admin` or
  `role.tenant-auditor`.
- **Connector.** An enabled `oidc` or `google` one: their logins carry a
  verified email. Into the directory owner's or an operator's tenant,
  only through a connector D22 allows there (as if `jit` were off) that
  requires MFA, so an invitation can't get around D22.
- **The link.** Creating one answers its URL once:
  `<directory>/invite/<id>#<secret>`. The secret is in the fragment, so
  it never reaches a log or a `Referer`. The page (signed out) drops the
  fragment from the address, asks `POST /auth/invitation
  {invitation: "<id>.<secret>"}` what it is for (`404` unless the secret
  matches an open one), and starts the login with `POST
  /auth/c/{id}/start {invitation}`, which answers `{redirect}`. The
  invitation stays in the login's server-side state until its callback.
- **Taking it.** At the login's callback, the invitation is taken when
  its secret matches, it is open (not taken, revoked or expired), and
  the identity's verified email equals `email`. The identity then
  binds to a new user, or to the user it already has. The tenant link
  with `role` is added, and the user is created even with `jit: false`.
  An invitation is never taken by email alone: a login without its
  secret doesn't take it, so a known email can't claim another
  person's invitation.
- **Refusals** look like any refused login (`403 login_not_allowed`).
  The audit says why.
- **Lifetime.** 7 days, at most 30 when created. Revoking deletes it.
  Taken and expired ones stay listed for 30 days, then go.

A connector's own rules still apply: an invitation
through a Workspace `google` connector still needs `hd` ∈ `domains`.

### 6.2 Sign-in methods

A user is reached by its identities (D17), and may have **several**: a
local account, a Google account, a JumpCloud one. Each is a way to sign
in as that user, with the same roles; adding one never replaces another.
Without linking, one person signing in two ways is two users.

- **Adding one** is the user's own act, proving both: signed in, the user
  starts `POST /auth/link/c/{id}/start` (`manageOwnSignIns` on itself, a
  step-up action, so a stolen session can't add its thief's account) and
  signs in at the IdP. The login state carries "add to user X" and the session that
  started it; at the callback (the login state is this browser's, by its
  `Lax` cookie) that session must still be live and X's — its `Strict`
  cookie doesn't come back on the IdP's cross-site redirect — and the connector's
  rules apply as at a login (groups, MFA, `hd`). None is added through a
  provisioned connector, `provisioning: scim` or `pull` (`not_allowed`):
  its sign-ins are its managed users' (D41, D44), and a pull would adopt
  the user it was added to. The identity is added to
  X; it is refused if it is another user's (`taken`), a no-op if X's. The
  browser returns to the page with `?linked=<connector>` or
  `?link_error=taken|not_allowed|not_signed_in`.
- **Removing one:** the user's own with `manageOwnSignIns`, anyone's with
  `manageUsers`; never a user's last identity (`409 last_identity`), so
  nobody is locked out by accident, **unless the user is disabled** (it
  can't sign in anyway): then an administrator may take its last one, so
  that its person can add it to the user they really are (a Google login
  that made a second user before linking existed).
- **Passkeys** are sign-in methods too ([25-passkeys.md](25-passkeys.md)):
  identities of provider `passkey`, added only by their user.
- **Labels:** `pam` is a host account's password ("Local password"),
  `unix` the host's local socket ("Host socket": gxctl on the host, no
  password), `conn:<id>` a connector by its display name. An
  administrator's removal may also end the user's sessions
  (`end_sessions`). Sessions and tokens belong to the user, not the
  identity: without that, they stay valid until they expire or are
  revoked.
- `LinkIdentity` (an administrator naming `pam:`, `unix:` or
  `oidc:<issuer>` and a subject) stays for local accounts; a connector's
  identity is added only by its user signing in.

`Principal` gains `directory_id` and the acting `tenant_id`; Cedar's
`Auth` context gains `mfa: Bool`, so site policies can require MFA
(e.g. `forbid … host.cluster.critical unless context.auth.mfa`).

### 6.3 Pre-added users (D77)

- **Adding.** `CreateUser {display_name?, pending: {email, connector,
  tenant, role}}` (`POST /users`): `manageUsers` on the directory,
  `readTenant`, `manageTenantMembers` on the tenant, and
  `manageTenantBindings` unless the role is `member` (as
  `CreateInvitation`). It writes the `User` (`email`, `pending_login
  {connector, email}`, lower case), then its tenant membership
  (`added_by: "preadd:<admin>"`) and the role link; if those fail, the
  user is removed again. Refused: not an address, `identities` given, a
  connector that is unknown, disabled, not an OIDC kind, or one D22
  doesn't allow into the owner's or an operator's tenant (`400
  invalid`, as for invitations); a provisioned connector (`422
  connector_not_allowed`); an address outside the connector's
  `allowed_domains` (`422 email_not_allowed`); a pending login for that
  connector and address already (`409 already_exists`); a tenant the
  caller can't see (`404`).
- **Signing in.** In the common path (§6 step 2), for an identity the
  directory doesn't have yet and no invitation: a user of the connector's
  directory with `pending_login` equal to `{connector, verified email}`
  gets the identity, and its `pending_login` is cleared, in one write
  (`IdentityStore::take_pending_login`). It skips the allowlist and the
  connector's `default_tenant`: its administrator gave it its tenant. A disabled pre-added user is refused like any disabled
  user. `required_groups` and `require_mfa` still apply.
- **Showing.** Users with a `pending_login` are listed with
  *not signed in yet* and the connector. `UpdateUser` can't set
  `pending_login`; deleting the user removes it with the user.
- **gxctl.** `gxctl user add <email> --tenant T --connector C [--role R] [--name N]`;
  `user list` shows *not signed in yet*.
- **Web UI.** The Access page's **Add user** (email, tenant, role,
  connector), for `host.manageUsers`.

### 6.4 Members by email (D83)

- **Request.** `EntityRef` gets `email` (optional). `AddMember` and
  `AddBinding` on a tenant, and `AddProjectBinding`, take `{type:
  "User", email}` in place of an id; anything else that takes an
  `EntityRef` still needs an id.
- **Order.** The caller's right to add (`manageTenantMembers`,
  `manageTenantBindings`, `manageBindings`) is checked first; only then
  is the address resolved, in the tenant's directory (a project: the
  caller's).
- **Matches** (lower case): an `Identity` with `email` and
  `email_verified`; a provisioned user's `email`; a pre-added user's
  `pending_login.email`. Disabled users don't match.
- **Answers.** One user: added as by id; the audit entry names the user
  id, not the address. None: `400 invalid` "no user with that address in
  this directory", as an unknown id. Several: `409 ambiguous`, "give the
  user's id".
- **Verified addresses.** `Identity.email_verified` (absent: `false`).
  An IdP sign-in (§6 step 2) records the identity's address and whether
  the IdP verified it, at creation and, when either changed, at later
  sign-ins on the leader (IdP sign-ins run there, #245). Identities from
  before this have none verified until their user signs in again.
- **gxctl.** `user:<email>` wherever `user:<id>` names a member or a
  role holder (ids never hold `@`).
- **Web UI.** The member and role forms' text box takes a user id or an
  email. On a tenant, an address with no user offers an invitation to it
  (§6.1) instead.

## 7. Using a cluster

### 7.1 Browser

Each trusted directory registers the cluster as an OIDC client during
the handshake (§12).
1. A browser at a cluster's UI without a session discovers its
   directory (§6) and is sent there (Authorization Code + PKCE). A user
   with a directory session isn't asked again.
2. The cluster receives an ID token from that directory's issuer with
   `aud` = its cluster id, `sub` = the user, `sid`, `auth_time`, `amr`.
   It checks the signature against that directory's keys (from the
   feed), the audience, and that the user is in its replica, enabled,
   and a member of a tenant it admits.
3. It creates a **cluster session** (11-security.md §5.5: idle 30 min,
   absolute 12 h, bound to the directory and `sid`). Logout or
   revocation at the directory reaches the cluster on the feed and
   ends the session.

A browser can hold accounts in several directories at once (D71):

- **The picker.** The header's account menu and the Account page list
  the browser's accounts: each directory's name, the account's name,
  and whether it is signed in. Picking a signed-in account switches to
  it. Picking a signed-out directory opens that directory's login: its
  `/login/<directory>` page, or a trusted directory's "Sign in with"
  flow.
- **The endpoints** (`/auth/accounts`, public: they work without an
  active session, and writes need the request's `Origin`):

  | Endpoint | What it does |
  |---|---|
  | `GET /auth/accounts` | Lists the active account and the others: `{directory, directory_name, user_name?, signed_in, active}`. |
  | `POST /auth/accounts/switch {directory}` | Makes that directory's live session active; answers the new CSRF value. |
  | `POST /auth/accounts/add` | Moves the active session into `gx_accounts` and clears `gx_session`; the browser then logs in as usual. |
  | `POST /auth/accounts/remove {directory}` | Ends that directory's session (and the directory chains it approved) and drops it from the list. |
  | `POST /auth/accounts/logout-all` | Ends every session the browser holds and clears both cookies. |

- **One per directory.** A login to a directory already listed replaces
  that entry, and the session it held is ended. When the list is full,
  adding is refused until one is removed.
- **Switching is not a login.** Each session keeps its own idle and
  absolute limits, step-up time and MFA. The audit log records a switch
  as `switchAccount` by the account switched to, and names no other
  account.
- **Tabs.** A switch changes the account for every tab. A tab whose
  CSRF value no longer matches reloads.

### 7.2 gxctl

`gxctl auth login --directory <url> [--tenant <slug>]` runs the device
grant (OIDC presets, GitHub) or the password flow (LDAP) at the
directory and keeps a **refresh token** for it. Before calling a
cluster, gxctl gets an **access token** for it from the directory: a JWT
with `aud` = the cluster id and the claims of §7.1, valid
`access_token_ttl` (default 1 h). The cluster verifies it offline. The
directory lists the clusters the tenant has opted into, with their
endpoints and pins, so one login reaches all of them
([17-gxctl-auth.md](17-gxctl-auth.md): profiles gain `directory`).

### 7.3 Why audience-bound

A cluster receives only credentials addressed to it, and a directory
accepts only credentials addressed to itself. A cluster can't replay
what it receives to another cluster or to any directory; refresh tokens
never leave the client and the directory.

### 7.4 API tokens

Personal and service-account tokens (`gxt_`) are directory records
valid on the clusters they list (`clusters`, default the one they were
created for; several, or `all` the tenant's, must be asked for). Their
hashes are in the feeds of those clusters only, so a cluster verifies
them offline. A token listing several clusters can be replayed between
them by a compromised one: the reason the default is one.

### 7.5 Cluster-local credentials

Peer identity on `api.sock` and PAM logins (D23) stay on their cluster.
Root and `glidex-admin` resolve to the operator tenant (break-glass,
11-security.md §5.2, 14-clustering.md D14 unchanged).

### 7.6 Partitions (D13)

| Lost | Still works | Stops |
|---|---|---|
| Cluster ↔ a directory | Running VMs, all project operations of its users; cluster sessions until they end; access tokens until `exp`; API tokens; cluster-local credentials | New cluster sessions for that directory's users, feed updates |
| Past that directory's `max_staleness` | Cluster-local credentials, running VMs, other directories' users | That directory's credentials on this cluster |
| User ↔ their directory | Credentials the user already holds | New logins and new access tokens |

One directory's outage affects only its users. Responses carry
`X-Glidex-Directory-Lag` when the caller's directory replica is behind.

## 8. Provisioning (at the directory)

### 8.1 SCIM 2.0 (push)

- **Where.** `/scim/v2/c/<connector_id>/` on the API listener, and on
  the web UI's `/api` (`https://<ui host>/api/scim/v2/c/<id>/`), TLS
  only. The IdP calls it from its own network, so the URL must be
  reachable from there (a public name, a reverse proxy, or a tunnel such
  as Tailscale Funnel); glidex doesn't open anything itself.
- **Who.** A bearer token `gxs_<base62>` minted by `POST
  /connectors/{id}/scim-tokens` (`manageConnectors`, step-up; shown
  once, SHA-256 stored, expiry 1–365 days, default 180, several at once
  for rotation). It authorizes exactly this connector's SCIM endpoints
  and is not a Cedar principal. A wrong, expired or revoked token, or
  another connector's, is `401` with the same body. A disabled
  connector, or one whose `provisioning` isn't `scim`, answers `403`.
- **Connector.** `provisioning: none | scim | pull` (pull: §8.2). With `scim`,
  logins follow D41, and `jit` and invitations don't apply.
  `default_tenant` is where new managed users become members. Tokens
  are not clamped to `token_max_days` (D20 clamps connectors without
  provisioning).
- **Resources.** `/Users` and `/Groups` with `GET` (by id; list with
  `startIndex`/`count`, pages ≤ 200, and filters `userName eq`,
  `externalId eq`, `emails eq` / `emails.value eq`, `displayName eq`; groups by `displayName eq` and `externalId eq`;
  any other filter is `400 invalidFilter`), `POST`, `PUT`, `PATCH`,
  `DELETE`; `/ServiceProviderConfig`, `/Schemas`, `/ResourceTypes`. No
  bulk, sort, ETags or `/Me`. Errors are SCIM error bodies (RFC 7644
  §3.12). `POST` of a `userName` the connector already has is `409
  uniqueness`.
- **PATCH.** `add`, `replace` and `remove`, with or without `path`, as
  Entra, Okta and JumpCloud send them: `active` (also Entra's `"False"`
  string), `userName`, `externalId`, `displayName`, `name.givenName` /
  `name.familyName`, `emails[type eq "work"].value`; groups' `members`
  (`add`, `remove` with `members[value eq "<id>"]`, `replace`) and
  `displayName`. Unknown attributes are ignored.
- **Users.** `displayName`, else `name.formatted`, else given and family
  names, else `userName`, is the display name. The primary (else the
  first, else `work`) email is the user's email. Removal follows D42.
  Groups follow D43.
- **Writes.** Each request is one write: a user and its memberships
  together; disabling also revokes sessions and tokens in it (D20).
  Every write is audited as `system:scim:<connector_id>`, with the SCIM
  ids, never tokens.
- **Limits.** 20 requests/s per connector (`429` with `Retry-After`),
  1 MiB bodies (`413`), the directory's limits as `400` SCIM errors.

### 8.2 Pull sync

T4 pulls from **Google Workspace** (`google` connectors with `accounts:
workspace`). LDAP, Microsoft Graph and GitHub sources are later (T4b,
§18); they reuse the same runs.

- **Connector.** `provisioning: pull`. `sync`: `interval_minutes`
  (default 15, at least 5), `max_disable` (a percentage of the managed
  users, default 10; a run may always disable up to 5). Google's:
  `sync.admin_email` and `sync.groups` (group emails, 1–50), and the
  secret `service_account_key` (D47). With `pull`, logins follow D44:
  `jit` is off, invitations don't apply, `required_groups` still can.
- **Runs.** A task on the directory host's leader (a standalone host:
  the host) runs each pulled connector every `interval_minutes`, and at
  once on `POST /connectors/{id}/sync`. A run reads everything first:
  - the members of each group in `sync.groups`, nested ones included
    (`groups/{key}/members?includeDerivedMembership=true`, users only);
  - those users (`users/{id}`): `id`, `primaryEmail`, `name`,
    `suspended`, `archived`, and the SSH key field when one is set
    (§5).
  Then it diffs that against the connector's managed users and teams,
  checks D46, and applies the changes in writes of at most 500.
- **What it changes.** Users: made (or adopted, D44), their name and
  email updated, disabled and enabled (D45). Teams: each group in
  `sync.groups` is a team as D43 says (`group_mode: auto`: the team of
  the group's id, named after the group; `mapped`: `group_teams` by the
  group's email or name), with its members as the connector's
  memberships. New users join `default_tenant`.
- **Status** (`connector_sync`, per connector): the last run's start
  and end, `ok` / `failed` / `blocked`, what it changed (counts), its
  error (Google's message, never a token), and for `blocked` the users
  it would disable. `GET /connectors/{id}` carries it; `POST
  /connectors/{id}/sync` answers the run's status (`{confirm: true}`
  runs once without the stop, D46). Every applied change is audited as
  `system:sync:<connector_id>`.
- **Google's API.** A JWT signed with the key (RS256: `iss` the service
  account, `sub` `sync.admin_email`, the two scopes) is exchanged at
  `https://oauth2.googleapis.com/token` (RFC 7523); the access token is
  reused until shortly before it expires. Requests go to
  `https://admin.googleapis.com/admin/directory/v1/`, pages of 200,
  retried with backoff on `429` and `5xx` within the run. `POST
  /connectors/{id}/test` adds the steps "token" and "group" (each named
  group can be read).

### 8.3 Ownership of fields

A managed user's display name, email, `external_id` and disabled state
belong to its connector: manual edits return `409
managed_by_connector`, and so does deleting a managed user that is
still enabled (disable it at the IdP first). One exception: an
administrator may **disable** a managed user, as an emergency stop that
doesn't wait for the IdP (`disabled_reason: admin`). SCIM's `active:
true` doesn't undo it (D42); only an administrator enables the user
again. A managed team's name and
its connector memberships are the connector's too. Links and manual team memberships stay the
directory's. Deleting a connector disables its users (default) or
detaches them.

## 9. Workload federation (at the directory)

A tenant trusts a CI or workload issuer: a job that has a JWT from it
trades it for a short-lived glidex token, and stores no glidex secret.
T5 implements kind `jwt`; `aws` (a presigned `sts:GetCallerIdentity`)
is later.

```json
{
  "id": "gh-infra", "tenant_id": "…", "kind": "jwt",
  "display_name": "GitHub Actions",
  "issuer": "https://token.actions.githubusercontent.com",
  "audience": "glidex",
  "enabled": true,
  "rules": [
    { "match": { "repository": "acme/infra", "ref": "refs/heads/main" },
      "service_account": "<token id>", "ttl_secs": 900 }
  ]
}
```

- **Federations** (D51): per tenant, `GET/POST /tenants/{id}/federations`,
  `GET/PATCH/DELETE …/{federation}` (`FederationService` on both
  transports), gxctl `federation list|add|update|remove`, and a card on
  the tenant's page. `issuer` is `https`; it is read at once (discovery,
  JWKS) and refused if it can't be. Only public addresses are read:
  the issuer's and the JWKS's host names resolve to public addresses
  only, on every connection, and a URL naming a loopback, private,
  link-local or unique-local address is refused, so a tenant
  administrator can't make the control plane fetch from its own host or
  network. `auth.federation.allow_private_issuers` lifts this, for an
  issuer on the site's own network and for test mocks (plain HTTP on the
  loopback). Rules follow D50; their service accounts must be in the tenant's
  projects. At most 20 federations per tenant, 50 rules each.
- **Exchange** (RFC 8693's shape): `POST /auth/exchange`, public, form
  or JSON:
  `grant_type=urn:ietf:params:oauth:grant-type:token-exchange`,
  `subject_token=<the JWT>`,
  `subject_token_type=urn:ietf:params:oauth:token-type:jwt`, and
  `federation=<tenant slug>/<federation id>` (which federation to try,
  so one issuer can serve several tenants). It answers `{access_token,
  issued_token_type: "urn:ietf:params:oauth:token-type:access_token",
  token_type: "Bearer", expires_in}`, and errors as RFC 6749 does
  (`400 invalid_request`, `400 invalid_grant`). 30 exchanges a minute
  per federation.
- **The token** (D48): a `gxt_` secret kept by its hash in
  `federated_tokens` (not an API token record), with the federation,
  the rule's fingerprint, the service account and the external subject
  (`sub`, and `repository` / `ref` / `environment` / `project_path` /
  `workflow` when present). It authenticates as the service account
  while it lives and the service account, the federation (enabled) and
  that rule still exist; there is nothing else to revoke. Audit entries
  name the service account's token and the federated token's id.
- **Audit:** every exchange, granted or not, as `system:federation:<id>`
  with the external subject and claims it matched on, never the JWT.

## 10. Authorization (11-security.md §7)

### 10.1 Schema

```cedarschema
namespace Glidex {
  type Auth = {
    method: String, transport: String, age_secs: Long,
    source_ip?: ipaddr, mfa: Bool,
  };
  // Every request is decided by one control plane, for one cluster or
  // one directory; `cluster` is set on clusters, `directory` on directories.
  type Ctx = { auth: Auth, cluster?: Cluster, directory?: Directory };
  type ProjectCtx = { auth: Auth, cluster?: Cluster, directory?: Directory, project: Project };
  type NetworkCtx = { auth: Auth, cluster?: Cluster, directory?: Directory, network: Network };

  entity Fleet { owner: Tenant };
  entity Directory { owner: Tenant };
  // Labels by provenance (D35); `fleets` and `operator_labels` as this
  // cluster knows them.
  entity Tenant in [Directory] {
    directory: Directory, owns_directory: Bool, operator: Bool,
    suspended: Bool, clusters: Set<Cluster>, fleets: Set<Fleet>,
    self_tags: Set<String>, fleet_labels: Set<String>, operator_labels: Set<String>,
  };
  entity Cluster { operator: Tenant, admitted: Set<Tenant>, fleet?: Fleet };
  entity Host in [Cluster];
  // Membership: a user or team is `in` each tenant it belongs to (D3).
  entity Team in [Tenant, Directory] { directory: Directory };
  entity User in [Team, Tenant, Directory] { disabled: Bool, directory: Directory };
  entity Token in [Tenant] { owner?: User, expired: Bool, tenant?: Tenant };
  entity Connector in [Directory] { directory: Directory };
  entity Project in [Tenant] { tenant: Tenant };
  entity Credential in [Project] { tenant: Tenant, project: Project };
  // What runs somewhere is in its project and in its cluster (D6).
  entity Vm in [Project, Cluster] { tenant: Tenant, project: Project, cluster: Cluster };
  entity Disk in [Project, Cluster] { tenant: Tenant, project: Project, cluster: Cluster };
  entity Network in [Cluster, Project] {
    tenant?: Tenant, project?: Project, all_projects: Bool, grants: Set<Project>,
    tenant_grants: Set<Tenant>, shares: Set<Project>,
  };
  entity PciDevice in [Host] { grants: Set<Project>, tenant_grants: Set<Tenant> };

  // Marker groups: every concrete action is in exactly one of these
  // (route-coverage test).
  action "tenant-scoped";
  action "host-scoped";
  action "directory-scoped";
  action "shared";

  // Directory roles, linked on a Directory.
  action "role.directory-admin";
  action "role.directory-auditor" in ["role.directory-admin"];
  action "directory.read" in ["role.directory-auditor", "directory-scoped"];
  action "directory.tenants", "directory.connectors", "directory.users", "directory.policy"
    in ["role.directory-admin", "directory-scoped", "step-up"];

  // Tenant roles, linked on a Tenant.
  action "role.tenant-admin";
  action "role.tenant-auditor" in ["role.tenant-admin"];
  action "role.owner" in ["role.tenant-admin", "role.system-admin"];
  action "role.viewer" in ["role.operator", "role.auditor", "role.tenant-auditor"];
  action "tenant.read", "tenant.audit", "tenant.usage" in ["role.tenant-auditor", "tenant-scoped"];
  action "tenant.members", "tenant.projects", "tenant.clusters" in ["role.tenant-admin", "tenant-scoped"];
  action "tenant.federations" in ["role.tenant-admin", "tenant-scoped", "step-up"];

  // Cluster roles (auditor, image-admin, net-admin, system-admin), linked
  // on a Cluster or Host, keep their groups and gain the host-scoped marker.
  action "cluster.admissions", "cluster.trust" in ["role.system-admin", "host-scoped", "step-up"];

  // Admission by policy in a fleet (D34): the tenant is the principal.
  action admitTenant
    appliesTo { principal: [Tenant], resource: [Cluster], context: Ctx };

  // The registry (D38). Registrations are resources of the account
  // (a tenant of the fleet's directory) that made them, so the tenant
  // boundary keeps accounts apart; fleet admins are members of the
  // directory's owner tenant and reach them as owners do (D15).
  entity Registration in [Tenant] { tenant: Tenant, kind: String };
  action "role.fleet-admin";
  action "fleet.registry" in ["role.fleet-admin", "directory-scoped", "step-up"];
  action "role.account-admin" in ["role.tenant-admin"];
  action "account.register" in ["role.account-admin", "tenant-scoped"];

  // Every allocation on a cluster (compound request, §10.4).
  action useCluster in ["shared"]
    appliesTo { principal: [User, Token], resource: [Cluster], context: ProjectCtx };

  // Existing groups gain a marker: vm.*, disk.*, credential.*, network.use,
  // project.members … in "tenant-scoped"; host.*, image.manage, policy.*,
  // quota.exceed, node.drain in "host-scoped"; readImage, readNetwork,
  // useNetwork, usePciDevice in "shared". system.identity, system.projects
  // are replaced by the directory and tenant groups above.
}
```

How links reach:
- a project role covers the project's credentials and its VMs and disks
  **in every cluster** (`Vm in [Project, …]`);
- a tenant role covers all the tenant's projects;
- a cluster role covers that cluster's hosts and what **runs on it**
  (`Vm in [… , Cluster]`), of every tenant, but no `Project` or
  `Credential` record;
- a directory role covers that directory's directory-scoped actions.

### 10.2 Base policies (added)

```cedar
// D1, D15: a tenant's resources are its members'; the directory owner
// may be linked in; an operator reaches what runs on its cluster.
// `context.tenant` is the tenant owning the resource, which the control
// plane fills in for every request (a request has one resource).
@id("base.tenant-boundary")
forbid (principal, action in Glidex::Action::"tenant-scoped", resource)
unless {
  context has tenant && (
    principal in context.tenant ||
    principal in context.tenant.directory.owner ||
    (context has cluster && principal in context.cluster.operator && resource in context.cluster))
};

// D4: a cluster's hosts belong to its operator.
@id("base.host-operator")
forbid (principal, action in Glidex::Action::"host-scoped", resource)
unless { context has cluster && principal in context.cluster.operator };

// D7: a directory belongs to its owner.
@id("base.directory-owner")
forbid (principal, action in Glidex::Action::"directory-scoped", resource)
unless { context has directory && principal in context.directory.owner };

// D9: admitted by the operator and opted in by the tenant.
@id("base.admission")
forbid (principal, action == Glidex::Action::"useCluster", resource)
unless {
  resource.admitted.contains(context.project.tenant) &&
  context.project.tenant.clusters.contains(resource)
};
// Who may allocate is decided by createVm & co.; this only checks the place.
@id("base.cluster-use")
permit (principal, action == Glidex::Action::"useCluster", resource);

// D34: a fleet admission policy admits only tenants registered in the
// cluster's fleet; offers (§12.1) don't go through admitTenant.
@id("base.admit-from-fleet")
forbid (principal, action == Glidex::Action::"admitTenant", resource)
unless { resource has fleet && principal.fleets.contains(resource.fleet) };

// A suspended tenant's resources can't be acted on by its members.
@id("base.tenant-suspended")
forbid (principal, action in Glidex::Action::"tenant-scoped", resource)
when { context has tenant && context.tenant.suspended && principal in context.tenant };

// D25: project networks are shared within one tenant only.
@id("base.share-same-tenant")
forbid (principal, action == Glidex::Action::"offerNetworkShare", resource)
when { resource has project && resource.project.tenant != context.project.tenant };
```

`base.network-grant` gains `|| resource.tenant_grants.contains(context.project.tenant)`,
and `base.pci-grant` the same. An operator narrows admission with site
policies, e.g.

```cedar
// The shipped fleet template (D34), enabled with `gxctl fleet join --admit open`.
@id("fleet.open")
permit (principal, action == Glidex::Action::"admitTenant", resource)
when { !principal.operator };

// Only tenants the fleet has verified, and that the operator marked as
// teaching, may allocate here.
@id("site.verified-teaching")
forbid (principal, action == Glidex::Action::"useCluster", resource)
unless {
  context.project.tenant.fleet_labels.contains("verified") &&
  context.project.tenant.operator_labels.contains("teaching")
};
```

A policy that uses `self_tags` trusts the tenant's own directory; one
that uses `fleet_labels` trusts the fleet; `operator_labels` trust only
the operator itself (D35).

### 10.3 Rules kept in code

- **Link boundary.** A link on a `Tenant` or `Project` takes a principal
  of the same directory that is a member of the tenant or of the
  directory's owner tenant (D15). A link on a `Cluster` or `Host` takes
  a member of the cluster's operator. A link on a `Directory` takes a
  member of its owner. Checked where the link is written.
- **Directory of the principal.** A cluster resolves a credential to a
  principal only through the directory that issued it, and refuses a
  principal of a directory it doesn't trust.
- **Caps and project quotas** (D19), next to `tenancy.rs::overruns`.
- **Names** (D24), in the transaction of the create.
- **Entities per request** include the principal with its teams and
  tenants, the deciding `Cluster` or `Directory`, and the resource's
  tenant, project and cluster. A missing entity fails closed.

### 10.4 Compound requests (11-security.md §7.4)

Every create of a VM, disk, network or router on a cluster adds
`useCluster` on that `Cluster` with the project in the context; so does
a start. A suspended admission refuses creates and starts, not stops or
deletes.

### 10.5 Roles

| Role | Link resource | Includes |
|---|---|---|
| project roles (`viewer` … `owner`) | project | unchanged; cover the project in every cluster |
| `tenant-auditor` | tenant | `viewer` in every project, `tenant.read`, `tenant.audit`, `tenant.usage` |
| `tenant-admin` | tenant | `owner` in every project, `tenant-auditor`, `tenant.members`, `tenant.projects`, `tenant.clusters`, `tenant.federations` |
| cluster roles (`auditor`, `image-admin`, `net-admin`, `system-admin`) | cluster / host | unchanged, for that cluster; `system-admin` adds `cluster.admissions`, `cluster.trust` and its site policies; operator members only (D4) |
| `directory-auditor` | directory | `directory.read` |
| `fleet-admin` | fleet | `fleet.registry`: accounts and their registry rights, approving and suspending registrations, `fleet_labels`, the fleet's settings; members of the fleet directory's owner tenant only |
| `account-admin` | account (a tenant of the fleet's directory) | `account.register` (create registrations and claim codes, within the account's rights), members, the account's connector; `tenant-admin` of the account |
| `directory-admin` | directory | `directory-auditor` (which reads every tenant of the directory, its members and bindings), `directory.tenants` (tenants, operator flags, self tags, domains, a tenant's members and bindings so its first admin can be named, fleet registrations), `directory.connectors`, `directory.users`, `directory.policy`; owner members only (D7); given and removed on the directory (D101) |

## 11. Operators, directory owners and tenants

**An operator** owns, through cluster roles, on each of its clusters:

| Area | Actions (unchanged names) |
|---|---|
| Cluster membership | init, join and rejoin tokens, remove, forget, purge, drain, detach, imports, CA rotation, snapshots |
| Host networking | OVS install, DPDK, bridges, uplinks, node-scope networks, OVN and the edge router |
| Devices | PCI/VFIO grants. GPUs, DPUs and other accelerators: later (§20, [22-host-topology.md](22-host-topology.md)). |
| Images | the cluster's image library |
| Trust and admission | which directories it trusts and which of their tenants it admits, with caps and its own labels (`cluster.trust`, `cluster.admissions`); its fleet, its admission policies there, moving to another fleet (D34, D37); `max_staleness` per directory |
| Policy | its site policies; audit and usage of what runs on it; support access to it (D15) |

**A directory owner** owns, through directory roles, in its directory:
tenants (*create* `{slug, display_name, domains, self_tags, operator}`,
optionally with a first `tenant-admin` invitation (§6.1); *suspend*/*resume*,
delivered to every cluster by its feed; *delete*, refused while a
cluster reports resources of the tenant), connectors, users, teams,
domains, self tags, its site policies, and its registrations in
fleets (D36).

**A fleet operator** owns the fleet's directory and, through
`fleet-admin`, the registry: accounts and what each may register,
approving or suspending registrations, `fleet_labels`, the fleet's
settings. It has no rights on any registered directory or cluster.

**A fleet user** is a member of an account in the fleet's directory,
usually a tenant admin or a cluster operator of that organization. With
`account-admin` it registers the organization's directories, tenants
and clusters and manages the account's members.

**A tenant admin** owns its projects (with per-cluster quotas), members,
links, opt-ins and federations, and sees every admission, delegated
link and operator support action affecting it.

### 11.1 Self-service tenants (D78–D82)

A directory can let its own users create tenants, for example a
university where anyone may start a lab, with resources from a default
cap and an open pool, and IT granting more to some labs. Everything is
off until the directory's administrators and the cluster's operator turn
it on; each side has its own settings.

**The directory's settings** (`Directory.settings`, set by its
administrators: `UpdateDirectorySettings`, `PUT /directory/settings`,
action `updateDirectorySettings` in `directory.tenants`; audited):

| Setting | Default | Meaning |
|---|---|---|
| `self_service.enabled` | `false` | Users may create tenants (D78). Turning it off stops new ones; existing tenants stay. |
| `self_service.creators` | `all` | `all`: every user of the directory. Or a list of the directory's teams (ids or names), for example a team synced from a Google group (D44): only their members. |
| `self_service.max_per_user` | `3` | Tenants one user may have created and not deleted, pending ones included. `0` to `100`. |
| `self_service.max_total` | none | Self-service tenants in the directory, in all. |
| `self_service.approval_required` | `false` | `false`: the tenant is active at once. `true`: it is created **pending** until a directory administrator approves it (`approveTenant`, D78). |
| `self_service.slug_prefix` | `""` | Prepended to the slug a user picks (`lab-`), so self-service tenants are told apart and can't take names IT keeps. |
| `self_service.admins_may_delete` | `true` | The tenant's admins may delete it themselves once it holds nothing (`deleteOwnTenant`). Off: only directory administrators delete. |
| `self_service.auto_create` | `false` | A user who may create tenants and is a member of none gets one at their first sign-in (D82). |
| `tenant_label` | `{"singular": "Tenant", "plural": "Tenants"}` | What the web UI calls a tenant for this directory's users (D81), such as `Lab`/`Labs`. 1–24 characters each. |

**The cluster's settings**, per directory the cluster hosts
(`AutoAdmission`, replicated; `GET /admissions/auto` (`listAdmissions`),
`PUT/DELETE /admissions/auto/{directory}` (`manageAdmissions`: step-up,
audited)):

| Setting | Default | Meaning |
|---|---|---|
| `mode` | off (no record) | Absent: new tenants wait for the operator, as today. `self_service`: a self-service tenant is admitted when it becomes active. `all`: every new user tenant of the directory is (never an operator or owner tenant). |
| `cap` | required unless `off` | The **default cap** of those admissions (`Quotas`, `devices.<pool>` included). |
| `follow_default` | `true` | An admission made this way follows later changes to `cap`, until the operator sets that tenant's cap by hand (D79). |
| `labels` | `[]` | `operator_labels` put on those admissions (D35). Not built: admissions carry no labels yet. |

And in `control-plane.json`, with the other grants: a `pci.allow`
entry with `"tenants": ["*"]` grants a pool to every tenant admitted on
the cluster, an **open pool** (D80). `quotas.default` stays what each
new project gets, inside its tenant's cap.

**Creating one.** `CreateTenant` (`POST /tenants`, `gxctl tenant
create`) as today. A caller who passes `createTenant` (a directory
administrator) creates any tenant, as today. Anyone else goes through
`createOwnTenant` on the `Directory`, in the `shared` marker group,
which only `base.self-service-tenant` permits:

```cedar
@id("base.self-service-tenant")
permit (principal, action == Glidex::Action::"createOwnTenant", resource)
when {
  resource.self_service && (
    (principal is Glidex::User &&
      (resource.self_service_all || principal in resource.self_service_teams)) ||
    (principal is Glidex::Token && principal has owner &&
      (resource.self_service_all || principal.owner in resource.self_service_teams)))
};
```

The resource is always the caller's own directory (D58), so a user of
another directory never matches; a personal token acts as its owner.

Site policies can narrow it (`forbid` for a team, an hour, a label);
they can't open it to anyone the base policy leaves out. In code, the
request then:

1. takes only `slug` and `display_name`: never `operator`, owner or
   domains (`400` otherwise); the slug gets `slug_prefix` unless it
   starts with it;
2. checks the limits (`409 tenant_limit`; the audit entry's `limit` is
   `per_user` or `total`), counting tenants with `created_by` the caller;
3. creates the tenant with `self_service: true`, `created_by`, and
   `pending` under `approval_required`, with the caller a listed member,
   in one write; then links the caller as its `tenant-admin` (the
   tenant is deleted again if that fails);
4. when active, admits it on the cluster by `AutoAdmission` (D79).

Only users who signed in through one of the directory's connectors
create tenants: not service accounts, federated workloads, API tokens
of another tenant, personal tokens narrowed to some roles (they
wouldn't carry the new tenant's admin role), or break-glass (`base.break-glass` passes it, but
there is no user to count).

**At sign-in (D82).** With `auto_create` on, a sign-in through one of
the directory's connectors (OIDC, Google, PAM; browser or gxctl) of a
user who is a member of no tenant, other than the connector's
`default_tenant`, and has never had one made this way, creates one as
the user (`createOwnTenant`, the steps above). The slug is
`slug_prefix` and the address before `@` (or the display name), lower
case, other characters as `-`, cut to fit, with `-2`, `-3`… when taken;
the display name is *&lt;display name&gt;'s &lt;label&gt;*. The audit
entry is `createOwnTenant` with `auto: true`. A refusal (a limit, a
site `forbid`) or an error leaves the sign-in as it was.

**Pending tenants.** A pending tenant is listed to its creator and to
the directory's administrators (Tenants, *Pending*); its members can't
create projects (`403 tenant_pending`). `approveTenant` (`POST
/tenants/{id}/approve`, `directory.tenants`) makes it active and
triggers automatic admission; deleting it is refusing it.

**Afterwards.** A self-service tenant is a tenant: its admins manage
members, teams, projects and quotas, tenant pools and federations (D14),
and the directory's administrators can do what they can for any tenant
(suspend, delete, delegate, D15). The operator can change its cap,
suspend or end its admission. The Tenants page marks self-service
tenants, their creator, and those left with no `tenant-admin` (the
creator disabled or removed, D20), so an administrator can add one.
Deleting a tenant still needs it empty on every cluster (`409
tenant_in_use`); it frees its creator's slot.

**Display label (D81).** `tenant_label` is read with the directory's
public settings (`WhoAmI`, `GET /auth/whoami`: `tenant_label` and
`tenant_label_plural`), and the web UI uses it
wherever it names a tenant to a user: the header's picker, *Create
Lab*, *Lab members*, the Tenants page's title. The API, gxctl, audit,
errors and the docs keep saying *tenant*.

**What a user sees.** `WhoAmI` gains `self_service: {allowed,
remaining, approval}`, so the UI shows **Create &lt;label&gt;** only to
those who may, and says how many they have left.

**Settled** (2026-11-02): approval defaults to `none`; the per-user
limit counts tenants by creator; a tenant's admins may delete it once
empty (`admins_may_delete`, on by default); admissions follow the
default cap until set by hand; gxctl keeps saying *tenant*.

## 12. Trust between directories and clusters

Trust is always pairwise: a cluster holds a pin for each directory it
trusts, and a directory a pin and an OIDC client for each cluster its
tenants use. It is established either by an offer (§12.1), with no
fleet involved, or through a fleet (§12.2), which supplies the pins
from its registry. Everything after that (feeds, tokens, partitions) is
the same.

### 12.1 Offers and the handshake (D8)

1. The operator offers admission: `gxctl admission offer --tenant <slug>
   --directory <issuer> --cap …` on its cluster
   (`cluster.admissions`, step-up). The cluster records an `offered`
   admission and prints an **offer token**: cluster id, API endpoint,
   the cluster CA's fingerprint, the tenant and directory it is for, a
   one-time secret, expiry (7 days).
2. The tenant's admin redeems it at the directory: `gxctl tenant opt-in
   --offer <token>` (`tenant.clusters`, step-up). The directory checks the
   token is for this tenant, connects to the cluster's endpoint pinning
   the fingerprint, and proves the one-time secret in a request signed
   with its own key (D63, D65). The cluster pins the directory's keys, issuer and
   certificate,
   stores the `TrustedDirectory`, and marks the admission `admitted`.
   The directory registers the cluster as an OIDC client, records the
   `TrustedCluster` opt-in, and starts the feed.
3. Either side ends it: the operator removes the admission (no new
   allocations; existing resources stay until the tenant deletes them
   or the operator does, with notice), or the tenant opts out (same,
   from its side). A directory with no admitted tenant left on a
   cluster stops feeding it, and the cluster forgets its records.

**The feed (D12).** For each cluster it has opted-in tenants on, a
directory serves `/d/<id>/feed/v1`, its requests signed by the cluster's key (D63): its write sets that touch
records of those tenants, in revision order, **filtered for that
cluster**: the tenants, their projects and guest credentials, their
members (id, display name, disabled) and teams, their links, the token
hashes valid on that cluster, revocations, domains, and the directory's
public keys. The cluster applies each batch in one write and keeps the
revision in `feed_state`; one too far behind gets a filtered snapshot.
The cluster reports admissions and the resources it holds per tenant on
the same channel. Connector secrets are never in a feed (D21).

**Directory writes** are made at the directory with the caller's own
credential; the UI on a cluster links to the directory's pages for
them, and gxctl calls the directory. The cluster that served the page
is never in that path.

**An operator's own directory.** A cluster trusts its operator's
directory the same way, through a handshake made when the operator
tenant takes over the cluster (`gxctl cluster set-operator`, by
break-glass or by the current operator), so operator staff log in with
their organization's IdP.

**Losing a directory.** A directory host is a Raft cluster, so losing a
node changes nothing. Losing all of it affects only that directory's
users (§7.6). A directory can keep a **standby**: another control plane
it streams its full contents to (connector secrets excepted, re-entered
after a promote); `gxctl directory promote` there serves the directory
under a new **epoch** at the same issuer name, and clusters accept the
new keys only with the epoch the old directory's last feed announced.

**Not across clusters or directories:** Raft, L2 networks, disks, VM
placement, caps, site policies, image libraries.

### 12.2 Fleets (D33–D37)

**Running a fleet.** A fleet is a role of a glidex control plane, like a
directory (it can share a host with directories and clusters). It has
its own URL, signing key and **directory** (D38). The directory's owner
tenant is the fleet operator's, and its members are the fleet admins;
every other tenant of that directory is an **account**. Fleet admins
and fleet users log in there like at any directory (§6), through the
connectors the fleet admins enable, including an account's own IdP. The
registry is small and public to the fleet's members; it is served to
them as a signed feed, like a directory's.

**Accounts.** A fleet admin creates an account for an organization
(`gxctl fleet account create`), sets what it may register (directories,
user tenants, operator tenants, clusters) and invites its first
`account-admin`. With `accounts: open` an organization can create its
own account at sign-up, with the fleet's default rights. Account admins
add their colleagues or a connector to their own IdP.

**Registering (claim codes, D36).** Every registration has two halves:
the account asks, the thing itself confirms.
1. **A directory.** An account admin, logged in at the fleet, creates
   the entry (`gxctl fleet register directory`) and gets a claim code
   (single use, 7 days). The directory's owner redeems it at the
   directory (`gxctl fleet claim <code>`, `directory.tenants`, step-up):
   the directory sends its issuer and key fingerprints, signed with its
   signing key, over TLS pinned to the fleet's certificate (in the claim
   code). With `approval` it then waits for a fleet admin.
2. **A tenant.** Likewise, from the account (`gxctl fleet register
   tenant --directory <id> --kind user|operator`), redeemed by the
   tenant's admin at its directory (`tenant.clusters`). The fleet sees
   the tenant's id, slug, kind and contact, nothing else. A user tenant
   of an approved directory is active once claimed; an operator tenant
   waits for approval under `approval`, once.
3. **A cluster.** From the account of the cluster's operator (`gxctl
   fleet register cluster`), redeemed on the cluster with `gxctl fleet
   join --claim <code> [--admit open|none]` (`cluster.trust`, step-up):
   endpoint, CA pin, operator tenant, and the admission terms it
   publishes (whether it admits by policy, the default cap). `--admit
   open` enables the `fleet.open` template; the operator can write
   narrower policies instead. The cluster now follows the registry
   feed. A cluster whose operator tenant is approved is active once
   claimed.

The two halves are usually the same people with two logins (their
fleet account and their own directory); the claim code is what binds
them. An account can register only what it can also claim.

**Self-service use.** A tenant admin browses the fleet's catalog of
clusters (`gxctl fleet clusters`, the UI's Clusters page) and opts in to
one at its own directory (`gxctl tenant opt-in --fleet <url> <cluster>`). The
directory takes the cluster's pins from the registry and connects; the
cluster takes the directory's pins from the registry, evaluates
`admitTenant` with the tenant as principal and its labels (D35), and
creates the admission (`source: fleet:<id>`, the policy's cap and
labels) or leaves it `pending` for the operator. From there it is the
pairwise trust of §12.1: client registration, feed, tokens.

**Key continuity (D36).** The registry records a directory's first key
pin. Clusters and directories that already trust a directory keep their
own pin and follow only rotations signed with the previous key; a
registry entry that disagrees with a held pin is reported and ignored.
A fleet therefore can't redirect an existing tenant to a different
directory.

**Moving a cluster (D37).** `gxctl fleet leave` keeps every admission
and pin as pairwise trust; with `--drop-fleet-admissions` the
admissions with `source: fleet:<id>` move to `suspended` (no new
allocations; the tenants are notified on their feed and keep their
running resources until they or the operator remove them).
`gxctl fleet join` with another fleet then publishes the cluster there
and applies that fleet's registry from then on. Admissions made by
offers are never affected by fleet changes.

**Fleet outages.** A fleet is only consulted to register, to opt in,
and to look up pins for a new pair. Its outage stops those; every
established pair keeps working, including logins and feeds.


### 12.3 Clusters that aren't glidex (D84)

A cluster is anything that holds the cluster side of the handshake:
an offer, a cluster key, a `TrustedDirectory` per directory, a feed
replica, and the checks of §12.1 and D63–D73. Hyperstor's management
service is one. Both build on the `glidex-trust` crate, so a directory
can't tell them apart: they share the wire formats, the assertions and
the token checks. Each keeps its records in its own store and maps the
feed's roles to its own.

### 12.4 A trusted storage cluster's storage, through glidex (D86, D87)

A tenant that uses a hyperstor cluster sees its volumes, buckets and S3
keys on the tenant page. The browser asks glidex's server, which asks
the cluster:

```
browser ──session, CSRF──▶ control plane ──pinned TLS, Bearer at+jwt──▶ hyperstor mgmt
         POST /tenants/{id}/clusters/{c}/storage/{call}     the cluster's `api`
```

- **Who:** a member of the tenant, from the tenant's directory, signed in
  in a browser; the tenant uses the cluster and isn't suspended. The
  cluster applies the person's own grants from the feed (D308 there).
- **The token:** an access token as D55 makes one for a cluster (`aud`
  its id), signed by the tenant's directory, for the person and their
  session's login (`auth_time`, `amr`), at most 15 minutes, kept in the
  server per session and cluster. Its `sid` is derived from the session,
  never the session's id. It never reaches the browser.
- **What:** five reads (D86); anything else is `404 not_relayed`.
- **Answers:** the cluster's, as they are, but `401` becomes `403`;
  `502 cluster_unreachable` when it doesn't answer in 15 s, or its
  answer is over 8 MiB; `413 too_large` for a request over 64 KiB.
- **Not yet:** writes (making a bucket, a key) from glidex; a cluster
  can't end a relayed token early (it lasts at most 15 minutes after the
  session ends).

### 12.5 A cluster's renewed certificate (D88)

The directory pins a cluster's API certificate (D63). Before a cluster
serves a renewed certificate, it announces the new pin in its signed
report (`next_tls_sha256`). The directory then accepts either pin on its
calls to the cluster, and the first call that sees the new certificate
makes it the pin. A certificate nobody announced is refused, as before.

A glidex cluster announces its own renewals (D90): the node serving the
API address holds a renewed certificate, the leader announces its pin
and records which directories took it, and the node switches once all
have, or 7 days before the old certificate expires.

### 12.6 Trusting a directory as a whole (D91–D98)

With tenant offers (§12.1), each tenant of a directory needs its own
offer from the cluster's operator. For a storage cluster used by many
tenants, that is one offer per tenant, sent and redeemed by hand. Until
a tenant has done it, its projects have no linked project on the
storage cluster, so creating a hyperstor disk in them fails (`not_found`,
24-storage.md S33). Hyperstor's D345–D347 let the operator trust a
directory once instead; this is glidex's half (glidex#523).

1. **The operator offers trust to the directory**, with no tenant
   (D91). On hyperstor: `hsctl admission offer --directory
   ISSUER [--realm R] [--admit open|approval] --cap …`, or the Tenancy
   page's Directories tab. The operator sends the `gxo_` token to the
   directory's owner.
2. **The directory's owner redeems it** (D92): `gxctl directory
   trust-cluster --offer <token>`, or the web UI's directory page. The
   directory now holds one directory-wide `TrustedCluster`, and the
   cluster a `TrustedDirectory` with no tenant.
3. **Each tenant's admin opts in** (D93): `gxctl tenant opt-in <t>
   --cluster <id>`, or **Opt in** on the tenant page, which lists the
   clusters the directory trusts directory-wide
   (`gxctl tenant clusters --available`). The cluster admits the
   tenant at once (`open`), or holds it until its operator approves
   (`approval`). The tenant page shows the status.
4. **Once admitted**, the tenant is in the feed: its projects get
   linked projects on the cluster, its members can sign in there, and
   glidex can create hyperstor disks in its projects.
5. **Leaving** (D94): a tenant opts out as before; the directory's
   owner or the cluster's operator ends the whole trust.

Tenant offers stay, for directories the cluster doesn't trust as a
whole.

**Wire (glidex-trust, D84).** `OfferToken.scope` (absent: tenant) and
`tenant` optional; the redeem's `tenant` optional and its answer's
`admit`; `AdmitRequest {tenant: {id, slug, display_name}}` and
`AdmitAnswer {status}`, assertion purpose `admit`; the end request's
`tenant` optional; `TenantReport.admission`. The cluster-side checks of
a redeem with no tenant and of an admit are in the crate, so hyperstor
and a glidex cluster share them.

**Settled** (by the owner, 2026-11-17): a glidex cluster takes
directory offers too, with an admission setting and a default cap
(D96); a refused or pending tenant may opt in again at any time (D97);
every tenant of the directory may opt in (D98).

## 13. Directory secrets (D21, D27)

- Each directory has its own **data key**, random, wrapping its
  connector secrets with ChaCha20-Poly1305 (`aws-lc-rs`, a random 96-bit
  nonce per value; AAD = `directory_id ‖ connector_id ‖ field`). Data
  keys are wrapped by the host's KEK (32 random bytes: the systemd
  credential `secrets-kek`, else the file `auth.secrets_key`, default
  `<database dir>/secrets.kek`, made 0600 on first start; TPM2 sealing
  later), with the KEK's id stored next to each wrapped key. The KEK is on
  each server of the host, sent to joining servers with the CA key (and
  only with a CA key that matches the cluster's), never in Raft,
  snapshots, feeds or bundles. A server whose KEK is a credential can't
  take another one: every server gets the same credential.
- The KEK rotates on demand (`gxctl cluster rotate-secrets-key`): every
  server takes the new key and keeps the previous one, then the leader
  re-wraps the data keys in one write; a wrapped key names its KEK by id.
- Each directory has its own **signing keys** (ID tokens, access tokens),
  rotated on demand and every 30 days (D53), the old one kept for verification
  until every token it signed has expired; public keys travel in feeds.
- Decryption and signing only on the host's leader, into zeroized
  buffers.
- *Honest limit:* a departed server of the host held the KEK and the
  ciphertexts; the leave flow lists the connectors and asks their
  owners to rotate IdP-side secrets, and rotates the signing keys.
- File-defined connectors (`source: file`) keep reading
  `oidc-client-secret` from `LoadCredential`.

## 14. API

Every operation is served over **both REST/JSON and gRPC** from one
implementation (§14.1, [18-grpc.md](18-grpc.md)). Directory operations answer
under the directory's issuer (`/d/<id>/…`, and at the root on a host
with one directory); cluster operations on the cluster.

| Operation (Cedar action) | Where | REST | gRPC | Permission |
|---|---|---|---|---|
| `discover` | both | `POST /auth/discover` | `LoginService.Discover` | none |
| `startLogin`, `finishLogin` | directory | `GET /auth/c/{id}/start`, `/callback` | — (redirects) | none |
| OIDC provider (`authorize`, `token`, JWKS, discovery) | directory | `/oidc/…` | — | none / client authentication |
| `startDevice`, `pollDevice` | directory | `POST /auth/c/{id}/device`, `…/poll` | `LoginService.StartDevice`, `PollDevice` | none |
| `passwordToken` | directory (PAM: the co-hosted cluster) | `POST /auth/token` (+ `connector`) | `LoginService.PasswordToken` | none (TLS or api.sock) |
| `accessToken` | directory | `POST /auth/access-token` (`{cluster}`) | `LoginService.AccessToken` | refresh token |
| `exchangeToken` | directory | `POST /auth/exchange` | `LoginService.ExchangeToken` | workload token |
| `createDirectory`, `listDirectories` | host | `POST/GET /directories` | `DirectoryService.Create`, `List` | the host cluster's `system-admin` |
| `listTenants` … `deleteTenant` | directory | `/tenants…` | `TenantService.…` | `directory.read` / `directory.tenants`; own tenant |
| `createOwnTenant`, `deleteOwnTenant`, `approveTenant` (§11.1) | directory | `POST /tenants` (as above), `DELETE /tenants/{id}`, `POST /tenants/{id}/approve` | `TenantService.Create`, `Delete`, `Approve` | `base.self-service-tenant`; the tenant's `tenant-admin`; `directory.tenants` |
| `readDirectorySettings`, `updateDirectorySettings` (§11.1) | directory | `GET/PUT /directory/settings` | `DirectorySettingsService.GetDirectorySettings`, `UpdateDirectorySettings` | `directory.read`, `directory.tenants`; the label: any user, through `WhoAmI` |
| `optIn` (an offer token, or a fleet cluster), `optOut`, `listClusters` | directory | `POST /tenants/{id}/clusters` (`{offer}` or `{fleet, cluster}`), `DELETE …/{cluster}`, `GET …` | `TenantService.OptIn`, `OptOut`, `ListClusters` | `tenant.clusters` |
| `createInvitation`, `listInvitations`, `revokeInvitation` | directory | `POST/GET /tenants/{id}/invitations`, `DELETE /invitations/{id}` | `InvitationService.Create`, `List`, `Revoke` | `tenant.members`; `directory.tenants` |
| `listTenantBindings`, `setTenantBinding`, `deleteTenantBinding` | directory | `/tenants/{id}/bindings` | `TenantService.…Binding` | `tenant.members` |
| `listDirectoryBindings`, `addDirectoryBinding`, `removeDirectoryBinding` | directory | `/directories/{id}/bindings` | `DirectoryService.…DirectoryBinding` | `directory.read`; writes `directory.users`, step-up (D101) |
| projects, guest credentials | directory | `/projects…`, `/credentials…` | `ProjectService.…`, `CredentialService.…` | `tenant.projects`, project roles |
| users, teams, connectors, SCIM tokens | directory | `/users`, `/teams`, `/connectors…` | `DirectoryService.…`, `ConnectorService.…` | `directory.*`; own profile |
| SCIM 2.0 | directory | `/scim/v2/c/{id}/…` | — (RFC 7644) | SCIM token |
| federations | directory | `/tenants/{id}/federations` | `FederationService.…` | `tenant.federations` |
| `offerAdmission`, `listAdmissions`, `updateAdmission`, `removeAdmission` | cluster | `POST/GET /admissions`, `PATCH/DELETE /admissions/{tenant}` | `AdmissionService.…` | `cluster.admissions`; tenants see their own |
| automatic admission (§11.1) | cluster | `GET /admissions/auto`, `PUT/DELETE /admissions/auto/{directory}` | `AdmissionService.ListAutoAdmissions`, `SetAutoAdmission`, `RemoveAutoAdmission` | `listAdmissions`; `manageAdmissions` (`cluster.admissions`, step-up) |
| `listTrustedDirectories`, `updateTrustedDirectory`, `removeTrustedDirectory` | cluster | `/trust/directories…` | `TrustService.…` | `cluster.trust` |
| resources (VMs, disks, networks, …) | cluster | unchanged paths | per 18-grpc.md §9 | unchanged + `useCluster` (§10.4) |
| `createAccount`, `updateAccount`, `listAccounts` | fleet | `POST/PATCH/GET /fleet/v1/accounts` | `FleetService.…Account` | `fleet.registry` (own account: `tenant.read`) |
| `registerDirectory`, `registerTenant`, `registerCluster`, `deregister…` | fleet | `POST /fleet/v1/registrations` (`{kind, …}`), `DELETE …/{id}` | `FleetService.Register`, `Deregister` | `account.register` within the account's rights; returns a claim code |
| `claim` | directory or cluster | `POST /fleet/claim` (`{code}`) | `ClaimService.Claim` | `directory.tenants` (directory), `tenant.clusters` (tenant), `cluster.trust` (cluster); sends the signed half to the fleet |
| `listRegistry`, `approveRegistration`, `suspendRegistration`, `setFleetLabels` | fleet | `GET /fleet/v1/registry`, `POST …/{id}/approve`, `…/suspend`, `PUT …/{id}/labels` | `FleetService.…` | members (list); `fleet.registry` |
| `joinFleet` (a cluster claim), `leaveFleet`, `fleetStatus` | cluster | `POST /fleet` (`{claim}`), `DELETE /fleet`, `GET /fleet` | `ClusterFleetService.…` | `cluster.trust` (step-up); status: authenticated |
| `readAudit`, `readUsage` | both | `GET /audit`, `GET /usage` (+ `?tenant=`) | with their families | + `tenant.audit` / `tenant.usage` |

**HTTP-only, on purpose:** browser redirects, the OIDC provider
endpoints and SCIM. They still go through the service layer.

**Lists** take `page_size` (≤ 500, default 100) and `page_token`.

Errors: `409 managed_by_connector`, `409 tenant_in_use`, `403
tenant_suspended`, `403 not_admitted`, `403 untrusted_directory`, `403
tenant_quota_exceeded`, `422 invalid_connector`, `409 sync_blocked`,
`503 directory_unavailable`, `401 directory_stale`, `421
directory_is_elsewhere` (with the directory's URL), `409 tenant_limit`
and `403 tenant_pending` (§11.1).

### 14.1 Service layer (both transports)

1. **Operations are transport-neutral functions** in
   `src/service/{tenancy,directory,login,trust}.rs`, taking a `Call`
   (principal, Cedar action, request id, audit slot; 18-grpc.md §6) and a
   proto request, returning a proto response or a `ServiceError`.
2. **All decisions live in the service function**: Cedar requests,
   not-found versus forbidden, caps, names, the link boundary,
   managed-field checks, secrets, the store write. Adapters only decode,
   call one function, and encode.
3. **Types come from proto** (`crates/glidex-api/proto/`).
4. **Errors are one enum with stable codes** (18-grpc.md §7).
5. **One operation, one Cedar action, one audit entry.**
6. **Secrets never appear in response messages** (18-grpc.md §4 check).
7. **Reads and writes are declared per operation** (18-grpc.md G-D6).
8. **Directory records are written only through `service::directory`**,
   scoped by `directory_id`; on a control plane that doesn't host the
   directory it answers `directory_is_elsewhere`. One module, so a host
   with one directory and separately hosted directories run the same code.

`control-plane.json`: `auth.pam` and `auth.oidc` keep working as
file-defined connectors of the host's first directory. New:
`trust.default_max_staleness_minutes`, `directory.access_token_ttl`,
`directory.sync_interval_min`, `tenancy.max_tenants`.

## 15. UI and CLI

**UI** ([07-web-ui.md](07-web-ui.md)):
- Login: "work email or organization", then the directory's connector
  buttons; a cluster's UI sends the browser to the right directory and
  back (§7.1). A user in several tenants picks one.
- Directory owner: **Tenants** (domains, self tags, operator flag, suspend, fleet registrations;
  self-service tenants marked, *Pending* to approve),
  **Directory** (connectors with the per-preset wizard, users, teams,
  site policies, **Self-service** and the display label, §11.1).
- Any user, where the directory allows it: **Create &lt;label&gt;**,
  with how many they have left (§11.1). The UI names tenants with the
  directory's label (D81).
- Operator, per cluster: **Admissions** (offers, pending fleet opt-ins,
  caps, labels, **Automatic admission** per hosted directory), **Fleet** (membership, published terms, admission
  policies, move), **Trusted directories** (lag, `max_staleness`), site
  policies, plus today's cluster pages.
- Fleet (at the fleet's directory): fleet admins get **Accounts**
  (rights, invitations) and **Registry** (directories, tenants,
  clusters, pending approvals, labels); fleet users get **My account**
  (members, connector) and **Registrations** (create, claim codes,
  status).
- Tenant admin: **Projects** (per-cluster quotas, where each project has
  resources), **Clusters** (the fleets' catalogs, opt in, accept offers,
  opt out, each admission),
  **Members** (with invitations: invite, copy the link once, revoke),
  **Federations**.
- Lists of VMs, disks and networks show their cluster; a tenant's view
  gathers them from every cluster it uses.

**CLI** ([01-cli.md](01-cli.md)):
```
gxctl auth login --directory <url> [--tenant <slug>] [--connector <id>]
gxctl tenant list|show|create|update|suspend|resume|delete|approve|opt-in|opt-out
gxctl directory create|list|promote                     # on a host
gxctl directory bindings|bind|unbind <dir> …             # directory roles (D101)
gxctl directory settings [--self-service on|off] [--creators all|<team>,…] [--max-per-user N]
      [--max-total N|none] [--approval none|required] [--slug-prefix P]
      [--admins-may-delete on|off] [--label <singular>/<plural>]
gxctl connector list|show|add <kind>|update|secret set <field>|test|sync|remove
gxctl connector scim-token create|list|revoke
gxctl invite create <tenant> <email> --role R --connector C | list [<tenant>] | revoke <id>
gxctl federation list|add|remove
gxctl admission offer|list|update|remove                # on a cluster
gxctl admission auto <directory> [--mode off|self_service|all] [--cap k=v,…]
      [--follow-default on|off] [--label k=v]           # on a cluster
gxctl trust list|update|remove                          # on a cluster
gxctl fleet create|registry|approve|suspend|label        # fleet admins
gxctl fleet account create|update|list|invite            # fleet admins; account admins: their own
gxctl fleet register directory|tenant|cluster            # account admins, at the fleet → claim code
gxctl fleet claim <code>                                 # at the directory (directory, tenant)
gxctl fleet join --claim <code> [--admit open|none] | leave | status   # on the cluster
gxctl fleet clusters [--fleet <url>]; gxctl tenant opt-in --offer <token> | --fleet <url> <cluster>
```

## 16. Migration

On the first start with the tenancy schema (one write), a host becomes
a cluster hosting one directory:

1. Create directory `local` (issuer = the host's URL), tenant `admin`
   (`owns_directory`, `operator`) owning it and operating the cluster,
   and the cluster's trust in `local` (no handshake: same control
   plane).
2. Create tenant `default` in `local`, opted in and admitted here with
   an unlimited cap; every project moves to it (project quotas become
   this cluster's entry), with its guest credentials.
3. Users who hold a system-role or grant link, or are `glidex-admin`
   peers, become members of `admin`; every user with links in a
   project becomes a member of `default` (some are both). Teams stay as
   they are, in `local`.
4. Links on the `Cluster` stay as this cluster's links. Holders of
   `role.system-admin` also get `directory-admin` on `local` and a
   delegated `tenant-admin` on `default` (D15), so they keep managing
   users and projects as before.
5. `auth.pam` becomes a file-defined PAM connector of `local` for this
   cluster (D23); `auth.oidc` a file-defined OIDC connector of `local`;
   `oidc:<issuer>` identities are re-keyed to `conn:<id>`.
6. API tokens become directory tokens valid on this cluster.
7. Name indexes are rebuilt per tenant (no conflicts are possible).

Because `admin` and `default` share a directory, existing users keep
one login for both (D3). Nothing a user does today changes.

## 17. Testing

- **Policy decisions** (table-driven, 11-security.md §14 style), with
  directories `acme` and `uni` (tenants `uni-ops`, operator, and
  `cs-lab`), and clusters north (operator `uni-ops`) and south
  (operator `dc-co`):
  - acme's tenant-admin reads acme's VMs on north and south, nothing of
    `cs-lab`'s (`base.tenant-boundary`);
  - a `uni-ops` member with `system-admin` on north reaches acme's VM on
    north, not on south, and no acme project or credential record;
  - a `dc-co` member with `role.net-admin` on north (inserted into the
    store directly) is denied (`base.host-operator`);
  - `useCluster` on south for `cs-lab` is denied until south admits it
    **and** it opts in; a site `forbid` on `operator_labels` beats both;
  - `uni`'s owner, delegated `tenant-admin` on `cs-lab`, passes; on
    acme (another directory), the link itself is refused;
  - a user of `uni` who is a member of both `uni-ops` and `cs-lab`
    acts in each through one login;
  - directory-scoped actions are denied to everyone but the owner's
    members; a suspended tenant's members get `base.tenant-suspended`.
- **Route coverage:** every action is in exactly one marker group.
- **Link boundary:** each link kind refuses a principal of the wrong
  tenant or directory.
- **Names, caps, per-cluster project quotas.**
- **Connectors, per protocol** against local mocks (OIDC with
  `tid`/`hd`/`oid`, Entra group overage; GitHub org membership; LDAP
  StartTLS and `objectGUID`; MFA without `amr`).
- **Google (T2)** against a mock: a forged email domain without `hd` is
  refused; `hd` not in `domains` is refused; `email_verified: false` is
  refused; a consumer login without an invitation or allowlist entry is
  refused; the device grant uses the device client; `trust_2sv`
  decides MFA; D22 refuses consumer mode for the owner and operators.
- **Invitations:** taken once; not by another email, not without the
  secret, not after expiry or revocation; the secret is never stored or
  answered again; `jit: false` still lets the invitee in.
- **Real IdPs** (Google Workspace and consumer, JumpCloud) are checked
  by hand against an installed host, with test accounts kept outside
  the repository: their passwords are entered only in the IdP's own
  page, and OAuth client secrets only through `gxctl connector secret
  set` on standard input. [20-idp-checks.md](20-idp-checks.md) holds the
  checklist and its results, never accounts.
- **SCIM:** JumpCloud, Okta and Entra request sequences as fixtures;
  `active: false` revokes within the request; connector X's token can't
  touch Y; the first login lands on the provisioned user (D41) and a
  login without one is refused; D42's `DELETE` keeps the records.
  Against real JumpCloud: 20-idp-checks.md, with the URL reachable from
  JumpCloud.
- **Pull sync:** failing or unreadable answers change nothing; the
  safety stop holds until confirmed; suspended, archived and removed
  users are disabled and come back (D45); nested group members count;
  the first login lands on the pulled user by subject (D44). Against a
  real Workspace: 20-idp-checks.md.
- **Secrets:** no read or feed contains secret bytes; a hosted
  directory can't decrypt another's (different data keys).
- **Federation:** a wrong issuer, audience, signature, repository or
  branch, an expired or too-long token, a rule without a pinned claim,
  and a second exchange of the same token are all refused with the same
  answer; the token acts as its service account only, ends with it, and
  isn't renewable. Real check: a GitHub Actions job exchanges its OIDC
  token (20-idp-checks.md).
- **Trust (T6),** two directories and two clusters in process:
  - an offer token redeemed by the wrong tenant, the wrong directory,
    twice, or after expiry is refused;
  - a cluster's feed holds only tenants admitted on both sides, never a
    connector secret;
  - an access token for north is refused by south and by every
    directory; a token from an untrusted directory is refused;
  - logout at the directory ends north's sessions as the feed delivers
    it;
  - cutting north off from `acme` leaves `uni` users unaffected; past
    `max_staleness`, `acme` credentials stop on north, PAM still works;
  - promote with a new epoch: north accepts the standby's keys only as
    announced.
- **Fleets (T7),** a fleet, two directories, two clusters:
  - fleet users log in at the fleet's directory; an account admin of
    account A can't see or change B's registrations
    (`base.tenant-boundary`); a fleet admin can;
  - an account without the right to register clusters gets no claim
    code for one;
  - a claim code redeemed at the wrong directory, by a principal
    without the right role there, twice, or after expiry is refused;
  - under `approval`, a claimed directory and a claimed operator tenant
    wait for a fleet admin; a user tenant of that directory and a
    cluster of that operator are then active as soon as claimed;
  - with `fleet.open`, a user tenant's opt-in creates an admission with
    the default cap and `source: fleet:<id>`; an operator tenant's
    doesn't; without a policy it stays `pending`;
  - a tenant's `self_tags` can't satisfy a policy on `fleet_labels` or
    `operator_labels`;
  - a registry entry with a new key for an existing directory is
    ignored by clusters that hold its pin; a rotation signed with the
    old key is followed;
  - with the fleet down, established pairs keep logging in and feeding;
  - leaving keeps admissions; `--drop-fleet-admissions` suspends only
    fleet-sourced ones; joining another fleet applies its registry.
- **Both transports:** every API test over `{rest, grpc}`.
- **Migration:** a pre-tenancy database migrates per §16 and every
  existing API test passes unchanged.

## 18. Milestones and work plan

Each milestone ships its API, CLI, UI and tests together and leaves
`main` releasable.

| # | Scope | Acceptance |
|---|---|---|
| **T0** tenants, operators, admission | needs 18-grpc.md **G0**. The model for one host: §10 entities (`Directory`, `Tenant`, `Cluster.operator`, `Vm in [Project, Cluster]`, membership), table scopes with `directory_id` keys, `directories`, `tenants`, `admissions`, projects and guest credentials as directory records, `useCluster` and `base.admission`, the operator, owner and tenant boundaries, roles, link boundary, caps and per-cluster project quotas, names, `tenant_grants`, migration (§16 steps 1–4, 6–7), APIs on both transports through `service::directory`, gxctl `tenant`/`admission`, UI Tenants, Admissions and cluster columns | §17 policy, route-coverage, link, names, caps and migration tests on both transports; existing suites green. |
| **T1** connector framework | `connectors`, data keys and KEK, the `ExternalIdentity` path, discovery, per-connector routes, file-defined PAM/OIDC (§16 step 5), PAM co-hosting (D23), D22 rules, D20 clamp, `gxctl connector`, UI connectors (PAM, OIDC) | Existing OIDC and PAM tests pass through connectors; secrets and peer tests. |
| **T2** OIDC presets and invitations | §5.1: `google` (Workspace and gated consumer accounts, D39), `jumpcloud`, `oidc`; invitations (§6.1, D40); MFA per preset; per-preset connector tests, wizard and gxctl | Mock tests per preset and for invitations (§17); manual checks against real Google (both kinds of account) and JumpCloud. |
| **T2b** Entra and GitHub | `azure` (`tid`, `oid`, group overage) and `github` (OAuth 2.0 web and device flow, org membership); moved out of T2 | Mock tests; manual checks against real Entra and GitHub. T4's Graph and GitHub sync need it. Not scheduled. |
| **T3** SCIM | §8.1, managed users and teams, D20, field ownership | SCIM fixtures; deprovision-revokes test. |
| **T4** pull sync and attributes | §8.2 for Google Workspace (D44–D47): runs, the safety stop, status; SSH keys from Google | Pull tests against a mock Directory API; manual checks against a real Workspace. |
| **T4b** more sources | LDAP (login and pull; AD, FreeIPA, OpenLDAP, JumpCloud LDAP), Microsoft Graph and GitHub (after T2b), on T4's runs | LDAP against OpenLDAP in CI. |
| **T5** workload federation | §9 and D48–D51, kind `jwt`: federations per tenant, `POST /auth/exchange`, federated tokens; `aws` later | Federation tests against a mock issuer; a GitHub Actions job exchanges its OIDC token and calls glidex without a stored token. |
| **T6** directories and clusters apart | hosted directories (D27), the directory as OIDC provider (D52–D57), access and refresh tokens, cluster sessions from ID tokens, the handshake, filtered feeds, admission reports, partitions and staleness, gxctl `auth login --directory`, `trust`, UI; standby and promote moved to **T6b** | §17 trust tests (but the standby's); a check with two organizations' directories and two clusters across a real network link: the R9700 host with the HGX host, and a standalone host made a cluster of its own. Can start once T1 has landed. |
| **T6b** directory standby | §12.1 "Losing a directory": streaming to a standby, `gxctl directory promote`, epochs | The §17 promote test. Not scheduled. |
| **T7** fleets | §12.2: the fleet role with its own directory and accounts (D38), registry and signed feed, claim codes and self-service registration with approval, the catalog and opt-in, `admitTenant` and the `fleet.open` template, labels by provenance, key continuity, leave and move, gxctl `fleet`, UI Registry and Fleet pages | §17 fleet tests; two operators' clusters in one fleet, one moved to a second fleet. Needs T6. |
| **T9** self-service tenants | §11.1, D78–D82: directory settings, `createOwnTenant`, limits, pending tenants and approval, a tenant at first sign-in, automatic admission with the default cap, open pools, the display label, gxctl and UI | Policy and service tests (below); UI e2e: a user creates a lab, runs a VM in it under the default cap, hits the per-user limit; a real check on the three-server test cluster with the Google connector. |
| **T10** members by email | §6.4, D83: a user named by a verified email where members and roles are added; identities record whether their address was verified | Service tests; gxctl and the forms take an address. |
| **T11** trusting a directory as a whole | §12.6, D91–D99: directory offers, redeemed by the directory's owner; tenants opting in without an offer; admission status from the cluster; ending a directory's trust; glidex-trust's wire and cluster-side checks (hyperstor's D345–D347); a glidex cluster's side, with its admission setting, default cap and approvals; gxctl and UI | glidex-trust tests (both offer kinds, redeem, admit, end, reports, a pending tenant left out of the feed); service and policy tests at the directory; a real check with the three-server test cluster's hyperstor: a directory offer, a tenant opting in, a hyperstor disk created in its project. |
| **T12** directory roles after install | D101, D102: listing, giving and removing `directory-admin` and `directory-auditor` on a directory through the API, gxctl and the web UI, with the last-admin rule | Service and security tests (owner members only, step-up, `last_admin`, the same answer on REST, Connect and gRPC); UI e2e of the card. |

**T0 tasks** (files):
1. `tenancy.rs`: `Directory`, `Tenant`, `Admission` and stores;
   `Project.tenant_id` and per-cluster quotas; caps in `overruns` and
   `state.rs::usage_locked`.
2. `store/db.rs`: new table ids, `TableId::scope()`, `directory_id` key
   prefixes for directory tables; guest credentials moved to directory
   scope; migration beside `adopt_into_default_project`.
3. `auth/store.rs`: `directory_id` on `User` and `Team`; membership;
   `Token.clusters` and service-account `tenant_id`; `MemberSource` =
   `Manual | Connector(String)` with serde aliases.
4. `policies/`: §10.1–§10.2; `authz.rs` adds `context.cluster` or
   `context.directory` and the new entities and attributes.
5. Protos `glidex/tenancy/v1/{tenants,projects,admissions}.proto`;
   `src/service/{tenancy,directory}.rs`; thin adapters in `api/` and
   `api/rpc/`; route-coverage marker check.
6. `api/vms.rs`, `api/storage.rs`, `api/net.rs`: `useCluster` in compound
   requests; `tenant_id` on resources; `tenant_grants`;
   `base.share-same-tenant`.
7. gxctl `tenant` and `admission`; UI Tenants, Admissions, cluster
   columns (bun).
8. `tests/tenancy_tests.rs`; spec updates in 11-security.md §6–§7,
   06-rest-api.md, 01-cli.md, 07-web-ui.md, 03-data-model.md.

**T1 tasks** (files):
1. `src/directory/` (`mod.rs` connector model and validation,
   `secrets.rs` data keys and KEK, `pam.rs`, `oidc.rs` moved from
   `auth/oidc.rs`).
2. `auth/mod.rs`: `ExternalIdentity` path; `Principal.directory_id` and
   acting tenant; peer and PAM resolution; token clamp.
3. `config.rs`: file-defined connectors.
4. `cluster/`: KEK transfer to joining servers, exclusion from
   snapshots and node caches, rotation with the CA.
5. `glidex-install`: the `secrets-kek` credential.
6. Protos `glidex/directory/v1/*`, `glidex/auth/v1/login.proto`;
   `src/service/{directory,login}.rs` and adapters; gxctl `connector`;
   UI connectors.

**T2 tasks** (one PR each, in order):
1. This spec (D39, D40, §5.1, §6.1).
2. Preset framework and `google`: `Kind::Google` over the OIDC code (`directory/presets/{mod,google}.rs`: fixed
   endpoints and scopes, settings validation, claim checks, MFA rule);
   the device client; D22 extended; mock-IdP tests.
3. Invitations: `directory::invitations` store, the callback path in
   `auth::external_login`, `InvitationService` on both transports
   (`glidex/directory/v1/invitations.proto`), `allowed_emails`; gxctl
   `invite`; UI under the tenant's members.
4. `jumpcloud` (`Kind::Jumpcloud`, `directory/presets/jumpcloud.rs`).
5. UI wizard per preset (fields, the redirect URI to register, Google's
   two clients and the consumer gate), `gxctl connector add <preset>`,
   connector test steps per preset, and `docs/` checklist for the real
   IdPs.

**T3 tasks** (one PR each, in order):
1. This spec (D41–D43, §8.1, §8.3).
2. Managed users and teams: `User.{managed_by, external_id, email,
   disabled_reason}`, `Team.{managed_by, external_id}`; `Connector.provisioning`
   and its validation; `AuthService::deprovision` (D20, one write:
   disable, sessions, tokens, connector memberships); `409
   managed_by_connector` on the user, team and delete paths; deleting
   a connector disables or detaches its users (`?users=disable|detach`);
   the API, gxctl and UI show who manages a user and why it is disabled.
3. SCIM tokens: `scim_tokens` (directory scope), `ConnectorService.{Create,List,Revoke}ScimToken`
   on both transports, `gxctl connector scim-token`, and the
   connector page's Provisioning card (the URL, tokens, the secret shown
   once).
4. The SCIM server (`src/directory/scim.rs`, REST only, D29): resources,
   filters, PATCH, paging, errors, limits, audit; `scim_groups` and D43;
   the login match of D41; fixtures per IdP.
5. Docs: the operator guide's provisioning section (JumpCloud, and
   making the URL reachable), 20-idp-checks.md's SCIM checks; UI e2e.

**T4 tasks** (one PR each, in order):
1. This spec (D44–D47, §8.2).
2. Runs: `Provisioning::Pull`, `sync` settings and their validation,
   `connector_sync` (directory scope), the diff and D46 (a source gives
   users and groups; the run plans, checks, and applies through
   `ScimTx` in writes of ≤ 500), the leader's task, `POST
   /connectors/{id}/sync` and the status on both transports, gxctl
   `connector sync`, D44's login and D45 (`DisabledReason::Sync`);
   tests with a fake source.
3. Google's source: the service account key (a sealed secret), the JWT
   and token exchange, the Directory API client (members with derived
   membership, users, pages, backoff), the connector test's steps;
   tests against a mock of Google's token and Directory endpoints.
4. UI and docs: the Google connector form's Directory sync (admin
   email, groups, key, interval), the connector's sync status (last run,
   changes, error, the blocked run to confirm, "Sync now"); the operator
   guide (a service account, the Admin SDK, domain-wide delegation with
   the two scopes); 20-idp-checks.md; UI e2e.
5. SSH keys from Google: a custom schema field (`sync.ssh_keys_field`,
   `<schema>.<field>`, multi-valued) kept on the managed user, offered
   by "my SSH keys" when the host has no local login for the user.

**T5 tasks** (one PR each, in order):
1. This spec (D48–D51, §9).
2. Federations: `federations` (directory scope), validation (the issuer
   read at once, D50's rules, service accounts of the tenant),
   `FederationService` on both transports, actions
   `readTenantFederations` and `manageTenantFederations`, gxctl
   `federation`.
3. The exchange: `POST /auth/exchange`, the JWT checks (discovery and
   JWKS cached per issuer, D49), the first matching rule, replay
   (D48), `TokenKind::Federated` acting as its service account and
   ending with it, the limit, the audit; tests against a mock issuer.
4. UI and docs: the tenant page's Workload federation card (issuer,
   audience, rules, the service accounts to pick from); the operator
   guide with GitHub Actions, GitLab CI and Kubernetes examples;
   20-idp-checks.md's GitHub Actions check (through a tunnel that
   publishes only the exchange and what the job calls); UI e2e.

**T6 tasks** (each leaves `main` releasable; the order puts what is
useful on one host first):
1. This list and D52–D57.
2. **Issuer and keys** (also 29-workload-identity.md WI0's issuer):
   - the directory's `issuer` (D52), `auth.issuer_base`;
   - signing keys (D53): made, sealed, rotated, retired;
   - `<issuer>/.well-known/openid-configuration` and `jwks.json`;
   - glidex-ui serving `/d/…`;
   - `gxctl directory keys` (list, rotate);
   - tests: an independent JWT library verifies a token against the
     published JWKS; rotation keeps old tokens valid until `exp`.
3. **The directory as OIDC provider** (D54–D57):
   - `authorize` (code with PKCE) through the directory's login page,
     the device grant, `token` (code, refresh, device code, and an
     access token for a `resource`), `revoke`, `end_session`;
   - `oauth_clients`; the built-in `gxctl` client; this host's cluster
     registered at first start;
   - refresh tokens (D55);
   - the cluster accepting its own directory's access tokens (D56);
   - gxctl `auth login --directory` and per-cluster access tokens;
   - tests: PKCE and redirect checks, refresh rotation and reuse,
     audience, logout and disable revoking refresh tokens.
4. **Hosted directories** (D27, D58–D62), in four steps:
   - **4a** records in one directory (D58): `directory_id` on users and
     teams, `Principal::directory_id`, the caller's directory as every
     directory request's context and filter, membership only within a
     directory; tests: two directories seeded on one host can't read or
     change each other's users, teams, tenants, connectors or tokens.
   - **4b** creating directories (D59): `DirectoryService`
     (`ListDirectories`, `CreateDirectory`, `DeleteDirectory`) for the
     host's operator, the owner tenant and the first invitation; gxctl
     `directory list|create|delete`.
   - **4c** passkey-first invitations (D60) and login routing (D61):
     the invite page's passkey registration, `/auth/discover` across
     directories, `/login/<directory>`.
   - **4d** the web UI's Directories page for the operator, docs, and
     an e2e: a directory created, its admin invited, signing in with a
     passkey, adding a connector; nothing of `local` visible to them.
5. **The handshake** (§12.1, D63–D66), in two steps:
   - **5a** peer assertions (D63): the cluster key, `GlidexPeer`
     assertions made and checked, the replay cache, TLS pinning for
     outgoing calls; offers (D64): `AdmissionService.OfferAdmission`,
     the `offered` admission, the token; tests.
   - **5b** redeeming and ending (D65, D66): `/trust/v1/redeem` and
     `/trust/v1/end` at the cluster; `TrustedDirectory` and
     `TrustedCluster`; the directory's client registration of the
     cluster; `TenantService.OptInCluster` / `OptOutCluster`; gxctl
     `admission offer`, `tenant opt-in|opt-out`, `trust list`; the §17
     offer tests between two control planes in one process (refused for
     the wrong tenant, the wrong directory, twice, after expiry).
6. **Feeds and cluster sessions** (D67–D71), in four steps:
   - **6a** the feed and the replica (D67, D68), and access tokens of a
     trusted directory (D69's first part: the directory's token
     endpoint for trusted clusters, the cluster checking them); gxctl
     logging in at the directory and reaching the other cluster; tests
     between two control planes.
   - **6b** browser login at a directory elsewhere (D69's second part):
     the cluster as OIDC client with `private_key_jwt`, its login page's
     trusted directories, cluster sessions from ID tokens, ended `sid`s
     and disabled users ending them; UI e2e.
   - **6c** accounts in one browser (D71): `gx_accounts`, the
     `/auth/accounts` endpoints, the header's account picker and the
     Account page's list; tests and UI e2e on one host with two
     directories.
   - **6d** reports back (D70), the tenant page's clusters, docs.
7. **Partitions**: `max_staleness` per directory, refusing that
   directory's credentials past it, `X-Glidex-Directory-Lag`, API
   tokens' `clusters` (§7.4); the §17 partition tests.
8. **UI, docs and the real check**:
   - UI: Trusted directories and clusters, offers, the directory picker
     at login;
   - the operator guide;
   - 20-idp-checks.md's T6 row: a standalone host made a cluster with its
     own directory, its tenant admitted on the R9700 host's cluster, its
     users
     logging in from there.

T7 gets its own task list when it starts; per-protocol code under
`src/directory/<protocol>.rs`, presets under `src/directory/presets/`.

**T8 tasks** (domain-scoped `oidc` connectors and pre-added users, D75–D77;
one PR each, in order):

1. **Verified addresses** (D75): `OidcSettings.trust_email`; the `oidc`
   path's `email_verified` from the claim or `trust_email`;
   `allowed_domains` needing a verified address; the connector form's
   checkbox; tests (verified, missing with and without `trust_email`,
   `false`), docs.
2. **`allowed_emails` on `oidc`** (D76): `OidcSettings.allowed_emails`,
   `Connector::allowed_emails`, the form's field; tests, docs.
3. **Pre-added users** (D77, §6.3): `User.pending_login`;
   `CreateUserRequest.pending` and its checks; binding at login;
   `ListUsers` showing it; gxctl `user add`; the Access page's **Add
   user** and *not signed in yet*; tests (bound once, refused for an
   unverified or other address, another connector, a provisioned
   connector, a duplicate), UI e2e, docs.

**T9 tasks** (self-service tenants, §11.1, D78–D82; one PR each, in
order):

1. **Settings and the label** (D81): `Directory.settings`
   (`self_service`, `tenant_label`) with validation;
   `UpdateDirectorySettings` (proto, REST, `updateDirectorySettings`);
   the label in `WhoAmI`; the web UI using it
   (header, Tenants, Members); the Directory page's **Self-service**
   card; gxctl `directory settings`; tests, docs.
2. **Creating one's own tenant** (D78): `Tenant.{self_service,
   created_by, pending}`; schema (`createOwnTenant`, `deleteOwnTenant`,
   `approveTenant`; `Directory.{self_service, self_service_all,
   self_service_teams}`, `User.directory`) and `base.self-service-tenant`;
   `CreateTenant` choosing the path; limits and slug prefix;
   `tenant_pending`; `approveTenant`; `deleteOwnTenant`;
   `WhoAmI.self_service`; the **Create &lt;label&gt;** form and the
   Tenants page's *Pending* and self-service marks; tests (allowed,
   off, not in a creator team, a token or service account refused, each
   limit, `operator` refused, pending blocks projects, approve, delete
   when empty and refused when not, a site `forbid` wins), UI e2e, docs.
3. **Automatic admission** (D79): the `AutoAdmission` table and API,
   `Admission.follows_default`; admitting on activation; a change of
   `cap` applied to those that follow it; the Admissions page's
   **Automatic admission** card; gxctl `admission auto`; tests (off,
   `self_service`, `all`, a hand-set cap stops following, a trusted
   directory's tenant not admitted), docs.
4. **Open pools** (D80): `pci.allow` `"tenants": ["*"]` in config
   loading, `pool_tenant_grants` and the Cedar `PciPool.tenant_grants`
   (or an `open` flag); tests (a VM and a tenant pool from an open
   pool; capped by `devices.<pool>`), docs; the note in
   22-host-topology.md §9.1.
5. **The real check** (spec/20-idp-checks.md): on the three-server test
   cluster,
   with the Google connector: a user creates a lab, invites a member,
   runs a VM from the open pool, and is refused past the limit.
6. **A tenant at first sign-in** (D82): `self_service.auto_create`
   (settings, proto, gxctl, the **Settings** tab); creating it at a
   connector sign-in; tests (off, made once, not for a member of a
   tenant, the connector's default tenant aside, a taken slug, the
   limits, a refusal doesn't stop the sign-in), docs.

**T10 tasks** (members by email, §6.4, D83; one PR):

1. `Identity.email_verified`, recorded and refreshed at IdP sign-ins;
   `EntityRef.email`, resolved in `AddMember`, `AddBinding` and
   `AddProjectBinding`; gxctl `user:<email>`; the forms; tests (a
   verified address, an unverified one, another directory's user, a
   disabled user, a provisioned and a pre-added user, two users with the
   address, refused before resolving for a caller who may not add),
   docs.

**T11 tasks** (trusting a directory as a whole, §12.6, D91–D98; one
PR each, in order):

1. **glidex-trust** (D91–D95 wire): `OfferToken.scope` and an optional
   `tenant`; the redeem with no tenant and the answer's `admit`;
   `AdmitRequest`, `AdmitAnswer` and the cluster-side check of an
   admit; the end with no tenant; `TenantReport.admission`; the fake
   directory and cluster taught both; tests (old tokens still read as
   tenant offers, a tenant offer redeemed with no tenant refused and
   the reverse, an admit's signature, purpose and replay, an admit
   from a directory not trusted directory-wide refused). Hyperstor pins
   the release that carries it.
2. **Directory-wide trust at the directory** (D92, D94): `TrustedCluster.scope`
   and its opted-in tenants with status; `trustCluster`, `untrustCluster`
   and `listDirectoryClusters` (`/directory/clusters`, proto, policy
   `directory.tenants`, step-up); the client registered once; an
   existing tenant-offer record made directory-wide; tests.
3. **Opting in without an offer** (D93, D95): `optIn` with `{cluster}`
   for a directory-wide cluster; the signed admit; status from the
   answer and the reports; the feed and tokens for admitted tenants
   only; opt-out; tests (open, pending then admitted, refused, a
   pending tenant's members not sent, opt-out).
4. **A glidex cluster's side** (D96, D97): `admission offer --directory`
   with no tenant (`--admit`, `--cap`); the redeem with no tenant; a
   directory-wide `TrustedDirectory` with its setting and default cap;
   `POST /trust/v1/admit` (open: admitted with the cap; approval:
   pending, one per tenant); `admission approve|reject|untrust`;
   `admission directories` with scope, setting and cap; the end with no
   tenant; the Admissions page's pending opt-ins; tests (both settings,
   asking again, a cap change for later admissions only, ending as a
   whole).
5. **gxctl and web UI**: `directory trust-cluster|untrust-cluster|clusters`,
   `tenant opt-in --cluster`, `tenant clusters --available`; the
   directory page's trusted clusters, the tenant page's available
   clusters with **Opt in** and each status; docs (operator guide's
   clusters page, the user guide); UI e2e.
6. **The real check** (spec/20-idp-checks.md): the three-server test
   cluster's hyperstor offers trust to the hosted directory, its owner
   redeems it, a tenant opts in, and a hyperstor disk is created in one
   of its projects; and, between two glidex clusters, a directory offer,
   an opt-in under `approval` and its approval.

**T12 tasks** (directory roles after install, D101; one PR each, in order):

1. **The API**: `ListDirectoryBindings`, `AddDirectoryBinding` and
   `RemoveDirectoryBinding` on `DirectoryService` (the tenant's `Binding`
   message); actions `readDirectoryBindings` (`directory.read`) and
   `manageDirectoryBindings` (`directory.users`, `step-up`), both
   `directory-scoped`; the service (owner members only, `last_admin` on
   removal, audit); REST and Connect routes; tests (an owner member and
   another tenant's admin; step-up; the last admin; a team; by email;
   the three transports agree); `rest.md` and `rpc.md`.
2. **gxctl**: `directory bindings <dir>`, `directory bind <dir>
   <directory-admin|directory-auditor> <principal>`, `directory unbind
   <dir> <link>`; completion and help; the operator guide's "The first
   administrators" and "Giving roles"; `system-binding add
   system-admin`'s hint (D102); `gxctl.md` and `spec/01-cli.md`.
3. **Web UI**: a **Directory roles** card on **Users & roles**, shown
   with `readDirectoryBindings`, adding and removing with
   `manageDirectoryBindings` (as **System roles** does); UI e2e.

## 19. Out of scope

- A user who is a member of tenants in two directories (D3): two users.
- Tenant-authored Cedar policies (D28).
- Tenant-private images; per-tenant metering prices.
- L2 networks or disks spanning clusters; moving a VM between clusters.
- Acting as an IdP for guest VMs (SSH certificates from directory
  identities), a follow-up of T4's SSH keys.
- SCIM outbound.
- SAML (D30).
- Tenant or directory self-service signup (D31), including public
  signup with Google accounts (§20). A directory's own users creating
  tenants is D78.

## 20. Later designs

- **SPIFFE/SPIRE** for workload and agent identity: SPIFFE JWT-SVIDs fit
  federation's `jwt` kind (§9); SPIRE could issue node identities in
  place of the cluster CA's node certificates (14-clustering.md §12.1).
- **GPUs, DPUs and other server-attached accelerators**: modelling,
  scheduling and granting them to tenants; today's PCI grants (D25)
  stay. Designed in [22-host-topology.md](22-host-topology.md): each node's
  NUMA and PCIe topology, NUMA-aware and dedicated-CPU VMs, device
  pools granted to tenants and projects (`pci.allow` by `pool`), quotas
  per pool (`devices.<pool>`) and per-node VFIO claims.
- **Federation between fleets**: for now a tenant or directory that
  wants clusters of several fleets registers in each (D37).
- **Consolidated billing** per fleet account: usage reported by the
  account's clusters and tenants (13-metering.md) gathered at the fleet,
  priced and invoiced per account.
- **Public signup**: anyone with a Google (or other social) account
  signs in and gets a tenant of their own. Tenant creation per user,
  default caps and admission are D78–D79, for a directory's own users;
  signup would still need abuse controls and account deletion, and
  would revisit D31 and D39.
- **A tenant's view across clusters**: resources, usage and audit from
  every cluster in one place, assembled by the UI and gxctl from each
  cluster's API at first, perhaps kept at the directory later.

## 21. Resolved questions


1. **SAML:** not supported (D30).
2. **Default tenant on upgrade:** existing projects go to `default`
   (D32, §16).
3. **Tenant creation:** by the directory's owner (D31), or by its
   users where it allows them (D78).
4. **DPUs and accelerators:** later (§20).
5. **Organizations and identity:** each tenant is in one directory,
   connected to its own IdP; tenants share logins only by sharing a
   directory (D2, D3).
6. **Logical and physical resources:** user tenants own projects and
   what they allocate, across clusters; operator tenants own clusters,
   nodes and site policies (D4, D6).
7. **Different operators:** each cluster has its own operator, trust,
   admissions and site policies (D4, D8–D10).
8. **Directory hosting:** operators can offer it (D27).
9. **Labels:** by provenance; operators keep their own on admissions
   (D35).
10. **Brokering admission at scale:** fleets, with self-service
    registration and admission policies; clusters can move between
    fleets (D33–D37).
11. **Who manages a fleet:** fleet admins and fleet users log in at
    the fleet's own directory; each organization has an account that
    owns its registrations (D38).
12. **Approval defaults:** one approval per directory and per operator
    tenant; their user tenants and clusters need no second one (D36).
13. **Fleets of fleets:** later (§20); registering in several fleets
    covers it until then.

## 23. Implementation status

T0–T6 are implemented (T5: kind `jwt`; T6 through task 8b, the real
check with two organizations); T2b, T4b, T6b and T7 are not started;
T9 has tasks 1–6 (settings and the label; creating one's own tenant; automatic admission; open pools; the real check, passed on 2026-11-05; a tenant at first sign-in).
T8 (D75–D77) is implemented; its real check passed on 2026-11-03.
T11 (D91–D98, §12.6) has task 1: glidex-trust's wire for directory
offers (`OfferScope`, an optional tenant on the redeem, `admit` in its
answer), `AdmitRequest`/`AdmitAnswer` and the `admit` purpose, the end
with no tenant, a storage report entry's `admission`
(`StorageTenantReport.admission`; glidex's own `TenantReport` gains it in
task 3), and the cluster-side checks and
records (`check_redeem` by scope, `redeemed_directory` making a record
whole, `check_admit`, `admit`, `decide`, `ended`; `TrustedDirectory.whole`
with its pending and refused tenants). The fake directory redeems a
directory offer, opts tenants in and reads their status from reports.
Glidex's control plane still makes and redeems tenant offers only: its
directory refuses a directory offer at a tenant's opt-in, and an end
with no tenant ends the directory's trust and every admission of it.
Task 2 is built: at the directory, `TrustedCluster.whole` (the
cluster's admission setting; such a record stays when its last tenant
leaves, at opt-out and when the cluster ends a tenant's trust);
`glidex.directory.v1.ClusterTrustService` (`ListDirectoryClusters`,
`TrustCluster`, `UntrustCluster`; `GET`/`POST /directory/clusters`,
`DELETE /directory/clusters/{cluster}`; actions `readDirectoryClusters`,
and `trustCluster`/`untrustCluster` in `directory.tenants` with step-up);
the redeem shared with a tenant's opt-in (`redeem_offer`, by the offer's
scope: a tenant offer refused at `TrustCluster`, a directory offer at
`OptInCluster`); untrusting tells the cluster with no tenant. The
cluster's client registration is the record's, so a directory-wide record
has one. Tested against a cluster built from glidex-trust's pieces
(`trust_tests::a_directory_trusts_a_cluster_as_a_whole`). Task 3 is built: `OptInCluster` takes `{cluster}` with no offer for a
cluster trusted as a whole and sends the signed admit
(`POST /trust/v1/admit`, purpose `admit`, either pin); the answer's
status is kept, a `403` as refused (the call answers `403
opt_in_refused`; asking again is allowed, D97). `TrustedCluster.tenants`
holds only admitted tenants, so the feed, tokens, sessions and the
storage relay reach only those; `TrustedCluster.waiting` holds pending
and refused ones. Each report's `admission` per tenant (`TenantReport`,
admitted when left out) moves a tenant between them, audited as
`clusterAdmission`. `ListTenantClusters` gives each cluster's `status`
and `whole`, and with `available` the clusters the tenant could opt in
to; the directory's list gives each tenant's status. Opting out
withdraws a pending or refused opt-in too. Tested against the stand-in
cluster (`trust_tests::tenants_opt_in_to_a_cluster_trusted_as_a_whole`:
pending, approved by a report and then fed, refused and asked again,
withdrawn, the last tenant leaving). D99 is built with it: `TrustedCluster.auto_opt_in`, set at `TrustCluster`
or by `UpdateDirectoryCluster` (`PATCH /directory/clusters/{cluster}`),
`api::trust::auto_opt_in` (at once, and each feed round on the leader;
`ask_admission` shared with a tenant's opt-in); tested in
`trust_tests::a_directory_opts_its_tenants_in_by_itself` (tenants there
at trust, a later one at the next round, off and on again). Of task 5,
gxctl is built: `directory clusters | trust-cluster [--offer-file]
[--auto-opt-in] | cluster-set | untrust-cluster` (the offer read from a
file or a hidden prompt), `tenant opt-in --cluster`, `tenant clusters
--available`; the operator guide's clusters page. Task 4 is built: a glidex
cluster takes directory offers (D96). `OfferAdmission` with no tenant
makes one (`Offer.scope`, `admit`, its `cap` the default cap; gxctl
`admission offer --directory ISSUER [--admit open|approval] [--cap …]`);
`POST /trust/v1/redeem` checks an offer by its scope and, for a directory
offer, keeps its cap as the directory's default (table
`trusted_directory_caps`, `trust::DirectoryCap`) and answers `admit`;
`POST /trust/v1/admit` (`api::trust::admit`, action `admitTenant` in the
audit) admits under `open` with a copy of the default cap
(`admit_by_default`) or records the tenant pending, one entry per tenant
(D97); the reports carry pending and refused tenants with their
`admission`. `AdmissionService` gains `SetDirectoryAdmission` (`PUT
/admissions/directories/{id}/admission`: the setting and the default
cap, later admissions only), `ApproveOptIn` and `RejectOptIn` (`POST
/admissions/directories/{id}/approve|reject`, a report sent at once) and
`UntrustDirectory` (`DELETE /admissions/directories/{id}`: every tenant
leaves, the directory told with no tenant), all `manageAdmissions`
(step-up); `TrustedDirectory` shows `whole`, `admit`, `default_cap`,
`pending` and `refused`. gxctl: `admission directories | directory <dir>
[--admit] [--cap] | approve|reject <dir> <tenant> | untrust <dir>`; the
Admissions page's *Directories of other organizations* shows pending
opt-ins with **Approve** and **Refuse**, and **End trust**. Decided while
building: a directory or tenant is named by its `trusted-…` id or issuer,
and a tenant by its id or slug; a tenant offer with a setting is
refused; an admit for a tenant admitted here from elsewhere is refused.
Tested between two control planes
(`trust_tests::a_glidex_cluster_takes_a_directory_offer`: both settings,
asking again after a refusal, a cap change for later admissions only,
ending as a whole). Not yet: the Admissions page's offer form makes
tenant offers only (gxctl makes directory offers); its UI e2e. Task 5's
web UI is built: the directory's **Clusters** tab (`DirectoryClusters.tsx`:
the trusted clusters with how each admits, the automatic opt-in switch and
each tenant's status; trusting with a directory offer in a write-only
field; untrusting) and, on a tenant's page, the clusters its directory
trusts as a whole with **Opt in**, a pending or refused opt-in's status
and **Ask again**; tested in the UI e2e (`trust.spec.ts`, the cluster
calls mocked). Task 6, the real check, passed on 2026-11-18 (both halves;
spec/20-idp-checks.md, *Trusting a directory as a whole (T11)*). T11 is
implemented.
What follows is per milestone.

T0 is implemented on one host: a cluster that hosts directory `local`,
operated and owned by tenant `admin`, with tenant `default` holding the
projects from before tenants.

| Spec | Code |
|---|---|
| Directory, tenants, admissions, explicit members; tables and scopes (§4) | `src/tenants.rs`; `store/db.rs` (`Directories`…`TenantMembers`, `TableId::scope()`); `Project.tenant_id` in `src/tenancy.rs` |
| Schema, markers on every action, base policies, tenant and directory roles (§10) | `policies/`; `authz.rs` (`Tenant`, `Directory` entities, `every_action_has_exactly_one_marker`, `tenancy_boundaries`) |
| Tenancy context and memberships for every decision | `auth/mod.rs::complete_tenancy` (project tenants, tenant attributes, operator and admissions, memberships from members and links, `context.cluster`/`directory`/`tenant`) |
| Link boundary for host roles (D4) | `auth/mod.rs::is_member`; `api/access.rs::add_system_binding` (`422 not_operator_member`) |
| Admission on allocation (`useCluster`, D9) and tenant caps (D19) | `api/mod.rs::Caller::require_admitted` in VM, disk, network and router creates and VM starts; `state.rs::apply_quotas` (`403 tenant_quota_exceeded`) |
| Migration (§16 steps 1–4, 6–7) | `TenantStore::new` (bootstrap), `AuthService::migrate_tenancy`, `make_administrator`; bootstrap of fresh installs |
| Tenant and admission API on both transports (§14, §14.1) | protos `glidex/tenancy/v1/tenancy.proto`; `src/service/tenancy.rs`; REST `api/tenants.rs`; RPC `api/rpc/tenancy.rs` |
| gxctl `tenant`, `admission` on the generated connectrpc clients | `bin/gxctl/tenancy.rs`, `client::RpcTransport` |
| UI | capability checks on `Directory`/`Tenant` (`session.tsx`) |
| Tests | `tests/tenancy_tests.rs`; `cluster_tests.rs::rpc_writes_on_a_follower_reach_the_leader_with_their_trailers`; gxctl `rpc_clients_over_the_unix_socket`; unit tests in `authz.rs`, `tenants.rs`, `auth/mod.rs` |

Decided while building:
- **`Project in [Cluster, Tenant]`**, resources `in [Project]`: the
  cluster is the one deciding the request, so a cluster role covers the
  projects using that cluster as this cluster sees them. Each cluster only
  holds its own resources, so this reaches nothing elsewhere (§10.1 keeps
  the multi-cluster wording).
- **The resource's tenant is in the context** (`context.tenant`), which
  keeps the boundary one rule for every resource type.
- **Directory admins read and bootstrap tenants** of their directory
  (members, bindings), but act inside one only through a delegated
  tenant role (D15).
- **Step-up** applies to deleting tenants and to admissions; a personal
  token acting as its owner never counts as a recent login
  (11-security.md §7.5).

Closed out after T1 (the T0 parts):
- **UI**: Tenants (list, detail with members and tenant roles),
  Admissions, and a Tenant column on Projects (`pages/Tenants.tsx`,
  `TenantDetail.tsx`, `Admissions.tsx`).
- **`tenant_grants` (D25)**: `Network.tenant_grants` (`tenants` in
  `POST /networks` and `PUT /networks/{id}/grants`, gxctl `network
  grant --tenant`), `pci.allow[].tenants`; `base.network-grant` and
  `base.pci-grant` take them; `base.share-same-tenant` keeps project
  network shares inside a tenant, and an offer across tenants gets the
  answer a missing target does.
- **Every project's tenant is an entity** in each decision, whether or
  not the caller is a member of it: before, an operator acting through a
  cluster role on a tenant's project was refused `useCluster`.
- Names by id or slug where a tenant is named (`default_tenant`, grants).

- **Names unique per tenant (D24)**: **disks** since the storage
  family's port (G2, 10-images.md §8); **networks** since the network
  family's (G3): a network has an `id` (UUID), the key of its record, of
  Cedar's `Network` entity, of VM NICs and of IPAM. A project network's
  name is unique in its tenant, a host network's on the cluster; where a
  request names a network, a name resolves among host networks and the
  project networks of the projects the caller sees (or, for a VM's NICs,
  in its project's tenant), and one several have is `409 ambiguous`.
  Schema 4 (`store::migrate_network_ids`) gives existing networks an id
  derived from the name (`network::legacy_id`, UUID v5, so each server of
  a cluster derives the same one) and rewrites the NICs and IPAM rows; a
  migrated network keeps its OVN objects (`ovn_key`: `gx-<name>`), new
  ones are `gx-<id>`, and new node networks' bridges are `gxbr-<first 8
  of the id>`. An import gives a network a new id if one here has it.
  Metering rows from before keep the name as the network's subject id.
- **Projects named in a request (D24)**: `Caller::find_project` (used
  by `target_project` and the project routes) looks a key up as an id,
  else as a name among the projects the caller sees (`readProject`, or a
  link to the project, its tenant or the cluster); a name it sees
  several projects have is `409 ambiguous`. A project it can't see
  answers the same `404` (status and body) as a missing one, also on
  `GET /pci-pools?project=`. `POST /vms` and `POST /scheduler/preview`
  check the project (`createVm`, and admission on create) before a
  `gpus` request looks at its pools. Tests:
  `tenancy_tests.rs::a_project_of_another_tenant_answers_like_a_missing_one`.

Left for later, and why:
- **Per-cluster project quotas** and **guest credentials apart from the
  cluster** (their table is already directory-scoped): both only differ
  from today once a directory serves several clusters (T6).

**T1** (connector framework) is implemented on the same one-host shape.

| Spec | Code |
|---|---|
| Connector model, kinds, validation, D22 (§5, §13) | `src/directory/mod.rs` (`Connector`, `Kind`, `validate`, `ConnectorStore`); tables `Connectors`, `ConnectorSecrets`, `DirectoryKeys` (directory scope) |
| Data keys and KEK (§13, D21) | `src/directory/secrets.rs` (`Kek`, `seal`/`open`, `rewrap`); `auth.secrets_key` in `config.rs`; `#LoadCredential=secrets-kek` in the unit |
| KEK transfer to joining servers | `cluster/runtime.rs` (`SecretsKey`), `cluster/server.rs` (`join_ready` sends, `put_ca` installs after the CA key checks out), `state.rs::lend_secrets_key` (before `join/ready`) |
| File-defined connectors (§16 step 5) | `directory::file_connectors`: `file-pam` from `auth.pam`, `file-oidc` from `auth.oidc` (secret from `oidc-client-secret`), read-only |
| The `ExternalIdentity` path: rules, JIT, teams, `default_tenant`, MFA (`amr`/`acr`), D20 clamp | `auth/mod.rs::external_login`, `login_pam_with`, `oidc_for` (one client per connector, rebuilt when it changes); `directory/oidc.rs` (`ClientSecret::Stored`, `mfa`) |
| Discovery and per-connector routes (§6) | `api/access.rs` (`discover`, `connector_start`/`callback`/`device_start`/`device_poll`, `connector` on `/auth/login` and `/auth/token`) |
| `ConnectorService` on both transports (§14) | proto `glidex/directory/v1/connectors.proto`; `service/directory.rs`; REST `api/connectors.rs`; RPC `api/rpc/directory.rs`; actions under `directory.connectors` (`role.directory-admin`, step-up on writes) |
| gxctl and UI | `bin/gxctl/directory.rs` (`connector …`), `login --oidc --connector`, `auth login --connector`; a sign-in button per OIDC connector (`pages/Login.tsx`) |
| Tests | `tests/connector_tests.rs` (with LoginService, MFA, reauth checks, peer first sight, standalone rotation); `cluster_tests.rs::a_new_server_receives_the_secrets_key`, `the_secrets_key_rotates_on_every_server`; `network_tests.rs::host_networks_are_granted_to_tenants_and_shares_stay_in_one`; gxctl `connector_client_over_the_unix_socket`; unit tests in `directory/` and `authz.rs` (`tenant_grants_and_shares_within_a_tenant`) |

Decided while building:
- **File-defined connectors keep their identity keys** (`pam`,
  `oidc:<issuer>`) and member sources, so upgrading needs no re-keying;
  API connectors key identities `conn:<id>`.
- **ChaCha20-Poly1305 from `ring`** rather than XChaCha: `ring` is
  already a dependency, and random 96-bit nonces are safe for the few
  values a directory seals. Since glidex dropped `ring`, the same cipher
  comes from `aws-lc-rs`; the sealed format is unchanged, so stored
  secrets open as before.
- **The KEK defaults to a file next to the database** so a plain
  install keeps its secrets across restarts; without a path (embedding,
  tests) it is a one-off key, with a warning.
- **API-connector OIDC callbacks** are `/api/auth/c/<id>/callback`; the
  file connector keeps `/api/auth/oidc/callback`.

Closed out after T1:
- **`LoginService`** (`glidex/auth/v1/login.proto`: `Discover`,
  `StartDevice`, `PollDevice`, `PasswordToken`) on `service/login.rs`,
  which the REST twins (`/auth/discover`, `/auth/c/{id}/device…`,
  `/auth/token`) call too; RPC adapter `api/rpc/login.rs`.
- **MFA in decisions**: sessions record whether the login was
  multi-factor (`Session.mfa`, from the connector's `amr`/`acr` check);
  Cedar's `context.auth.mfa` (tokens, peer and PAM logins: `false`), so a
  site policy can say `forbid … unless { context.auth.mfa }`; `whoami`
  shows `mfa` and `directory_id`.
- **`Principal::directory_id()`** (constant `local` until T6).
- **Peers through the PAM connector (D23)**: a local user seen first on
  `api.sock` joins the host PAM connector's `default_tenant`; local
  identities already carry the node (`<name>@<node>`) in a cluster, and
  root and `glidex-admin` resolve to the operator tenant.
- **KEK rotation** (`gxctl cluster rotate-secrets-key`, `POST
  /cluster/rotate-secrets-key`, `rotateSecretsKey` in
  `host.cluster.critical`): the leader sends every other server the new
  key with the current one as its previous (`PUT
  /cluster/v1/secrets-key`, outside Raft), takes it, then re-wraps every
  data key in one write. Each server keeps the previous key
  (`secrets.kek.prev`) and opens a data key with whichever its `kek_id`
  names, so a rotation cut short loses nothing and can be run again. A
  KEK from the `secrets-kek` credential is rotated by changing the
  credential instead (`409`).
- **Connector management pages** (`pages/Connectors.tsx`).
- **Step-up and capability checks**: `/authz/check` answers `reauth:
  true`, and `/authz/allowed` a `reauth` list, for what only a fresh
  browser login would allow; the UI shows those actions and its re-login
  dialog runs when they're used.
- `auth/oidc.rs` moved to `directory/oidc.rs`.

Left for later: the acting tenant (the UI and gxctl asking which tenant
when a user is in several; projects say their own tenant today), TPM2
sealing of the KEK, and rotating the KEK with the CA.

**T2** (presets and invitations) is implemented: tasks 1–5 of §18, then
the follow-ups from testing against real Google Workspace and JumpCloud
tenants. The real-IdP checklist ([20-idp-checks.md](20-idp-checks.md)) is the
operator's to run. Task 2:

| Spec | Code |
|---|---|
| Preset framework (§5.1) | `src/directory/presets/mod.rs` (`Preset`: issuer spellings, authorization parameters, `ClaimRule`); `Connector::oidc_profile` (the browser's client, or with `device` gxctl's), `OidcState::with_preset`; `Kind::is_oidc` |
| `google` (D39): Workspace by `hd`, consumer accounts gated, `email_verified`, `trust_2sv` as MFA, public mail domains refused, D22 | `src/directory/presets/google.rs` (`GoogleSettings`, `Rule`); proto `GoogleSettings`, `GoogleAccounts`; `allowed_emails` in `AuthService::external_login` |
| Google's device client | `AuthService::oidc_device_for`; `service/login.rs::device_client` (`400 device_flow_unsupported`); the connector test's device-grant step |
| gxctl and UI | `gxctl connector add google`; the UI lists `google` connectors and offers them at login (its form is task 5) |
| Tests | `presets/google.rs` unit tests; `connector_tests.rs::google_*` against the mock IdP |

Task 3:

| Spec | Code |
|---|---|
| Invitations (D40, §6.1): the store, a secret's hash, single use, lifetime, pruning | `src/directory/invitations.rs` (`InvitationStore`, `InviteToken`); table `invitations` (directory scope) |
| Taking one at login | `AuthService::external_login_invited`: the user (with `jit` off too), tenant membership and the role link; `OidcState::start`/`callback` carry it in the login state |
| API on both transports | proto `glidex/directory/v1/invitations.proto` (`InvitationService`), `LoginService.InspectInvitation`; `service/invitations.rs`; RPC `api/rpc/directory.rs`, `api/rpc/login.rs`; REST `api/invitations.rs`, `POST /auth/c/{id}/start` in `api/access.rs`; Cedar `readTenantInvitations`, `manageTenantInvitations` |
| gxctl and UI | `gxctl invite list|create|revoke`; the tenant page's Invitations card (the link shown once); the signed-out page `/invite/<id>` (`pages/Invite.tsx`) |
| Tests | `invitations.rs` unit tests; `connector_tests.rs::invitations_let_one_known_person_in_once`; UI e2e `invitations.spec.ts` |

Tasks 4 and 5, and the follow-ups:

| Spec | Code |
|---|---|
| `jumpcloud` (§5.1): JumpCloud's issuer and scopes, groups in its claim (`memberOf`), an unstated email counted as verified | `src/directory/presets/jumpcloud.rs`; proto `JumpcloudSettings`; preset checks answer MFA and email verification (`presets::Checked`) |
| The connector form per preset | `pages/Connectors.tsx`: Google (Workspace or any account, the gate, `trust_2sv`, the device client and its secret), JumpCloud (groups claim), the redirect URI to register; `isOidcKind` for the login page and invitations |
| gxctl | `connector add jumpcloud` |
| Who signs in how (D17: one person through two connectors is two users) | `components/ui.tsx::SignInMethods`, `signInLabel` (a local account, or a connector by name): the tenant page's members and roles, a project's members, and the Access page's users; a membership says it came through a connector or an invitation |
| Several sign-in methods per user (§6.2) | `AuthService::link_external`; `POST /auth/link/c/{id}/start` and the callback's `After::Link` (`directory/oidc.rs`, `CallbackError` keeps the login's purpose); Cedar `manageOwnSignIns` (`base.own-sign-ins`, step-up); `UnlinkIdentity` (own or `manageUsers`, never the last, `end_sessions`); WhoAmI's user lists its identities; UI **Your account** (`pages/Account.tsx`, from the header's name) and the Access page's per-identity remove; `gxctl user link <user> <provider> <subject> [--all-nodes]` and `user unlink` (`bin/gxctl/access.rs`: a node's name resolved to its id, `--all-nodes` for a `pam`/`unix` account on every node; the user by id or a unique name) |
| Delete a user (§6.3) | `IdentityStore::delete_user` (one write), `UserService.DeleteUser`; never oneself or the last `system-admin`/`directory-admin`; the Access page's Delete |
| The first tenant-admin at tenant creation (§11) | `CreateTenantRequest.first_admin`, `invitation_link`; the Tenants page's create form |
| One Directory page (§15) | `pages/Directory.tsx`: Overview, Tenants, Users & roles, Connectors, Policies as tabs; `/tenants`, `/access`, `/connectors`, `/policies` lead to them; a local account's label names its host in a cluster (`<name>@<node>`, 14-clustering.md D13) |
| Per-host system roles (14-clustering.md §12.2) | `AddSystemBinding.node` links auditor, net-admin or host paths to one node's `Host`; `ListSystemBindings.node`; `gxctl system-binding … --node`; the Scope select on System roles and the node page's Roles on this host |
| Docs | the operator guide's Google, JumpCloud and invitations sections; [20-idp-checks.md](20-idp-checks.md) for the real providers |
| Tests | `presets/jumpcloud.rs` unit tests; `connector_tests.rs::jumpcloud_*`; UI e2e `connectors.spec.ts` |

**T3** (SCIM) is implemented: tasks 1–5 of §18. The JumpCloud checks of
[20-idp-checks.md](20-idp-checks.md) are the operator's to run. Task 2, managed
users and teams:

| Spec | Code |
|---|---|
| Managed records (§4, §8.3) | `auth::store::{Managed, DisabledReason}`: `User.{managed, email, disabled_reason}`, `Team.managed`; proto `User.{managed_by, external_id, email, disabled_reason}`, `Team.{managed_by, external_id}` |
| `provisioning` and `group_mode` (§8.1, D43) | `directory::{Provisioning, GroupMode}`, `Connector::validate` (`scim` for `oidc` and `jumpcloud`, with `jit` off; `auto` only when provisioned); proto `Connector.{provisioning, group_mode}`; gxctl `--provisioning`, `--group-mode` |
| D20 in one write | `IdentityStore::deprovision`: disabled, sessions, personal tokens, the connector's memberships; an administrator's stop stays the reason |
| Field ownership (§8.3) | `service/access.rs`: `409 managed_by_connector` for a managed user's name, enabling one its IdP disabled, deleting an enabled one, a managed team's name or deletion, and a provisioned connector's memberships; an administrator may disable a managed user |
| Deleting a connector (§8.3) | `IdentityStore::release_connector` (one write); `DeleteConnectorRequest.users` (`disable` / `detach`), `DeleteConnectorResponse.{users, teams}`; gxctl `connector remove --detach-users`; the Connectors page asks for a SCIM connector |
| UI | the Access page: "managed by `<connector>`", "disabled by its IdP", no Enable or Delete where the IdP decides; a managed team shows where it comes from and can't be deleted |
| Tests | `connector_tests.rs::managed_users_and_teams_belong_to_their_connector` |

Task 3, SCIM tokens:

| Spec | Code |
|---|---|
| `gxs_` tokens (§8.1, D21) | `directory/scim_tokens.rs` (`ScimTokenStore`: keyed by the token's SHA-256, 1–365 days (180), five live per connector, `verify` for one connector); table `scim_tokens` (directory scope) |
| API on both transports | `ConnectorService.{List,Create,Revoke}ScimToken`, actions `readScimTokens` (`directory.read`) and `manageScimTokens` (`directory.connectors`, step-up); `409 not_provisioned`; the token is audited by id, never itself; deleting a connector removes its tokens |
| gxctl and UI | `gxctl connector scim-token list|create|revoke`; the connector form's Provisioning and Groups, the SCIM dialog (the endpoint URL, tokens, the new one shown once) |
| Tests | `scim_tokens.rs` unit tests; `connector_tests.rs::scim_tokens_are_minted_for_a_provisioned_connector`; UI e2e `connectors.spec.ts` |

Task 4, the SCIM server:

| Spec | Code |
|---|---|
| The protocol (§8.1) | `directory/scim.rs`: `eq` filters, users' and groups' attributes, PATCH as Entra, Okta and JumpCloud send it (`"False"`, paths, filter paths, value lists), resources' JSON, pages ≤ 200, SCIM errors, `/ServiceProviderConfig`, `/Schemas`, `/ResourceTypes` |
| Endpoints | `api/scim.rs` under `/scim/v2/c/{id}/` (public routes: the `gxs_` token is checked there, and the global layer skips its principal): `401` for any wrong token, `403` when not provisioned, 20 requests/s with a burst (`429`, `Retry-After`), 1 MiB bodies (`413`); audited as `system:scim:<id>` (`AuthService::audit_system`) |
| One write per request | `IdentityStore::scim` (`ScimTx`): the user, D20 (`deprovision_in`), its groups and teams (`sync_teams`), and its tenant (`tenants::add_member_in`) |
| D41 | `IdentityStore::scim_login`; `AuthService::external_login_invited` takes that path for a SCIM connector (no JIT, no invitations, no login-time group sync); `link_external` refuses a SCIM or pulled connector; `POST /Users` adopts a JIT user of the same connector |
| D42 | `active` off disables (D20), on enables only what SCIM disabled; `DELETE /Users/{id}` disables and ends the link (`managed` cleared, the user leaves its groups) |
| D43 | `scim_groups` (directory scope); `ScimTx::sync_teams`: `auto` teams by group id (renamed with it, detached when it goes), `mapped` through `group_teams` |
| Tests | `scim.rs` unit tests; `connector_tests.rs::scim_provisions_users_and_groups_as_jumpcloud_does`, `scim_adopts_jit_users_and_maps_groups_to_teams` |

Task 5, docs and the UI e2e:

| Spec | Code |
|---|---|
| Operator guide | `operator-guide/authentication.md`, "Provisioning with SCIM": the connector, tokens, JumpCloud's Identity Management, what deactivating and removing do; "Making the endpoint reachable": a reverse proxy, or a Tailscale Funnel of the SCIM path alone (Funnel publishes only ports 443, 8443 and 10000, so it fronts the web UI's 5173) |
| Real-IdP checks | [20-idp-checks.md](20-idp-checks.md) "JumpCloud SCIM" |
| UI e2e | `connectors.spec.ts`: a SCIM connector's token; users and groups pushed over SCIM show as the connector's, and its deactivation as the IdP's |

**T5** (workload federation, kind `jwt`) is implemented: tasks 1–4 of
§18. The GitHub Actions check of [20-idp-checks.md](20-idp-checks.md) is the
operator's to run. Task 2, federations:

| Spec | Code |
|---|---|
| Records (§9, D50) | `directory/federation.rs`: `Federation`, `Rule` (exact claims, pinned to `repository` / `project_path` / `sub`, no `*`, `ttl_secs` 60–3600), `FederationStore` (table `federations`, directory scope; 20 per tenant, 50 rules each) |
| D49's issuer | `federation::Issuers`: discovery (its `issuer` must be the federation's) and JWKS, `https`, public addresses only (`PublicOnly` resolver, IP literals checked) unless `auth.federation.allow_private_issuers` (loopback mocks in tests), cached an hour, read again for an unknown key id at most once a minute; a federation is refused when its issuer can't be read |
| API (D51) | `glidex/directory/v1/federations.proto`, `FederationService` on both transports (`service/federations.rs`, `api/federations.rs`), `/tenants/{id}/federations…`; actions `readTenantFederations` (tenant auditors, tenant admins, directory readers) and `manageTenantFederations` (tenant admins, directory admins; step-up); rules' service accounts must be the tenant's |
| gxctl | `federation list|show|add|enable|disable|remove` (`--match`… `--service-account`, or `--rules-file`) |
| Tests | `federation.rs` unit tests; `connector_tests.rs::federations_are_a_tenants_and_checked_when_made` |

Task 3, the exchange:

| Spec | Code |
|---|---|
| `POST /auth/exchange` (§9) | `api/exchange.rs` (public; form or JSON; `Cache-Control: no-store`); `directory/exchange.rs`: RFC 8693's `grant_type` and `subject_token_type`, `federation=<tenant slug>/<id>`, 30 a minute per federation (`429 slow_down`) |
| D49 | the issuer's cached keys (`Issuers::keys`, read again for an unknown `kid`), RS256 or ES256, `iss` and `aud` the federation's, `exp`, `iat`, `nbf` with 60 s leeway, at most an hour long |
| D50 | the first rule whose exact claims hold; its service account still the tenant's and live; every refusal the same `400 invalid_grant`, the reason in the audit (`system:federation:<slug>/<id>`, `exchangeToken`) |
| D48 | `FederatedTokens::mint` refuses a `jti` (or the token's hash) already exchanged; `AuthService::federated_principal`: the service account's `Token` as principal, while the federated token, the service account, the enabled federation and the rule's fingerprint hold; `Principal.federated` in audit; TTL the rule's, never past the service account's expiry |
| Tests | `connector_tests.rs::a_workload_token_is_exchanged_once_for_its_service_account` against the mock issuer |

Task 4, UI and docs:

| Spec | Code |
|---|---|
| UI | `components/FederationsCard.tsx` on the tenant's page: the federations with their rules, enable / disable / delete; adding one (GitHub Actions and GitLab presets, the audience, rules of exact claims, the tenant's service accounts to pick from, the lifetime); how a job uses it (the exchange, for GitHub with its OIDC request) |
| Operator guide | `operator-guide/authentication.md`, "Workload federation": what it gives and when it ends, gxctl, the exchange, and GitHub Actions, GitLab CI and Kubernetes examples |
| Real check | [20-idp-checks.md](20-idp-checks.md) "GitHub Actions workload federation", through a tunnel that publishes only the exchange and `whoami` |
| UI e2e | `federation.spec.ts`: a federation made on the page against an issuer the test serves, a job's JWT exchanged and used, another job refused, and the token ended by disabling it |

**T4** (pull sync from Google Workspace) is implemented: tasks 1–5 of
§18. The checks of [20-idp-checks.md](20-idp-checks.md) against a real
Workspace are the operator's to run. Task 2, the runs:

| Spec | Code |
|---|---|
| Settings (§8.2) | `directory::{Provisioning::Pull, SyncSettings}` (`interval_minutes` ≥ 5, `max_disable`, `admin_email`, `groups` 1–50, `ssh_keys_field`); `Connector::validate`: a Workspace `google` connector, `jit` off; proto `Connector.{sync, sync_status}`, `SyncSettings`, `SyncStatus`; gxctl `--provisioning pull --sync-admin … --sync-group …` |
| Runs | `directory/sync.rs`: a `Source` reads a `Snapshot` (users, groups with members); `plan` (who is in, `Op`s, the groups by glidex id); `apply` through `ScimTx` in writes of ≤ 500, then the groups and D43's teams; `spawn`: due connectors every 30 s where writes go (`can_write`); one run per connector at a time |
| D44 | `IdentityStore::pull_login` (subject only); `Op::Adopt` for a user who logged in before; `link_external` refuses a pulled connector; a suspended person without an account gets none |
| D45 | `DisabledReason::Sync`; `Op::Disable` (D20) and `Op::Enable` (only what the pull disabled) |
| D46 | the source's errors record `failed` and change nothing; more than `disable_limit` (10 %, at least 5) records `blocked` with `would_disable`; `SyncConnector {confirm}` (`confirmConnectorSync`, step-up) runs once without the stop |
| Status and API | `connector_sync` (directory scope, `SyncStatusStore`); `ConnectorService.SyncConnector` (`syncConnector`), `POST /connectors/{id}/sync`; audited as `system:sync:<id>`; gxctl `connector sync <id> [--confirm]`, `connector show` |
| Tests | `sync.rs` unit tests; `connector_tests.rs::a_pull_follows_the_directory_and_stops_before_removing_many` (a fake source: `AuthService::set_sync_source`) |

Task 3, Google's source:

| Spec | Code |
|---|---|
| D47 | `directory/google_directory.rs`: the sealed secret `service_account_key` (a google connector's, listed only when it pulls: `Connector::secrets_in_use`); an RS256 assertion (`iss` the service account, `sub` `sync.admin_email`, the two read-only scopes) exchanged at Google's token endpoint (RFC 7523); the access token cached in memory until a minute before it expires |
| Reads (§8.2) | `groups/{email}` (id, name), `groups/{email}/members?includeDerivedMembership=true` (users only, every page), `users/{id}` (`projection=custom` with the SSH key field's schema, else `basic`); suspended or archived is inactive; `429` and `5xx` retried four times with backoff; any other answer fails the run with Google's message (D46) |
| Connector test | the steps `service_account_key`, `token` and one `group` per named group |
| Tests | `google_directory.rs` unit tests; `connector_tests.rs::a_google_pull_reads_the_directory_api` against a mock of Google's token and Directory endpoints (the connector's loopback `issuer`) |

Task 4, UI and docs:

| Spec | Code |
|---|---|
| UI | `pages/Connectors.tsx`: Provisioning per kind (SCIM for `oidc` and `jumpcloud`, Directory sync for a Workspace `google`), the pull's settings, **Set service account key** (a JSON file, never shown), each pulled connector's last run (`SyncLine`), **Sync now**, and **Review blocked sync** (who it would disable, then a confirmed run) |
| Operator guide | `operator-guide/authentication.md`, "Directory sync from Google Workspace": the Admin SDK, a service account and its JSON key, domain-wide delegation with the two scopes, the administrator it acts as, gxctl and the web UI, the safety stop |
| Real-IdP checks | [20-idp-checks.md](20-idp-checks.md) "Google Workspace directory sync" |
| UI e2e | `connectors.spec.ts`: a pulled connector from the form, and a run that fails without its key, saying why |

Task 5, SSH keys from Google:

| Spec | Code |
|---|---|
| The key field (§8.2) | `sync.ssh_keys_field` (`<schema>.<field>`): the users are read with that custom schema; `google_directory::public_keys` keeps OpenSSH public keys only (known types, base64, ≤ 16 KiB, ≤ 32, no repeats) |
| On the user | `Managed.ssh_keys`, set by each run (a change is an update); SCIM's attributes leave them alone |
| "My SSH keys" | `UserService.GetMySshKeys` answers them, `source: connector:<id>`, when the host has no local login for the user (a local account's keys come first, `source: local`); the credential form says where they came from |
| Tests | `google_directory.rs::only_public_keys_are_kept`; `connector_tests.rs::a_google_pull_reads_the_directory_api` |

**T6** (directories and clusters apart) is in progress: tasks 1–3 of §18,
tasks 4 and 5, and task 6a.

Task 2, issuer and keys (also 29-workload-identity.md WI0's issuer):

| Spec | Code |
|---|---|
| D52 | `Directory.issuer`, fixed by `TenantStore::set_issuer` when the directory first signs (`api::issuer::sign`); until then `api::issuer::issuer_url`: `auth.issuer_base` (`config::issuer_base`), else the web UI's published address (`VmManager::ui_url`), plus `/d/<directory>`; glidex-ui serves `/d/…` from the control plane, without its own `Cache-Control` |
| D53 | `directory/issuer.rs`: `signing_keys` (directory scope), ES256 on P-256 (aws-lc-rs, since #353; stored keys unchanged), the private scalar sealed with the directory's data key (`secrets::seal`, field `signing-key`); `rotate_signing_key`, `maintain_signing_keys` (a key when there is none, a new one after 30 days, retired keys deleted 13 h after retirement), `jwks`, `sign_jwt`; `issuer::spawn` runs the upkeep every 10 minutes on the leader or a standalone host |
| Discovery | `GET /d/{dir}/.well-known/openid-configuration` and `GET /d/{dir}/jwks.json`, public, `Cache-Control: public, max-age=300`; `404` for another directory, `503 no_issuer` without a public address |
| API | `SigningKeyService.ListSigningKeys` (`readSigningKeys`, `GET /directory/keys`) and `RotateSigningKey` (`rotateSigningKey`, step-up, in `directory.keys` of `role.directory-admin`; `POST /directory/keys/rotate`); gxctl `directory keys [rotate]` |
| Tests | `issuer.rs` unit tests (a token verified with `jsonwebtoken` against the JWKS, rotation and retention, separate directories); `connector_tests.rs::a_directory_publishes_its_issuer_and_keys` |

Task 3, the directory as OpenID provider:

| Spec | Code |
|---|---|
| D54 | The built-in public client `gxctl` (`directory/op.rs::GXCTL`): the code flow with PKCE S256 and a loopback redirect (`op::loopback_redirect`, RFC 8252 §7.3), and the device grant. Clusters as clients come with the handshake (task 5) |
| Endpoints | `api/op.rs`, under each issuer: `GET /d/{dir}/authorize` (the browser's session at this host approves; without one, `303 /?next=…` for the web UI to log in and come back), `POST /d/{dir}/device_authorization`, `POST /d/{dir}/token` (`authorization_code`, `refresh_token`, `device_code`; `resource=urn:glidex:cluster:<id>` adds an access token), `POST /d/{dir}/revoke`; the web UI's `POST /d/{dir}/device/inspect` and `…/device/answer` (signed in, never a token); all in the discovery document. Codes and device grants live in memory on the server that issued them (`op::Pending`), 5 and 10 minutes, single use |
| D55 | ID tokens (`aud` = the client, `sid`, `auth_time`, `amr`, 1 h); access tokens (`typ: at+jwt`, `aud` = the cluster id (a standalone host's own random `standalone-<uuid>`, made once in `meta`), `auth.access_token_ttl_minutes`, default 60, 5–720); refresh tokens `gxr_…` in `refresh_tokens` (directory scope) by SHA-256, chained by `family`: each use replaces the token, a replaced one coming back ends the chain (audited `directoryRefresh` `refresh_reused`); 30 days unused, at most 90 days, or the user's connectors' `token_max_days` unless one provisions them; ended when an administrator disables the user or ends its sessions, refused for a disabled user |
| D56 | `api::op::access_principal`: a bearer JWT of a directory hosted here, its key published, `iss` its fixed issuer, `aud` this cluster, its chain alive, the user enabled; `Method::Directory`, `mfa` from the token, step-up from `auth_time` |
| Tests | `op.rs` unit tests (redirects, PKCE vectors of RFC 7636, codes, device grants, rotation and reuse, limits); `connector_tests.rs::the_directory_logs_gxctl_in_and_this_cluster_takes_its_tokens` |
| gxctl (D57) | `auth login --directory [ID]` (`bin/gxctl/dirlogin.rs`): the device grant, the profile's `directory` (the refresh token, the `resource`, when the access token expires) and the access token as its `token`; `refresh_if_due` before each run renews it 2 minutes before it expires, sending no credential |
| Web UI | `/device` (`pages/Device.tsx`): a user code, checked and approved or denied by the signed-in user; `/?next=/d/…` goes back to the authorize request after a login (`session.tsx`); e2e `device-login.spec.ts` |

Task 4a, records in one directory:

| Spec | Code |
|---|---|
| D58 | `User.directory_id` and `Team.directory_id` (`local` by default, so older records need no migration); `Principal::directory_id`: its user's, or its token's (`AuthService::token_directory`: the owner's, or the service account's project's tenant's); users made by a connector's login (`user_for_identity_in`), SCIM (`ScimTx::directory`) or a pull get the connector's directory, by the API the caller's |
| Context | `Caller::directory_ent`: every directory request (users, teams, connectors, tenants, tokens, signing keys) is about the caller's directory; `complete_tenancy` decides it as the resource's (a `Directory`, or its tenant's), else the caller's, and adds each involved directory with its owner tenant (`Snapshot::directories`, `owner_of`) |
| Filters | lists keep the caller's directory (`list_users`, `list_teams`, `list_tokens`, `list_connectors`, `list_tenants`); another directory's user, team or connector answers `404` (`user_here`, `team`, `get_visible`); tenant slugs resolve in the caller's directory (`TenantStore::resolve_in`) and are unique there (`create_in`) |
| Membership | `AuthService::principal_directory`: members and role holders of a tenant, team or project must be of its directory (another's answer as missing, `400`) |
| Tests | `connector_tests.rs::hosted_directories_dont_see_each_other` (a second directory made with `TenantStore::create_directory`) |
| D74 | Table `directory_audit` (63, directory scope); `AuthService::write_audit` (by the principal's directory, `auth::is_hosted`; `system_directory` for `directory:`, `system:scim:`, `system:sync:`, `system:federation:` actors); `IdentityStore::{append_directory_audit, directory_audit, remove_directory_audit}`, `prune_audit` pruning both; `ReadAuditRequest.directory` (REST `?directory=`), `service::access::read_directory_audit` (`readDirectoryAudit`, `directory.read`); `DeleteDirectory` removes it; gxctl `audit --directory`; the web UI's Audit page for a hosted directory's readers, its capabilities checked on the caller's `Directory` (as the server checks them) |
| Tests | `connector_tests.rs::a_hosted_directory_keeps_its_own_audit` |

Task 4b, creating directories:

| Spec | Code |
|---|---|
| D59 | `glidex.tenancy.v1.DirectoryService` (`service/directories.rs`): `ListDirectories` (`listDirectories`, `GET /directories`), `CreateDirectory` and `DeleteDirectory` (`manageDirectories`, step-up, in `cluster.directories` of `role.system-admin`); create makes the directory and its owner tenant in one write (`TenantStore::create_directory`), its first signing key, and the invitation (`role.tenant-admin` of the owner tenant, sign-in `passkey`), the link from the web UI's published address; delete refuses `local` and a directory with users, connectors or projects (`directory_not_empty`), and removes its tenants, invitations, keys and data key; gxctl `directory list|create|delete` |
| Tests | `connector_tests.rs::the_operator_creates_and_deletes_directories` |

Task 4c, passkey-first invitations and login routing (server side):

| Spec | Code |
|---|---|
| D60 | An invitation whose connector is `passkey` (`auth::passkeys::PROVIDER`): `/auth/invitation` answers `connector_kind: passkey`; `POST /auth/invitation/passkey/start {invitation}` gives creation options for a user still to be made (`Purpose::Invite`, the email as its name); `…/finish {invitation, credential}` checks the credential, takes the invitation by its link alone (`InvitationStore::take_by_link`), makes the user in the invitation's tenant's directory with that passkey as its identity, gives the invitation's role (and `role.directory-admin` for an owner tenant's administrator), and answers as a passkey login (session, `mfa`) |
| D61 | `LoginService.Discover` takes `directory` and answers it: the directory asked for if it exists, else the one whose single enabled connector takes the email's domain (`allowed_domains`, `domains`), else `local`; its connectors only. `GET /auth/methods?directory=<id>` is that directory's login page (`pam` only for `local`, D23); an unknown id answers as `local` does |
| Tests | `passkey_tests.rs::a_new_directorys_first_admin_signs_in_with_a_passkey`; `connector_tests.rs::logins_find_their_directory_without_listing_them` |

Task 4d, the web UI and docs:

| Spec | Code |
|---|---|
| UI | `pages/Directories.tsx` (`/directories`, menu **Hosting**, with `listDirectories`; create with `manageDirectories`, the invitation link shown once; delete); `pages/Invite.tsx` creates the invitee's passkey for a passkey invitation (`api.acceptPasskeyInvitation`); `/login/<directory>` loads that directory's methods (`session.tsx`), and the host's login page has **Your email** (`/auth/discover`) sending an organization's people to their directory's page |
| Docs | the operator guide's "Hosting other organizations' directories"; 07-web-ui.md routes |
| UI e2e | `hosted-directories.spec.ts`: a directory created on the Hosting page, its administrator's passkey in another browser (virtual authenticator), only themselves in its users, its Audit page (*All (my directory)*: their sign-in, not the operator's entries), its login page |

Task 5a, peer assertions and offers:

| Spec | Code |
|---|---|
| D63 | The cluster key: `directory/issuer.rs`'s keys under owner `CLUSTER_OWNER` in `cluster_keys` (cluster scope), made and rotated by the same upkeep; `directory/peer.rs`: `assertion` (ES256, `typ: glidex-peer+jwt`, `iss`, `aud`, `purpose`, 60 s, `jti`), `verify` against a pinned JWKS (time from the caller's clock, the purpose, at most 60 s, once: `Replays`), `post` (HTTPS with the server's leaf pinned by SHA-256, `ClientTls::with_trust`) |
| D64 | `tenants::Offer` in `admission_offers` (cluster scope: tenant slug, directory issuer, cap, the secret's hash, expiry, `redeemed_at`); `AdmissionService.OfferAdmission` / `ListOffers` / `RevokeOffer` (`/admissions/offers`); `trust::OfferToken` (`gxo_…`): cluster id and name, `api` (`cluster.api_url`, else the web UI's host on the API's port), the API certificate's SHA-256, tenant, directory, offer id and secret; gxctl `admission offer|offers|revoke-offer` |
| Tests | `peer.rs` and `trust.rs` unit tests; `connector_tests.rs::an_admission_is_offered_to_another_directorys_tenant` |

Task 5b, redeeming and ending trust:

| Spec | Code |
|---|---|
| D65 | `trust::TrustedDirectory` (`trusted_directories`, cluster scope: issuer, its id there, its API and certificate pin, its JWKS, the admitted tenants as `RemoteTenant`s; its records' id `trusted-<hash>`) and `trust::TrustedCluster` (`trusted_clusters`, directory scope: the cluster's id, name, API, pin, JWKS, opted-in tenants; also its client registration); at the cluster `POST /trust/v1/redeem` (`api/trust.rs`: the offer open, its secret, issuer and tenant as offered, the assertion against the JWKS sent; the offer spent first, then the trusted directory, `TenantStore::admit_remote`, and the cluster key's JWKS in the answer); at the directory `TenantService.OptInCluster` (`manageTenantClusters`, step-up: the token's directory and tenant checked, the issuer fixed, a signed redeem with the cluster's certificate pinned) and `ListTenantClusters`; `AdmissionService.ListTrustedDirectories` |
| D66 | `TenantService.OptOutCluster` and `POST /trust/v1/end` at the cluster; `RemoveAdmission` of a remote tenant and `POST /d/{dir}/trust/v1/end` at the directory; each side forgets its record when the other tells it; one `403 trust_refused` for every refused peer request, the reason audited |
| CLI | gxctl `admission offer|offers|revoke-offer|directories`, `tenant clusters|opt-in|opt-out` |
| Tests | `trust_tests.rs::an_offer_is_redeemed_between_two_control_planes` (two control planes over HTTPS in one process: wrong tenant, wrong directory, twice, unsigned, expired, both sides' records, opting out) |

Task 6a, the feed, the replica and trusted directories' tokens:

| Spec | Code |
|---|---|
| D67 | At the directory `POST /d/{dir}/feed/v1 {cluster_id, revision}` (signed by the cluster's key, `purpose: feed`): `api::trust::snapshot_for` builds rows (`trust::Row`: table, key, value) of `tenants` opted in to that cluster, their `projects`, `tenant_members` and `policy_links`, and the `users` and `teams` they name (users cut to id, name, `disabled`; teams without `managed`), plus the directory's JWKS; `revision` is their SHA-256 (`trust::revision_of`), over JSON whose objects have their keys in order (`sorted`), so a reader that keeps key order and one that sorts them hash the same text (hyperstor-meta built without serde_json's `preserve_order` refused every changed feed); `304` when the cluster's is current |
| D68 | At the cluster `api::trust::pull_feed` (every 30 s on the leader or a standalone host, `spawn_feeds`): the revision checked against the content, `localize` (users, teams and tenants named as the trusted directory's `trusted-<hash>`; only its admitted tenants' projects, members and links, and only tenant roles on those tenants or project roles on their projects), `TrustStore::apply_feed` (one write: the last feed's rows out, these in, refusing to overwrite any record that isn't that directory's replica; `feed_state`, cluster scope), the policies reloaded, the directory's keys updated; `drop_replica` when trust ends |
| D69 (tokens) | The directory's token endpoint gives access tokens for a `TrustedCluster` to members of its opted-in tenants (else `invalid_target`); the cluster takes them (`api::op::trusted_access_principal`: picked by `iss`, verified with its last feed's JWKS, `aud` its cluster id, the user in the replica and enabled). A standalone host's cluster id is now `standalone-<uuid>` (`TenantStore::standalone_id`), so no two hosts take each other's tokens |
| Tests | `trust.rs::a_feed_never_overwrites_this_hosts_records`; `trust_tests.rs::the_feed_brings_a_trusted_directorys_people_to_the_cluster` (before a feed refused, after it the replica and a member's token working with her project role, a non-member refused, `304`, disabling reaching the cluster) |
| Not yet | gxctl reaching another organization's cluster with its own directory's login (task 8) |

Task 6b, browser logins at a trusted directory:

| Spec | Code |
|---|---|
| D69 (sessions) | The redeem's answer carries the cluster's `ui_callback` (`<web UI>/api/auth/t/<trusted id>/callback`, `api::trusted_login::callback_url`: the published UI address, else the first allowed origin), kept on the `TrustedCluster`. At the directory, `authorize` and `token` take client `cluster:<id>` (`api::op::Client`): only its registered callback; only members of the tenants opted in to it (refused at `authorize` with `access_denied`, at `token` and each refresh with `invalid_grant`); the token request authenticated by a client assertion signed with the cluster key (`peer::verify_client_assertion`, RFC 7523: `iss` = `sub` = the client id, `aud` the issuer, single use); the chain bound to the browser session that approved it (`Grant.session`). At the cluster, `GET /auth/t/{trusted}/start` (PKCE, `state` and a Lax cookie binding the browser, `trust::PendingLogins`, 10 min) and `…/callback` (the code exchanged over the directory's pinned certificate, `peer::post_unsigned`; the ID token checked against the last feed's JWKS, `aud` = the client id, the nonce; its user in the replica and enabled; a session of method `directory` with its `sid`). `/auth/methods` lists `trusted_directories` and the login page offers "Sign in with `<tenant>`" for each |
| D67, D68 (ended `sid`s) | A chain's end is kept 12 h (`ended_sids`, table 62, directory scope: `RefreshTokens::end_where` for revoke, reuse, expiry, disabling and the session's logout, `end_session`); the feed carries this cluster's client's (`Snapshot.ended_sids`, in the revision); the cluster drops the sessions made from them. Users missing from the replica or disabled there have no session already |
| Tests | `op.rs::a_sessions_chains_end_with_it_and_are_remembered`; `trust_tests.rs::a_browser_logs_in_to_the_cluster_at_its_directory` (the login page's directory, Bob refused at his directory, another callback refused, no client assertion refused, another browser refused, Erin's session at north, ended by her logout at acme with the next feed) |
| D72 | `AuthService::end_session_hash` queues a trusted directory's session's `sid` (`trust::EndedChains`, at most 1000); on every server, `api::trust::end_chains` posts each to its directory (`POST /d/{dir}/trust/v1/logout`, `purpose: logout`); at the directory `logout_at_directory` checks the assertion against the `TrustedCluster`'s key and ends only that client's chain (`RefreshTokens::end_client_family`), `204` either way, audited as `endClusterSession` when it ended one |
| D73 | `push_report` sends `ui_callback` (`trusted_login::callback_url`); `api::trust::report` registers it when it is an `http(s)` URL (`valid_callback`) and differs, audited `registerCallback` |
| Tests | `trust_tests.rs::logging_out_at_the_cluster_ends_the_directorys_chain`, `a_changed_web_ui_address_is_registered_again` |
| UI e2e | `two-organizations.spec.ts`, on two more scratch control planes with their own web UIs over HTTPS (`e2e/scripts/start-peers.sh`): an offer made on north's Admissions page and accepted on acme's tenant page, north's feed, *Sign in with Acme* at north and back, logging out there ending the chain at acme (D72), and north's report on acme's tenant page (D70) |

Task 6c, accounts in one browser:

| Spec | Code |
|---|---|
| D71 | `api::accounts`. `gx_accounts` holds `d:<directory>` and `s:<directory>:<session>` entries, the active account's directory among them, so that a logout or a lapsed session keeps it listed. It is `HttpOnly`, `SameSite=Strict`, `Path=/api/auth/accounts` and 30 days long. Reading it, `held`: (1) checks each other session without touching it (`AuthService::peek_session`, so each keeps its own idle limit), takes its directory from its user rather than from the cookie, and lists a lapsed one signed out; (2) ends a second session in the active account's directory; (3) keeps at most 5. The endpoints are `GET /auth/accounts`, `POST /auth/accounts/switch`, `add`, `remove` and `logout-all`. They are public; writes need an `Origin`, and the middleware's CSRF check when a session is active. A switch is audited as `switchAccount` by the account switched to. Ending a session (`AuthService::end_session_hash`) also ends the directory chains it approved. In the web UI: the header's `AccountMenu` (the user's name: the active account, Account settings, Switch to, Add another account, Sign out of all), the Account page's and the login page's `AccountList`, and a `storage` event that reloads the other tabs after a switch |
| Tests | `accounts.rs::the_list_cookie_takes_only_what_it_writes`; `tenancy_tests.rs::a_browser_holds_accounts_in_several_directories` (no Origin, a wrong CSRF value, adding, switching both ways, a directory not held, a lapsed session listed signed out, removing, signing out of all); UI e2e `accounts.spec.ts` (a new directory's first administrator added in the same browser by invitation and passkey, switching from the header both ways, removing on the Account page) |

Task 6d, reports back:

| Spec | Code |
|---|---|
| D70 | After each feed pull (`spawn_feeds`), `api::trust::push_report` posts `POST /d/{dir}/feed/v1/report {cluster_id, report}`, signed with the cluster key (`purpose: report`). `report_for` builds one `trust::TenantReport` per admitted tenant of that directory: suspended or not, the cap, and the use of its projects here (projects, VMs and running VMs, disks and their GiB, networks; `VmManager::usage` per project). At the directory, `api::trust::report` checks the assertion against the `TrustedCluster`'s key, keeps only its opted-in tenants, stamps its own time, and stores it as `TrustedCluster.report`. `TenantCluster.report` (`TenantClusterReport`) carries it in `ListTenantClusters`; `gxctl tenant clusters` prints it, and the tenant page shows it in *Clusters of other organizations* (`readTenantClusters`). Docs: the operator guide's clusters page (feeds, sign-in, reports, port 8841 both ways), the user guide's logging-in page (an organization's sign-in, "Sign in with", several accounts) |
| Tests | `trust_tests.rs::the_cluster_reports_its_tenants_back` (the report at the directory and in the tenant's cluster list; another tenant in it dropped; unsigned refused) |

Task 7a, staleness:

| Spec | Code |
|---|---|
| D13 | A feed answer (new content, or `304`) records when the directory last answered (`FeedState.checked_at`, written at most once a minute, `TrustStore::mark_checked`); `TrustStore::lag` is the time since. `TrustedDirectory.max_staleness_minutes` (else `trust.default_max_staleness_minutes`, 60) is the limit; `api::trust::freshness` compares them, refusing an id it can't resolve. The API middleware refuses a principal of a trusted directory past its limit with `401 directory_stale`, but on `/auth/…` (to see who one is and log out), and adds `X-Glidex-Directory-Lag: <seconds>` once the lag passes 90 s (three missed pulls). `AdmissionService.SetTrustedDirectory` (`PATCH /admissions/directories/{id}`, `manageAdmissions`) sets the limit; `ListTrustedDirectories` shows the limit, the last feed, the lag and `stale`; gxctl `admission directories` and `admission staleness <directory> <minutes>` (or `default`) |
| Tests | `trust_tests.rs::a_directory_out_of_reach_too_long_is_refused` (no header while fresh; the lag once behind; past a 1-minute limit refused but on `/auth/whoami`, the cluster's own administrator unaffected; the next feed restoring it; back to the default) |
| Not yet | API tokens' `clusters` (§7.4) and their feed: task 7b |

Task 7b, API tokens' clusters:

| Spec | Code |
|---|---|
| §7.4 | `Token.clusters` (cluster ids or `all`; empty, as every older token: only where it was made, and never fed); `Token::good_on`. `CreateTokenRequest.clusters` (`service::access::token_clusters`): this cluster, a `TrustedCluster` of the caller's directory, or `all`, the one it is made on always kept; at most 32. The API middleware refuses a token not good on this cluster (`unauthenticated`, "this token isn't for this cluster"); a token fed from a trusted directory counts as made elsewhere. The feed's `api_tokens` rows: tokens listing that cluster (or `all`) of the users the feed sends and of its projects, by hash, without last use, device or client; `localize` takes only those. Their narrowing links come with the project links. gxctl `token create --cluster ID… | --all-clusters`. The web UI's token form is task 8 |
| Tests | `trust_tests.rs::api_tokens_work_on_the_clusters_they_list` (before a feed refused; after it, the listed token with its project role, `all` too; an unlisted token and another user's refused; an unknown cluster refused at creation; nothing of its use kept at the cluster; revoked at the directory, refused after the next feed) |

Task 8a, the UI and gxctl for another organization's cluster:

| Spec | Code |
|---|---|
| UI | The Admissions page's *Directories of other organizations* (`components/Trust.tsx::TrustedDirectoriesCard`: issuer, tenants, last feed, `stale`, the limit and **Limit** to set it) and *Offers to other organizations' tenants* (`OffersCard`: make one, its token shown once, the list, **Revoke**); the tenant page's *Clusters of other organizations* takes an offer (**Accept offer**, `optInCluster`) and has **Opt out** (`manageTenantClusters`); the token form's *Also works on* (each cluster the caller's tenants use, or all) and the token list saying so. The login page's directories came with 6b and 6c |
| D57, D69 | gxctl `auth login --directory ID --via PROFILE`: the device grant at another organization's directory through `PROFILE`'s servers and trust, for this profile's cluster (`DirectoryLogin.via`); its refreshes and revocation go the same way |
| Tests | UI e2e `trust.spec.ts` (the Admissions page's cards, an offer refused without TLS, a token that isn't an offer refused on the tenant page); `gxctl config::a_directory_login_reads_with_or_without_via` |
| Not yet | the real check with two organizations (8b) |

Task 8b, the real check: spec/20-idp-checks.md "Two organizations (T6)", passed on 2026-10-22 between the R9700 host's cluster and a standalone host with its own directory. It found three bugs, fixed in the same PR: `gxctl auth logout --revoke` now ends a directory login's chain (and takes the session's profile); server-info's `token_audience` (a standalone host's `standalone-…` id, which gxctl's directory login now asks tokens for) and `AuthService::linked_projects` counting tenant links (a tenant admin without project roles listed none of its projects). gxctl also says when a pinned certificate doesn't name the host dialled, instead of calling it a pin mismatch.

T8, verified addresses and pre-added users:

| Spec | Code |
|---|---|
| D75: an `oidc` connector's email rules need a verified address; `trust_email` | `glidex_auth::oidc::ClientConfig.trust_email`, `OidcState::identity` (`email_verified` from the preset, the claim, or `trust_email` when there is none; `allowed_domains` on a verified address only); `directory::OidcSettings.trust_email`, `config::OidcConfig.trust_email`; proto `OidcSettings.trust_email`; gxctl `connector add oidc --trust-email`; the connector form's checkbox |
| Tests | `glidex-auth` `allowed_domains_need_a_verified_address`; `connector_tests::an_oidc_domain_rule_needs_a_verified_address`; UI e2e `connectors.spec.ts` "an OIDC connector takes its email domains, an allowlist, and trusts its IdP's addresses" |
| D76: `allowed_emails` on `oidc` connectors | `directory::OidcSettings.allowed_emails` (checked at create and update: addresses, inside `allowed_domains`), `Connector::allowed_emails` for `Kind::Oidc` (the JIT gate in `AuthService::external_login_invited` reads it); proto `OidcSettings.allowed_emails`; gxctl `connector add oidc --allow-email`; the connector form's **Allowed emails** |
| Tests (D76) | `connector_tests::an_oidc_allowlist_picks_who_gets_an_account`; UI e2e `connectors.spec.ts` (the same OIDC test) |
| D77: pre-added users (§6.3) | `auth::store::User.pending_login` (`PendingLogin`), `IdentityStore::take_pending_login`; `AuthService::external_login_invited` (binds before the allowlist and JIT); `service::access::create_user` → `preadd_user` (`invitations::may_give_role`, `usable_connector`); proto `CreateUserRequest.pending` (`PendingUser`), `User.pending_connector`; gxctl `user add`, `user list`; the Access page's **Add user** and *not signed in yet* |
| Tests (D77) | `connector_tests::a_pre_added_user_is_taken_by_its_first_verified_login` (role there before the login; refused twice, outside the domains, not an address, with identities, an unknown or provisioned connector; unverified, another connector and another subject take nothing; taken once, JIT off); UI e2e `access.spec.ts` "users: add one by email before they sign in" |
| Real check | passed on 2026-11-03 on the three-server test cluster (`72b9d7f`) with the Google Workspace connector, through the cluster's public name (a Cloudflare tunnel): [20-idp-checks.md](20-idp-checks.md) "Verified addresses and pre-added users (T8)" |

T9, self-service tenants (§11.1):

| Spec | Code |
|---|---|
| Task 1: directory settings and the label (D78's settings, D81) | `tenants::DirectorySettings` (`SelfService`, `TenantLabel`, `validate`) on `Directory.settings`, `TenantStore::set_settings`; `glidex.directory.v1.DirectorySettingsService` (`service::directory_settings`; `GET/PUT /directory/settings`, actions `readDirectorySettings` in `directory.read`, `updateDirectorySettings` in `directory.tenants`); `WhoAmI.tenant_label`, `tenant_label_plural`; gxctl `directory settings`; the web UI's `useTenantLabel` (Directory tabs, Tenants, tenant page, Projects, Access) and the Directory page's **Settings** tab |
| Tests | `tenants::tests::directory_settings_are_checked_kept_and_default_when_absent`; UI e2e `self-service.spec.ts` (settings saved, the label in whoami and on the pages, a bad prefix refused) |
| Task 2: creating one's own tenant (D78) | `Tenant.{self_service, created_by, pending}`, `TenantStore::{create_own, self_service_counts}`; schema `Directory.{self_service, self_service_all, self_service_teams}` (`EntitySet::directory_with`), actions `createOwnTenant` (`shared`, only `base.self-service-tenant`), `deleteOwnTenant` (`tenant.projects`, step-up), `approveTenant` (`directory.tenants`); `service::tenancy::{create_own_tenant, approve_tenant}`, `delete_tenant`'s own path, `create_project`'s `403 tenant_pending`; `TenantService.ApproveTenant` (`POST /tenants/{id}/approve`); `Tenant.{self_service, created_by, created_by_name, pending, no_admin}`; `WhoAmI.self_service` (`directory_settings::self_service_of`); gxctl `tenant approve` and the flags in `tenant list`/`show`; the Tenants page's own-tenant form and badges, the tenant page's **Approve** and own delete; a narrowed personal token is refused |
| Tests (task 2) | `tenancy_tests::users_create_tenants_of_their_own_within_the_directorys_limits` (off by default, the prefix, never an operator, each limit and whoami's count, delete when empty and refused when not or when `admins_may_delete` is off, another's tenant invisible, creator teams, pending blocks projects until approved, a site `forbid` wins). No UI e2e of the own-tenant form or **Approve**: the e2e signs in as a directory administrator only |
| Task 3: automatic admission (D79) | `tenants::{AutoAdmission, AutoMode}`, table `auto_admissions` (by directory), `Admission.follows_default`; `TenantStore::{auto_admissions, set_auto_admission (the new cap to those that follow, one write), remove_auto_admission, auto_admit}`; `service::tenancy::{list,set,remove}_auto_admission`, `auto_admit` on creating (either path) and approving a tenant, `set_admission` keeping `follows_default` only for the same cap; `AdmissionService.{List,Set,Remove}AutoAdmission(s)`; gxctl `admission auto`, `devices.<pool>` in caps; the Admissions page's **Automatic admission** card and *default cap* badge |
| Tests (task 3) | `tenancy_tests::new_tenants_are_admitted_with_the_default_cap` (self_service and all, a directory not hosted, a cap required, never an operator, the new default to those that follow, a hand-set cap stops following and a suspension doesn't, pending admitted on approval, off keeps what was made) |
| Task 4: open pools (D80) | `config::PciGrant.tenants` `["*"]` (checked: alone, on a pool); `api::vms::pool_tenant_grants` answers every tenant with an admission here for such a pool, which the Cedar `PciPool.tenant_grants`, tenant pools and the project's pool listing all use |
| Tests (task 4) | `config` tests (`"*"` alone and on a pool only); `tenancy_tests::an_open_pool_is_granted_to_every_admitted_tenant` (listed for an admitted tenant's project and not another's, a tenant pool from it, refused before admission) |
| Task 6: a tenant at first sign-in (D82) | `SelfService.auto_create` (`SelfServiceSettings.auto_create`, gxctl `directory settings --auto-create`, the **Settings** tab's checkbox); `service::tenancy::tenant_at_sign_in` after a connector sign-in (the browser OIDC callback, the gxctl device login, the PAM login and PAM token), through `make_own_tenant` (shared with `create_own_tenant`) as the user (`api::Caller::on_behalf`, audited as `createOwnTenant` with `auto`); once per user (`auto-tenant/<user>` marker) |
| Tests (task 6) | `tenancy_tests::a_user_in_no_tenant_gets_one_at_first_sign_in` (off, named from the address or the display name, the user its admin, once and not again after deleting it, a taken slug, a tenant member gets none, the connector's default tenant aside, over a limit none and made at the next sign-in). Not through a real connector login: the call is the same after each |
| T10: members by email (D83) | `Identity.email_verified`, `IdentityStore::{record_identity_email (at each connector sign-in, on the leader, when changed), users_by_email}`; `EntityRef.email`; `service::common::{email_of, user_by_email}` used by `AddMember`, `AddBinding` (`tenancy::member_principal`) and `AddProjectBinding`, after the caller's right to add; gxctl `user:<email>`; the member and role forms take an id or an email, and the tenant page offers an invitation for an address with no user |
| Tests (T10) | `tenancy_tests::members_and_roles_by_verified_email` (a verified address in any case, pre-added and provisioned users, an unverified address, another directory's user, a disabled one and nobody as an unknown id, two users `409 ambiguous`, a caller who may not add refused first, a tenant and a project role, a sign-in recording the address); gxctl `parse_principal`. No UI e2e: the harness signs in as a directory administrator, who picks users from a list |
| Real check | task 5 passed on 2026-11-05 on the three-server test cluster (`6e61817`, then `2c05489`) with the Google Workspace connector, members added by email (D83) included: [20-idp-checks.md](20-idp-checks.md) "Self-service tenants (T9) and members by email (T10)" |
| Not yet | Labels on automatic admissions (they need admission labels, D35, first). Tenants of trusted directories are never admitted automatically (fleets, D34) |

`glidex-trust`, the cluster side of trust as a crate (§12.3, D84):

| Spec | Code |
|---|---|
| Wire types and records | `glidex-trust/src/wire.rs`: the purposes, `OfferToken`, `normalize_issuer`, `trusted_id`, `TrustedDirectory`, `RemoteTenant`, `Row`, `Snapshot`, `revision_of`, `FeedState`, the request bodies (`RedeemRequest`, `RedeemAnswer`, `EndAtCluster`, `EndAtDirectory`, `FeedAsk`, `ReportBody`, `LogoutBody`), `PendingLogins`, `EndedChains`; the control plane's `trust.rs` re-exports them and keeps `TrustStore`, `TrustedCluster` and its reports |
| Peer assertions and pinned requests (D63) | `peer.rs` (`assertion`, `verify`, `client_assertion`, `verify_client_assertion`, `Replays`, `post`, `post_unsigned`); `key.rs`: the `Signer` trait and `ClusterKey` (P-256, PKCS#8 in and out, its JWKS). The control plane's `directory/peer.rs` signs with its stored keys (`OwnerKey`, `cluster_key`) |
| The cluster's calls | `client.rs`: `pull_feed` (the revision checked against the content), `push_report`, `end_trust`, `logout`, `authorize_url`, `exchange_code`; used by `api/trust.rs` (`pull_feed`, `push_report`, `end_chains`, `tell_directory_ended`) and `api/trusted_login.rs` |
| The cluster's checks | `cluster.rs`: `check_redeem`, `redeemed_directory`, `check_end`, `lag`, `freshness`; `tokens.rs`: `verify_access_token`, `verify_id_token`, `unverified_issuer`, `api_token_hash`, `mfa_of`; used by `api/trust.rs::{redeem, end_at_cluster, freshness}` and `api/op.rs::access_principal` |
| The feed's rows for other clusters | `feed.rs`: `User`, `Team`, `Tenant`, `Project`, `Member`, `Link`, `ApiToken`, `Entity`, read leniently; `rows` |
| A fake directory (feature `fake`) | `fake.rs`: `FakeDirectory` (`start`, `redeem`, `end_trust`, `put_row` and the helpers for tenants, users, projects, members, links and API tokens, `end_chain`, `login_as`, `browse`, `access_token`, `set_down`, `cluster`, `logouts`, `feed_pulls`) and `serve_https` for a test's own side; gxctl's device login as the real directory runs it (`device_authorization`, the device-code grant and refresh tokens at `token`, `revoke`; `approve_device`, `deny_device`, `expire_device`; #502) |
| Tests | unit tests in each module (the checks' refusals, tokens for another cluster or key, stale credentials, rows as glidex writes them); `tests/fake_directory.rs`: a cluster built from the crate redeems, pulls the feed (a disabled user, another key refused), reports, takes access and API tokens, logs a browser in (a wrong verifier, nobody logged in), logs out, reads ended chains, goes stale in a partition, and ends trust from either side; `the_fake_runs_a_device_login` (pending, too fast, approved, denied, expired, a refresh and its reuse, revoke); the control plane's `trust_tests.rs` unchanged |
| Storage in reports (D85) | `glidex_trust::{StorageReport, StorageTenantReport, ClusterReport}`; the control plane's `trust::TenantReport` with every count defaulting to zero and `storage`; proto `TenantClusterReport.storage` (`TenantStorageReport`), filled by `service::tenancy::tenant_cluster_pb`; `gxctl tenant clusters` prints it; `TenantDetail.tsx`'s clusters table gets a *Storage* column (volumes with provisioned and used side by side, buckets with their bytes, S3 keys) once any cluster sent storage; the fake directory refuses a report whose storage doesn't read and keeps it per tenant (`FakeCluster.storage`) |
| Tests (D85) | `trust::tests::reports_read_with_or_without_storage` (only storage; an old report; written without `storage`); `wire::tests::storage_reports_read_with_any_field_missing`; `trust_tests::the_cluster_reports_its_tenants_back` (a storage-only report through the tenant's cluster list); `fake_directory` (a storage report through `cluster(id)`, a VM report, a malformed one refused); UI e2e `trust.spec.ts` "the tenant page shows a storage cluster's report" (the list mocked) |
| The storage relay (D86) | `api/storage_relay.rs`: `relay` (`POST /tenants/{id}/clusters/{cluster}/storage/{*call}`, action `authenticated`), `ALLOWED`, `forward` (pinned TLS as `glidex-trust`'s calls, `Bearer`, Connect JSON, 64 KiB in, 8 MiB out, 15 s), the token cache; `service::tenancy::relayed_cluster` (session, member from the tenant's directory, not suspended, uses the cluster); `api::op::ui_cluster_token` (`aud` the cluster, at most 15 minutes, `sid` from the session) |
| The storage view (D87) | `components/StorageView.tsx` (usage per project, the volumes of every pool the person reaches with their pool, buckets, S3 keys), opened from `TenantDetail.tsx`'s clusters card; `api.storageCall` |
| A renewed certificate (D88) | `glidex_trust::{ReportBody.next_tls_sha256, accepted_pins, announce_pin, promote_pin}`, `client::push_report_announcing`, `peer::{post_any, presented_pin}` (the pin of the certificate a call saw); the control plane's `TrustedCluster.{next_tls_sha256, pins()}`, `TrustStore::saw_pin`; `api::trust::report` keeps the announced pin (audited `announcePin`); `opt_out_cluster`'s end call and `storage_relay::forward` accept either pin and promote; `opt_in_cluster` resets both to the offer's; the fake directory's `FakeCluster.next_tls_sha256`, `end_trust` with either pin, `Https::renew` |
| Tests (D88) | `wire::tests::an_announced_pin_is_kept_until_seen_then_becomes_the_pin` (junk and the current pin ignored, kept across a report without one, seen old changes nothing, an old report reads); `fake_directory::a_renewed_certificate_is_pinned_once_announced` (an unannounced certificate refused; announced in a report, then the end call reaches it); `storage_relay_tests::a_renewal_the_cluster_announced_is_pinned_once_seen` (unannounced `502`, a signed report keeps it, the next relayed call promotes it, junk ignored). Not run against a real hyperstor cluster's renewal |
| A renewal held (D90) | `api_cert::{may_switch, gate, serving, announcement}` (`HOLD_UNTIL_EXPIRY_SECS`), `glidex_tls::FileCert::{poll_gated, watch_gated, pending}`, `NodeStatus.{api_pin, api_pin_pending}`, `VmManager::{set_api_pins, api_pins}`, `trust::DirectoryPins` (table `trusted_directory_pins`), `api::trust::{feed_round, push_report_announcing}`, `glidex_trust::peer::presented`; `api_fingerprint` gives the pin served |
| Tests (D90) | `api_cert::tests::a_renewal_is_held_until_every_directory_meeting_it_knows_it` (none met, one not accepted, all accepted, near expiry); `glidex_tls` `a_gated_file_cert_holds_a_renewal_until_allowed`; `trust_tests::a_renewed_api_certificate_is_held_until_the_directory_knows_it` (two control planes: held and published as pending, announced, accepted, served; the directory's end call reaches the cluster after the switch) |
| Not yet (D90) | Run on a real host with a renewal (not run yet) |
| The pin at the API address (D100) | `api_cert::{pin_at_api, served_at_api}`, used by `service::tenancy::{offer_admission, redeem_offer}` (`offer_admission` is async now) |
| Tests (D100) | `trust_tests::a_redeem_pins_the_certificate_at_the_api_address` (`cluster.api_url` names another server's listener with its own certificate, which a second node record publishes: the cluster gets that pin, not the caller's) |
| Tests (D86, D87) | `storage_relay_tests::the_relay_reads_a_trusted_clusters_storage_as_the_person` (forwarded with a bearer token for the person, `aud` the cluster, at most 15 minutes, never in the answer; reused for the next call; the cluster's refusal as it is and its 401 as 403; other calls `not_relayed` and never sent; a cluster the tenant doesn't use, an unknown one and a non-member refused before the cluster is called; a cluster gone `502 cluster_unreachable`); UI e2e `storage-view.spec.ts` (the view through a mocked relay, volumes asked with `pool` 0, the session's CSRF and no bearer token, nothing sent anywhere but glidex, a relay error shown) |
| A project holding storage (D89) | `glidex_trust::{StorageProjectReport, StorageReport::holds_any}`, `StorageTenantReport.project_storage`; the control plane's `trust::TenantReport.project_storage` and `TrustedCluster::holds_storage_of`; `api::trust::report` keeps only the tenant's own projects; `service::access::delete_project` refuses; the fake directory keeps it per project (`FakeCluster.project_storage`) |
| Tests (D89) | `wire::tests::storage_reports_read_with_any_field_missing` (with and without `project_storage`; not written when empty); `fake_directory` (a per-project report through `cluster(id)`); `trust_tests::the_cluster_reports_its_tenants_back` (another tenant's project dropped; the delete refused naming the counts, then allowed after a report without it) |
| Directory roles (D101, T12 task 1) | `DirectoryService.{ListDirectoryBindings, AddDirectoryBinding, RemoveDirectoryBinding}` (`/directories/{id}/bindings`); actions `readDirectoryBindings` (`directory.read`) and `manageDirectoryBindings` (`directory.users`, step-up), both `directory-scoped`; `service::directories::{list,add,remove}_directory_binding` (`404` for a directory that isn't here or whose roles the caller can't read, `422 not_owner_member`, `409 last_admin`, audited with role and principal or the link) |
| Tests (D101) | `tenancy_tests::directory_roles_are_given_and_kept_by_the_directorys_owners` (the bootstrap's link listed; a tenant role refused; a non-member refused; a personal token refused for step-up; by verified email; an auditor reads and can't remove; a tenant admin outside the owner tenant gets `404`; an unknown directory `404`; the last admin kept, then removed once a team holds the role) |
| gxctl (D101, D102, T12 task 2) | `directory::bindings` (`directory bindings|bind|unbind <dir>`), completion and help; `access::hint_directory_admin`: after `system-binding add` of `system-admin`, a note with `directory bind local directory-admin <principal>` when that principal holds no role on `local` (quiet when the caller can't read them) |
| Tests (D101, D102, gxctl) | `gxctl` `tests/directory_bindings.rs` `directory_roles_from_the_command_line`: against a control plane on a socket, a team not in `admin` refused (`not_owner_member`); `system-binding add system-admin` prints the note with the `directory bind` command, and no note once the team holds `directory-admin`; `bind`, `bindings` listing it, `unbind` of the last admin refused (`last_admin`), a host role refused, the usage |
| Web UI (D101, T12 task 3) | `components/DirectoryRoles.tsx` on **Users & roles** (`pages/Access.tsx`), above **System roles**: the caller's directory's role links, **Add role** (a user by id or email, or a team) and **Remove** with `manageDirectoryBindings`; the tab shows with `readDirectoryBindings` too (`pages/Directory.tsx`); `api.{list,add,remove}DirectoryBinding`, `DIRECTORY_ROLES` |
| Tests (D101, UI) | UI e2e `access.spec.ts` "directory roles: grant and remove": the first administrator's `directory-admin` listed; `directory-auditor` given to the user from the card and removed, each checked through the API |
