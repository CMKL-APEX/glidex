# Access control

Once a request is [authenticated](authentication.md), Glidex decides
whether it is allowed with [Cedar](https://www.cedarpolicy.com/)
policies. You rarely write policies yourself: you give people **roles**
through **bindings**, and the shipped policies turn those into
decisions. Site policies add rules on top when roles aren't enough.

The pieces:

| | |
|---|---|
| **Users** | People, from the local socket, a password login or single sign-on. |
| **Teams** | Groups of users. A role given to a team applies to its members. |
| **Tokens** | Personal tokens act for their owner; service-account tokens have their own roles (see [Access tokens](authentication.md#access-tokens)). |
| **Projects** | Hold VMs, disks, credentials and project networks, with quotas. |
| **Tenants** | Own projects. A host has tenant `admin`, which operates the host, and tenant `default`, which holds the projects. |
| **Bindings** | A role, given to a user, team or token, on a project, a tenant or the host. |
| **Policies** | Base policies and role definitions shipped with Glidex, plus your site policies. |

[Concepts](../concepts.md) explains projects and tenants for users; [Projects](../user-guide/projects.md)
covers working inside one.

In the web UI, the **Directory** page (in the header) gathers these, one
tab each, shown to those allowed to see it:

| Tab | Holds |
|---|---|
| **Overview** | The directory, the tenant that owns it, counts of tenants, users, teams and connectors, and what belongs to the directory versus this cluster. |
| **Tenants** | Tenants, and creating one; each tenant has its own page. |
| **Users & roles** | Users and their sign-in methods, teams, and system roles. |
| **Connectors** | Login connectors (see [Login connectors](authentication.md#login-connectors)). |
| **Policies** | Base and site policies (see [Site policies](#site-policies)). |
| **Settings** | What the web UI calls a tenant, and self-service tenants (see [Directory settings](#directory-settings)). |

A user who may create tenants of their own (see [Directory
settings](#directory-settings)) sees the **Directory** page too, with
its **Tenants** tab and the form to create one.

The directory holds users, teams, connectors, tenants, projects, tenant
and project roles, and tokens; every server of a cluster has the same
copy. System roles, site policies and admissions belong to the cluster.

## Safe defaults

Out of the box:

- Nobody can do anything without a role, except read the image catalog,
  network and datastore names, and manage their own tokens and sign-in
  methods.
- Root and members of `glidex-admin` on the local socket are break-glass
  administrators: always allowed, whatever the bindings and site
  policies. Use it to recover, not for daily work.
- A VM only uses disks and credentials of its own project, only
  networks its project was granted, and only a service account of its
  own tenant. No role or site policy can change that.
- A disabled user and an expired token are refused everything.
- Changes that can cut a host off, and policy writes, need a recent
  login (see [Sessions and
  re-authentication](authentication.md#sessions-and-re-authentication)).

## The first administrators

On its first start the control plane makes every member of
`glidex-admin` (the installer adds you) a Glidex administrator:

- `system-admin` on the host;
- `owner` of the `default` project;
- member of the `admin` tenant, `tenant-admin` of `admin` and `default`,
  and `directory-admin` of the host's directory.

"Members" are the users listed in the group (`usermod -aG` adds them
there), plus the user the control plane runs as, if that user belongs
to the group (its primary group counts). The installed service runs as
`glidex`, which doesn't, so on a normal install it is the listed
members; the second case is for a control plane you run by hand as
yourself.

It does this only while nobody has `system-admin`, so adding people to
`glidex-admin` later makes them break-glass users on the socket, but
gives them no roles in the web UI. Give roles instead.

`directory-admin` and `directory-auditor` come only from this first
start (and, in a [hosted
directory](authentication.md#hosting-other-organizations-directories),
from its first administrator's invitation). After that a
`directory-admin` gives them to other members of the directory's owner
tenant ([Giving roles](#giving-roles)). A host upgraded from before
tenants gave its `auditor`s `directory-auditor` once.

## Roles

### Project roles

Given on one project. Each includes the one above it.

| Role | May |
|---|---|
| `viewer` | See the project, its VMs, disks, images and usage. |
| `operator` | Also start, stop and pause VMs, open their consoles, and checkpoint and fork them. |
| `editor` | Also create, change and delete VMs and disks, upload, share and delete the project's images, manage credentials, and attach networks. |
| `owner` | Also purge deleted disks from the datastore's trash, manage the project's bindings and service-account tokens, give a VM one of its service accounts, manage its networks and network sharing, turn a NIC's port security off, and read its audit log. |

### Host roles

Given on the host (on a cluster, on every host of it; some can be given
on [one host](#on-one-host-of-a-cluster) instead). Only members of the
`admin` tenant can have them.

| Role | May |
|---|---|
| `auditor` | Read everything (as `viewer` on every project), the policies, the audit log and usage. |
| `image-admin` | Manage the shared image library, publish a project image it can read as a cluster image, and set the images' home datastore. |
| `monitoring` | Only: read `GET /metrics` ([Metrics](metrics.md)). For a Prometheus scraper's service account. |
| `net-admin` | Manage host networking: bridges, uplinks, Open vSwitch, PCI devices (prepare, release, cordon) and device pools; read host topology. |
| `system-admin` | Everything above, as `owner` on every project, plus policies, bindings, cluster membership and admissions, datastores, placing VMs on another node, host paths, and going over quotas. |
| `grant.host-paths` | Only: give the API paths of files on the host (disk images, kernels). |

### Tenant roles

| Role | May |
|---|---|
| `tenant-admin` | Create and delete the tenant's projects, set their quotas, manage the tenant's members, bindings, [tenant pools](host-resources.md#tenant-pools) and [workload federations](workload-federation.md). Includes `owner` on its projects. |
| `tenant-auditor` | Read the tenant, its members, bindings, tenant pools and workload federations, and its projects. |

### Directory roles

Given on the directory: the host's own (`local`), or a [hosted
one](authentication.md#hosting-other-organizations-directories). See
[The first administrators](#the-first-administrators) for who has them.

| Role | May |
|---|---|
| `directory-admin` | Manage the directory's users, teams and anyone's tokens; create, change, suspend and delete tenants, and manage every tenant's members, bindings, invitations and workload federations; manage login connectors, their secrets, SCIM tokens and syncs; rotate the directory's signing key; change its [settings](#directory-settings). |
| `directory-auditor` | Read the directory: its tenants (with their members, bindings and federations), users, teams, connectors, SCIM token lists, signing keys and settings, and a hosted directory's own audit log. |

Neither includes a project role: a directory administrator reaches a
tenant's projects only through a tenant or project role.

## Giving roles

Bindings name a principal as `user:<id>`, `team:<id>` or `token:<id>`.
Find ids with `gxctl user list`, `gxctl team list` and `gxctl token
list`.

On a project (also on the project's page in the web UI):

```bash
gxctl binding add web editor user:3f0c…
gxctl binding add web operator team:<team-id>
gxctl binding list web
gxctl binding remove web <binding-id>
```

On the host (the web UI's **Directory** page, **Users & roles**, **System
roles**). The person must be in the `admin` tenant first:

```bash
gxctl tenant add-member admin user:3f0c…
gxctl system-binding add net-admin user:3f0c…
gxctl system-binding list
gxctl system-binding remove <binding-id>
```

### On one host of a cluster

In a cluster, a system role covers every host. `auditor`, `monitoring`,
`net-admin` and the host-paths grant can instead be given on one host,
by node name or id:

```bash
gxctl system-binding add net-admin user:3f0c… --node hv2
gxctl system-binding list --node hv2
```

| | Whole cluster | One host |
|---|---|---|
| `auditor` | Reads everything, cluster-wide | Reads that node only, not the node list or other hosts |
| `monitoring` | `/metrics` on every server | `/metrics` on that server only |
| `net-admin` | Every host's networking and devices | That host's Open vSwitch, uplinks and devices only |
| `grant.host-paths` | Host paths on every host | Host paths on that host |
| `system-admin`, `image-admin` | As above | Not possible: `400` (they act on cluster-wide things) |

- `system-binding list` without `--node` shows the cluster's bindings
  and every host's; a per-host one shows `on host:<node-id>`.
- The person must still be a member of the `admin` tenant.
- An unknown node is `404`; a node that has left is `409 node_departed`.
- A binding on a host that later leaves the cluster does nothing (node
  ids aren't reused); remove it with `system-binding remove`.
- In the web UI: the **System roles** card of **Users & roles** has a
  **Scope** column and, for a new binding, a **Scope** choice (the whole
  cluster or one host); a node's page has a **Roles on this host** card.
  A standalone host has no scope to choose.

On a tenant:

```bash
gxctl tenant bind default tenant-admin user:3f0c…
gxctl tenant bindings default
```

On the directory (the web UI's **Directory** page, **Users & roles**,
**Directory roles**), for the people who run its tenants, users and
connectors (`directory-admin`) or read them (`directory-auditor`).
`local` is this host's own directory; a hosted directory goes by its
id. The person must be a member of the directory's owner tenant (`admin`
for `local`) first, and giving or removing a role needs a recent login:

```bash
gxctl tenant add-member admin user:3f0c…
gxctl directory bind local directory-admin user:3f0c…
gxctl directory bindings local
gxctl directory unbind local <link>
```

A directory always keeps one `directory-admin`: removing the last is
refused (`last_admin`). `system-admin` runs the cluster's hosts and
gives no directory role; when you give it to someone who has none,
`gxctl system-binding add` prints the `directory bind` command that would.

A binding takes effect at once, on every server of a cluster.

### Teams

```bash
gxctl team create staff
gxctl team add-member staff <user-id>
gxctl team remove-member staff <user-id>
```

Teams can also be filled from outside:

- `group_teams` of a login connector maps a Unix or identity provider
  group to a team; the user's membership is updated at every login.
  Memberships you added by hand are left alone.
- A connector [provisioned by SCIM](authentication.md#provisioning-with-scim)
  takes its groups from the IdP's pushes instead of from logins. With
  `--group-mode mapped` (the default) they fill the teams named in
  `--team GROUP=TEAM` (by the group's name or id); with `auto`, each
  group is a team of its own, named after the group and renamed with it.
  Only enabled users the IdP manages get these memberships.
- A Google Workspace connector with a [directory
  sync](authentication.md#directory-sync-from-google-workspace) does the
  same with the Google groups it names, at each run: `mapped` fills the
  teams named by `--team GROUP=TEAM` (by the group's email or name),
  `auto` makes a team per named group.
- On the local socket, each of the caller's Unix groups is a team
  `unix:<group>`. Bind it to give a whole Unix group a role for `gxctl`
  on the host: `gxctl binding add web operator team:unix:lab`. It applies
  only to requests on the socket.

A team made by a SCIM connector or a directory sync (`auto`) shows
*from &lt;connector&gt;* in **Users & roles**. Its name, and the
memberships the IdP gave in any team, are the IdP's: renaming or
deleting such a team, or removing such a membership, is refused with
`409 managed_by_connector`. You can still add members by hand (the IdP
never replaces them) and bind the team to roles. When the IdP deletes a
group (or a directory sync stops naming it), its team stays, no longer
managed and without the IdP's members, so its bindings give nobody
anything until you decide what to do with it.

### Tenants and admissions

On one host the tenants are mostly bookkeeping: `default` holds the
projects, `admin` operates the host. You can add tenants to keep groups
of projects apart: a tenant's members only reach its own projects, and
a tenant only allocates on a host that admits it, within its cap.

```bash
gxctl tenant create research --name "Research group"
gxctl admission set research vms=20 memory_mib=131072
gxctl admission list
gxctl tenant list
```

The web UI has the **Directory** page's **Tenants** tab, and an
**Admissions** page, for the same.

#### Automatic admission

Instead of admitting each new tenant, the cluster can admit them by
itself, per directory it hosts, with a **default cap**:

```bash
gxctl admission auto set local --mode self_service --cap vms=4,vcpus=16,memory_mib=65536,devices.a100=1
gxctl admission auto                       # what is on
gxctl admission auto remove local          # back to admitting by hand
```

`self_service` admits [self-service tenants](#directory-settings) as
they become active (created, or approved where approval is required);
`all` admits every new user tenant of the directory, never an operator
tenant. An admission made so follows the default cap: change the
default and they all get it. Set one tenant's cap by hand (for a lab
that needs more) and it keeps its own from then on; suspending it
doesn't change that. The Admissions page has the same as its
**Automatic admission** card, and marks the admissions that follow it
*default cap*. Tenants of other organizations' directories are still
admitted by offer ([Clusters](clusters.md#admitting-another-organizations-tenant)).
Setting and removing it needs `system-admin` and a recent login
(action `manageAdmissions`), as admitting by hand does.

#### A new tenant's first administrator

When creating a tenant in the web UI, you can fill in **First
administrator's email** and **Signs in through** (a connector). Glidex
then creates an [invitation](authentication.md#invitations) for that
address as the tenant's `tenant-admin`, and shows its link once: send it
to them. If the invitation can't be made (a bad address, an unusable
connector), the tenant isn't created either. Over the API,
`POST /tenants` takes `first_admin: {email, connector, days}` and
answers the link in `invitation_link`, once. `gxctl tenant create` has
no option for it; create the tenant, then `gxctl invite create <tenant>
<email> --connector <c> --role role.tenant-admin`.

### Directory settings

The directory's administrators (`directory-admin`; `directory-auditor`
reads them) set two things on the **Directory** page's **Settings** tab,
with `gxctl directory settings`, or with `PUT /directory/settings`:

- **The display label.** What the web UI calls a tenant for this
  directory's users, one and many: for a university, *Lab* and *Labs*.
  The web UI then says *Create Lab*, *Lab roles*, and names the
  **Labs** tab so. The API, gxctl, the audit log and these docs keep
  saying *tenant*.
- **Self-service.** Whether users may create tenants of their own, who
  (every user of the directory, or members of some teams), how many per
  user (default 3, at most 100) and in all, whether a directory
  administrator approves each, a slug prefix (such as `lab-`), and
  whether a tenant's administrators may delete it once it holds nothing
  (default yes). A new one runs VMs once the cluster admits it, by hand
  or [automatically](#automatic-admission). See [A tenant of your own](../user-guide/projects.md#a-tenant-of-your-own)
  for what users see. Tenants made so are marked *self-service* with
  their creator, *pending approval* until approved (`gxctl tenant
  approve <t>`, or **Approve** on the tenant's page), and *no
  administrator* if nobody holds `tenant-admin` on one any more: add
  one. Site policies can narrow who may (`forbid` on
  `createOwnTenant`), not widen it.
- **A tenant at first sign-in** (`--auto-create on`, off by default).
  A user who may create tenants and is a member of none (the
  connector's default tenant aside) gets one of their own when they
  sign in through one of the directory's connectors: the slug prefix
  and their address before `@` (`lab-somchai-k`, `-2` when taken),
  named *&lt;their name&gt;'s &lt;label&gt;*. It is made as if they had
  created it (the limits, approval and automatic admission apply), once
  per user: if they delete it, they don't get another. A user invited
  to a tenant, or added to one before signing in, gets none. A refusal
  (a limit, a site `forbid`) doesn't stop the sign-in; the audit log
  has it (`createOwnTenant`, `auto: true`).

```bash
gxctl directory settings                                   # show them
gxctl directory settings --label Lab/Labs
gxctl directory settings --self-service on --creators staff,faculty \
  --max-per-user 2 --max-total 200 --approval required --slug-prefix lab-
gxctl directory settings --auto-create on                  # one for each new user
```

`gxctl directory settings` changes only the options given. Each answer
is the settings as stored, teams by id. `--creators all` lets every user
of the directory; `--max-total none` and `--slug-prefix none` remove
those; `--approval none|required`; `--admins-may-delete on|off`.

## Removing people

From the **Users & roles** tab (needs `directory-admin`):

- **Disable** a user: their sessions end and their tokens stop working,
  but the user, their roles and their history stay. **Enable** undoes it
  (for a user an IdP manages, see [below](#users-an-idp-manages)).
- **Remove** one of a user's sign-in methods (a user can have several:
  a local account, a Google account, a JumpCloud one). A user's last
  sign-in method can only be removed once the user is disabled. Their
  sessions and tokens belong to the user, not to the sign-in method, so
  they keep working until they expire or are revoked; over the API,
  `DELETE /users/{id}/identities/{key}?end_sessions=true` ends the
  sessions too. A user's [passkeys](authentication.md#passkeys) are
  listed as *Passkey*; removing one deletes it. A user may be left with
  passkeys alone only if two remain. Nobody can add a passkey for
  someone else.
- **Delete** a user, after typing their name to confirm. One change
  removes the user with their sign-in methods, sessions, personal
  tokens, team memberships, role bindings and tenant memberships; the
  page then says how many of each went.

Deleting keeps the service-account tokens the user made (they belong to
their project), the audit log entries, and invitations they took. It
can't be undone. It is refused:

- for yourself: `409 cannot_delete_self` (another administrator can);
- for the last holder of `system-admin` or `directory-admin` on its
  resource (a team that holds it counts): `409 last_admin`. Give the role
  to someone else first.
- for a user an IdP manages that is still enabled:
  `409 managed_by_connector` (see [Users an IdP
  manages](#users-an-idp-manages)).

A deleted person who can still sign in (a local account in
`glidex-users`, a connector that creates users) gets a new, empty user
at their next login. To keep someone out, disable them, or remove their
access at the source. `gxctl` has no command for deleting a user; the
API has `DELETE /users/{id}`.

### Users an IdP manages

A user that a [SCIM connector](authentication.md#provisioning-with-scim)
or a [directory
sync](authentication.md#directory-sync-from-google-workspace) created,
or adopted, shows *managed by &lt;connector&gt;* in **Users & roles**.
Its display name, email and whether it is enabled belong to the IdP; its
roles, and the team memberships you add by hand, stay yours. When the
IdP deactivates or removes it, it shows *disabled by its IdP*: its
sessions end, its personal tokens are revoked and it leaves the teams
the IdP put it in. For a directory sync, that is someone suspended,
archived or deleted in Google, or no longer in the connector's groups;
they stay managed, and the run that finds them back enables them
again.

These are refused with `409 managed_by_connector`, and the web UI
doesn't offer them:

| Change | Do instead |
|---|---|
| The user's display name | Change it at the IdP. |
| **Enable** a user its IdP disabled | Reactivate it at the IdP; for a directory sync, restore the account in Google or put it back in a group, then wait for the next run or **Sync now**. |
| **Delete** a managed user that is still enabled | Deactivate or remove it at the IdP first (the IdP would only push it again), or disable it here. |
| Rename or delete a team from the IdP, or remove a membership the IdP gave | Change the group at the IdP. |

An administrator can always **Disable** a managed user, at once, as an
emergency stop that doesn't wait for the IdP. The IdP can't undo it:
reactivating the user there leaves it disabled until an administrator
**Enable**s it again. Over the API, a user's `managed_by` names its
connector, and `disabled_reason` says who disabled it: `admin`, `scim`
(its IdP, over SCIM), `sync` (a directory sync) or `connector_deleted`.

A pulled user you delete (once it is disabled) is made again, as a new,
empty user, at the next run if it is still active in one of the
connector's groups: take it out of the groups in Google to keep it
out.

A directory sync never disables many users by surprise: a run that
would disable more than the connector's limit (10 % of its users by
default, always allowing 5) changes nothing until a directory
administrator applies it or fixes the groups in Google (see [The safety
stop](authentication.md#the-safety-stop)).

Deleting a SCIM or directory sync connector releases what it managed. By default its users
are disabled (`connector_deleted`), with their sessions and personal
tokens, and leave the teams it filled; with `gxctl connector remove <id>
--detach-users` (or the choice in the web UI) they stay enabled, and the
IdP's memberships become manual ones. Either way the users and teams
become the directory's own, its SCIM tokens and sync status are deleted, and `gxctl`
prints how many users and teams were released. A user an administrator
had disabled stays disabled.

## Quotas

Each project has quotas: `vms`, `vcpus`, `memory_mib`, `disk_gib`,
`running_vms`, `networks`, plus `routers` and `external_ips` for
cluster networks, `image_gib` for the project's own images (50 GiB by
default), and `devices.<pool>` for [device
pools](host-resources.md#quotas). `disk_gib` counts disks on every
datastore together. New projects get `quotas.default` from
`control-plane.json` (by default 2 networks, 1 router, 1 external
address, the rest unlimited). Tenant administrators change them:

```bash
gxctl project quota web vms=10 vcpus=32 memory_mib=none
gxctl project show web
```

`none` means unlimited. A request that would go over a quota is refused,
except from a `system-admin`, whose overruns are recorded in the audit
log.

## Site policies

Site policies are Cedar policies you add. They can:

- **forbid** something roles would allow. A forbid always wins.
- **permit** something no role covers.

They cannot relax the base policies: those are forbids too.

### Writing one

Each site policy is one Cedar policy whose `@id` starts with `site.`
followed by 1–64 of `a-z`, `0-9`, `.`, `_`, `-`. It uses the `Glidex`
namespace. For example, refuse consoles over the network unless the
login was multi-factor:

```cedar
@id("site.console-needs-mfa")
forbid (principal, action == Glidex::Action::"openConsole", resource)
when { context.auth.transport == "tcp" && !context.auth.mfa };
```

Or protect one project's VMs from deletion:

```cedar
@id("site.prod-no-delete")
forbid (principal, action == Glidex::Action::"deleteVm", resource)
when { resource.project == Glidex::Project::"<project-id>" };
```

What a policy can look at:

- `principal`: a `Glidex::User`, `Glidex::Team` (via `in`) or
  `Glidex::Token`;
- `action`: one action per API operation, such as `openConsole`,
  `createVm`, `deleteVm`, `startVm`, `stopVm`;
- `resource`: the object, such as a `Glidex::Vm` (with `.project`) or a
  `Glidex::Project`;
- `context.auth`: `method` (`peer`, `pam`, `oidc`, `passkey`, `token`),
  `transport` (`unix`, `tcp`), `age_secs` since login, `mfa`, and
  `source_ip` for TCP clients;
- `context.project`, `context.tenant` where the action has one.

Every policy is validated against the schema before it is accepted;
the validation errors name what is wrong. The **Directory** page's
**Policies** tab in the web UI lists the base policies, role definitions and site policies with
their full text, as a reference.
<!-- TODO(verify): no public list of Cedar action names yet; link to the API reference once it lists them. -->

### Datastore, image, device and directory sync actions

Actions of these features, and who has them out of the box:

| Action | Resource | Who |
|---|---|---|
| `readDatastore` | `Glidex::Datastore` | Everyone. |
| `manageDatastore` | `Glidex::Datastore` | `system-admin`. |
| `createHyperstorHostToken` | `Glidex::Datastore` | `system-admin`, with a recent login: a hyperstor `host` token lets a host join the hyperstor cluster ([Host tokens](datastores.md#host-tokens)). |
| `abandonDisk` | `Glidex::Datastore` | `system-admin`, with a recent login: drops a deleted disk's record and leaves its storage behind ([Disks that can't be deleted](datastores.md#disks-that-cant-be-deleted)). |
| `purgeDisk` | `Glidex::Disk` | `owner` of the disk's project (so `tenant-admin` and `system-admin` too), besides `deleteDisk`: the deletion skips the datastore's trash, for good ([Skipping the trash](../user-guide/images-and-disks.md#deleting-a-disk)). For a VM deleted with `purge_disks`, asked of each of its own disks. |
| `useDatastore` | `Glidex::Datastore::"<datastore-id>"` | Everyone (base policy `base.use-datastore`); checked when a disk is created on the datastore or moved to it. Forbid it to keep a datastore for some (see [Who may use a datastore](datastores.md#who-may-use-a-datastore)). |
| `moveDisk` | `Glidex::Disk` | `editor` of the disk's project, with `useDatastore` on the destination. |
| `placeVm` | `Glidex::Vm` | `system-admin`. |
| `checkpointVm` | `Glidex::Vm` | `operator` of the VM's project (so `editor` and `owner` too): taking and deleting the VM's checkpoints ([REST](../api/rest.md)). Reading them takes `readVm`. |
| `forkCheckpoint` | `Glidex::Vm` (the checkpoint's VM) | `operator` of the VM's project, as `checkpointVm`. The forks are new VMs in that project, made without `createVm`; project quotas still apply. |
| `readImage` | `Glidex::Image` (a cluster image) | Everyone (base policy `base.read-cluster-images`). |
| `pullImage`, `deleteImage` | `Glidex::Image` (a cluster image) | `image-admin`. |
| `publishImage` | `Glidex::Image` (a project image) | `image-admin`, who must also be able to read the image. |
| `configureImages` | `Glidex::Cluster` | `image-admin`: the [images' home](datastores.md#the-images-home). |
| `readProjectImage` | `Glidex::Image` (a project image) | `viewer` of the image's project. |
| `createImage` | `Glidex::Project` | `editor`: uploading an image into the project. |
| `shareImage`, `deleteProjectImage` | `Glidex::Image` (a project image) | `editor` of the image's project. |
| `useImage` | `Glidex::Image`, with `context.project` the project of the new VM or disk | Everyone (base policy `base.image-use-permit`), for a cluster image, the project's own image or one shared with it; any other is forbidden (`base.image-use`), which no role can widen. Checked when a VM or disk is made from the image, after `createVm` or `createDisk`. Forbid it to keep an image from some projects. |
| `readHostTopology`, `listPciPools` | the host | `auditor`, `net-admin`. |
| `readMetrics` | the host | `auditor`, `monitoring`. |
| `prepareDevice`, `releaseDevice`, `cordonDevice` (also uncordons), `setSriovVfs` | the host | `net-admin`, on the cluster or that host. |
| `usePciPool` | `Glidex::PciPool::"<pool>"` | `net-admin`, and projects the pool is granted to in `pci.allow`, directly or through their tenant; an [open pool](host-resources.md#who-may-use-a-pool) (`"tenants": ["*"]`) is granted to every admitted tenant (base policy `base.pci-pool-grant`). |
| `readTenantDevicePools` | `Glidex::Tenant` | `tenant-auditor`, `tenant-admin`. |
| `manageTenantDevicePools` | `Glidex::Tenant` | `tenant-admin`. |
| `syncConnector` | the directory | `directory-admin`. |
| `confirmConnectorSync` | the directory | `directory-admin`, with a recent login; applying a sync the safety stop blocked needs it as well as `syncConnector`. |
| `setPortSecurity` | `Glidex::Vm` (the project, at create), and the project's own `Glidex::Network` | `owner` of the VM's project and of the network's. Checked when a NIC's `port_security` is set to `false`, or changed (see [Port security](../user-guide/networks.md#port-security)). On a host network it is refused (base policy `base.port-security-project-network`): that side is `setHostPortSecurity`. |
| `setHostPortSecurity` | a host `Glidex::Network` | `net-admin`. With `setPortSecurity` on the VM, for a NIC on a host network. Refused on a project network (base policy `base.project-network-private`). |
| `useServiceAccount` | `Glidex::Project` (the service account's) | `owner` of that project (so `tenant-admin` and `system-admin` too); `context.project` is the VM's. Checked when a VM is given a service account (see [Workload identity](../user-guide/vms.md#workload-identity)). One of another tenant is always refused (base policy `base.service-account-same-tenant`). |

`system-admin` has every host role above. A PCI device is
`Glidex::PciDevice::"<node-id>/<address>"`, for example
`Glidex::PciDevice::"<node-id>/0000:41:00.0"`, in its node's host: the
same address on two nodes is two devices, and a role on one host covers
that host's devices. A site policy that names devices by their address
alone no longer matches them: name the node too.

### Self-service tenant actions

| Action | Resource | Who |
|---|---|---|
| `createOwnTenant` | `Glidex::Directory` | Only base policy `base.self-service-tenant`: a user of the directory when its [settings](#directory-settings) allow them (everyone, or members of the creator teams), or a personal token of such a user that isn't narrowed to some roles (a service account can't). No role gives it; a site `forbid` can narrow it. |
| `deleteOwnTenant` | `Glidex::Tenant` | `tenant-admin` of a self-service tenant, with a recent login, when the directory lets its administrators delete it. Others need `deleteTenant`. |
| `approveTenant` | `Glidex::Tenant` | `directory-admin`. |
| `readDirectorySettings` | `Glidex::Directory` | `directory-auditor`, `directory-admin`. |
| `updateDirectorySettings` | `Glidex::Directory` | `directory-admin`. |

The `Glidex::Directory` entity carries `self_service`,
`self_service_all` and `self_service_teams` for policies to read.

### Workload federation actions

| Action | Resource | Who |
|---|---|---|
| `readTenantFederations` | `Glidex::Tenant` | `tenant-auditor`, `tenant-admin`, `directory-auditor`, `directory-admin`. |
| `manageTenantFederations` | `Glidex::Tenant` | `tenant-admin`, `directory-admin`, with a recent login. |

A token from a [workload federation](workload-federation.md) has no
roles of its own: it is its rule's service account (`Glidex::Token`)
and has exactly the roles bound to that service account. To change what
a CI job may do, change the service account's bindings, or point the
rule at another service account. Site policies see the service
account's token as the principal, with `context.auth.method` `token`.

### Applying it

Site policies need `system-admin` and a recent login. From the web UI's
**Policies** tab (**Directory** page): **+ New site policy**, write it, **Validate**, then
**Simulate** to compare decisions for sample requests under the current
policies and with your draft, then **Save**. With `gxctl`:

```bash
gxctl policy validate site.console-needs-mfa console.cedar
gxctl policy put site.console-needs-mfa console.cedar --description "MFA for consoles"
gxctl policy list
gxctl policy show site.console-needs-mfa
gxctl policy put site.console-needs-mfa console.cedar --disable   # keep, but not in force
gxctl policy history site.console-needs-mfa
gxctl policy delete site.console-needs-mfa
```

- A change applies at once, on every server of a cluster.
- Each save is a new version; `authz.policy_history` (50) versions of
  each are kept.
- There can be at most 200 site policies, each at most 64 KiB.

### `would_lock_out`

Glidex refuses a policy change that would leave you unable to manage
policies, with `409 would_lock_out` ("after this change you could no
longer manage policies"). Fix the policy so it doesn't forbid you, for
example by excluding a team of administrators, and try again.

If you do lock yourself, or everyone, out, a break-glass administrator
on the host's socket can still undo it; site policies don't apply to
them:

```bash
sudo gxctl policy delete site.too-broad
```

### Policy files

Site policies can also be files, for sites that manage configuration
with their own tools. Put `*.cedar` files in
`authz.policy_files_dir` (`/etc/glidex/policies`, `root:glidex`, mode
0750). A file may hold several policies; each needs its own
`@id("site.…")`, and an id can't be used by a file and the API at the
same time. File policies show in `gxctl policy list` and the web UI as
read-only.

The control plane reads the files at start. Check a policy before you
put it there (`validate` takes one policy at a time), then reload after
changing the directory:

```bash
gxctl policy validate site.lab-rules lab-rules.cedar
sudo install -m 0640 -o root -g glidex lab-rules.cedar /etc/glidex/policies/
gxctl policy reload
```

If a file doesn't parse or validate, `reload` fails and the policies in
force stay as they were; at start, the control plane stops with the
error.

## Audit log

Glidex records every write, every login and every denied request: who,
from where, the action, the target, the result and the policies that
decided it. Read it from the web UI's **Audit** page or:

```bash
gxctl audit --limit 50
gxctl audit --project web
gxctl audit --user <user-id> --since 1767225600000   # Unix milliseconds
```

Both show the newest entries. The **Audit** page shows 100 to a page,
newest first: *Older* and *Newer* move between pages, and a column
header sorts by that column (again, the other way). A sort by a column
other than the time covers the newest 20,000 matching entries; the page
says so when there are more: choose a project or a time to narrow it.
The **Project** filter's first choice reads all of the log you may read:
*All (cluster)*, or *All (my directory)* for someone of a hosted
directory (below); a project owner who reads no more chooses among the
projects they own. `gxctl audit` prints the newest page oldest first,
and the command for the page before it.

`auditor` and `system-admin` read all of it; a project's owners read
their project's. A [hosted
directory](authentication.md#hosting-other-organizations-directories)
keeps its own audit log, read by its `directory-admin`s and
`directory-auditor`s (`gxctl audit --directory <id>`, action
`readDirectoryAudit`), not by the host's operator; what its people do
with this cluster's projects is in both. Entries older than `audit.retention_days` (90) are
deleted. Each entry is also written to the control plane's journal:

```bash
journalctl -u glidex-control-plane | grep glidex_audit
```

Ship the journal to your log system if you need the trail kept longer
or out of the host's reach.
