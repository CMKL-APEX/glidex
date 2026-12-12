# Projects

A project is where your work lives. Every VM, disk, guest credential and
project network belongs to exactly one project; who may do what is
granted per project; quotas cap what a project may use.

Images are different: they are a library shared by every project (see
[Images and disks](images-and-disks.md)).

Every installation has a project named `default`, created at install. It
can't be deleted. The members of the `glidex-admin` group at the control
plane's first start are made its owners.

## Seeing your projects

**Web UI:** **Projects** in the header lists the projects you are a
member of, with each one's use against its quotas. Click a project for
its page: quotas, members, networks. When your projects are in more than
one tenant, a **Tenant** filter above the list shows one tenant's
projects.

**gxctl:**

```bash
gxctl project list
gxctl project show lab
```

If you are in no project yet, the list is empty: ask a project owner or
an administrator to add you.

## Choosing a project

Most commands work in one project at a time: lists show its VMs and
disks, and new resources are created in it.

**Web UI:** the **Project** selector in the header. Every page then shows
that project's resources. When your projects are in more than one
tenant, the selector groups them under each tenant's name. On a project's page, **Select this project**
does the same. Your choice is also saved as your default project.

**gxctl:** a project is chosen, in this order, by

1. `--project <name|id>` (or `-p`, or `GLIDEX_PROJECT`) on the command:

   ```bash
   gxctl --project lab list
   ```

2. a `"project"` key in the login profile in use;
3. your default project, kept by the control plane and shared with the
   web UI:

   ```bash
   gxctl project use lab     # set it
   gxctl project use -       # clear it
   ```

4. if none is set and you belong to exactly one project, that project.

`gxctl whoami` shows your default project and the one this session uses.
Over the API, pass `?project=<name|id>` or a `"project"` field.

## Roles

Each member of a project has one of four roles. Each role includes
everything of the roles above it.

| Role | Can |
|------|-----|
| `viewer` | See the project, its VMs, disks and usage |
| `operator` | Also start, stop and pause VMs, and open their consoles |
| `editor` | Also create, change (vCPUs, memory, kernel, policies) and delete VMs and disks, attach disks and networks to VMs, and see and manage guest credentials |
| `owner` | Also manage members and service-account tokens, give a VM one of the project's service accounts, read the project's audit log, and create and share project networks |

Viewers and operators don't see guest credentials.

Host-wide roles (for example `image-admin` for pulling images, or
`net-admin` for host networking) and how administrators assign them are
described in [Access control](../operator-guide/access-control.md).

## Members

A member is a user or a team bound to a role in the project. Owners
manage members.

**Web UI:** the project's page, **Members** card. The table lists each
binding; **Remove** deletes one. To add one, choose a **Role**, a
**Principal type** (User or Team) and the user or team, then **Add role**.
If you can't list users, type the user's email address, or their id
(they can find it with `gxctl whoami`). An address finds a user of your
directory whose identity provider verified it when they signed in, or
whom an administrator added by that address; a user who hasn't signed in
that way yet can't be found by it. On a tenant's page, an address that
finds nobody offers to send them an invitation instead.

**gxctl:**

```bash
gxctl binding list lab
gxctl binding add lab editor user:<user-id>
gxctl binding add lab viewer user:ada@example.org
gxctl binding add lab viewer team:<team-id>
gxctl binding remove lab <binding-id>
```

Roles can be written short (`editor`) or in full (`role.editor`). A
principal is `user:<id>` (or `user:<email>`), `team:<id>` or `token:<id>`. `binding list`
shows each binding's id.

Over the API: `GET`/`POST /projects/{id}/bindings` and
`DELETE /projects/{id}/bindings/{binding-id}`.

## Teams

A team is a named group of users; binding a team to a project gives every
member of it that role. Administrators create teams and manage their
members (the **Directory** page's **Users & roles** tab in the web UI,
`gxctl team …`):

```bash
gxctl team list
gxctl team create ops
gxctl team add-member ops <user-id>
gxctl team remove-member ops <user-id>
```

Teams can also come from outside Glidex:

- on the local socket, each of your Unix groups counts as a team named
  `unix:<group>`, so `team:unix:lab-users` grants a role to that group's
  members when they use `gxctl` on the host;
- the operator can map groups from the site's PAM or single sign-on setup
  to teams;
- an identity provider that provisions users over SCIM can push its
  groups as teams, and a directory sync from Google Workspace makes
  teams of the Google groups it reads. Such a team shows *from
  &lt;connector&gt;*: its name and the members the IdP put in it change
  at the IdP (in Google, for a directory sync), not in Glidex (Glidex
  refuses with `409 managed_by_connector`). Administrators can still add
  members by hand.

`gxctl whoami` lists the teams you are in.

## Quotas

A project's quotas cap what it may hold. Each is a number or unlimited:

| Quota | Counts |
|-------|--------|
| `vms` | VMs |
| `running_vms` | VMs running at once |
| `vcpus` | vCPUs of all VMs |
| `memory_mib` | Memory of all VMs, in MiB |
| `disk_gib` | Disk space, in GiB |
| `networks` | Project networks (2 by default) |
| `routers` | Project routers (1 by default) |
| `external_ips` | Outside addresses of routers (1 by default) |
| `image_gib` | The project's own [images](images-and-disks.md#project-images), in GiB (50 by default) |
| `devices.<pool>` | Devices VMs ask for from a [device pool](vms.md#devices-from-a-pool), per pool (for example `devices.a100`) |

A request that would go over a quota is refused with the limit, what is
in use and what was asked for. Administrators may go over a quota; that
is recorded in the audit log. New projects get the site's default
quotas: unless the operator changed them, only `networks`, `routers`,
`external_ips` and `image_gib` are limited.

**Web UI:** the **Projects** list and the project's **Quotas and usage**
card show use against each limit, with **Devices: &lt;pool&gt;** for each
pool that has a limit or is in use. **Edit quotas** (shown if you may
change them) takes a number per quota, and one per device pool the
project may use; an empty field is unlimited.

**gxctl:**

```bash
gxctl project quota lab                       # show use/limit
gxctl project quota lab vms=10 memory_mib=none
gxctl project quota lab devices.a100=2
```

`none` (or `unlimited`) removes a limit; keys you don't name keep their
value. `gxctl` sets the first six quotas in the table, `image_gib` and
`devices.<pool>`; `routers` and `external_ips` are set in the web UI or
the API.

A pool's devices count when a VM asks for them, whether it runs or not,
like `vcpus`. Over the limit, the request is refused with
`quota_exceeded` and resource `devices.<pool>`.

Changing quotas is an administrator's task, as is creating and deleting
projects.

## Device pools

GPUs and other host devices are handed out from **device pools** that an
administrator grants to projects or tenants. To see the pools your
project may use and how many devices of each are free:

```bash
gxctl pci pools --project lab
```

Anyone with a role in the project may look. The list includes the
project's **tenant pools**: shares of a cluster pool that the tenant's
administrator gave to some of its projects, each with a maximum
(`from`, `max` and `used` in the API's `GET /pci-pools?project=lab`).
The web UI's create form offers the same pools: GPU pools under
**GPUs (optional)**, the others under **Device Pools (optional)**.
How a VM asks for devices is in
[Devices from a pool](vms.md#devices-from-a-pool).

## Creating and deleting projects

If you may create projects, **Projects** shows **+ Create Project**:
give a **Name** (1-32 lowercase letters, digits and dashes), an optional
**Description** and, optionally, an **Owner**. If you may create
projects in more than one tenant, choose its **Tenant**: it starts at
the tenant of the project selected in the header. Or:

```bash
gxctl project create lab --description "Lab VMs"
gxctl project create lab --tenant cs-lab    # in tenant cs-lab (slug or id)
```

Without `--tenant`, gxctl creates the project in tenant `default`. It
adds no owner; add one with `binding add`. `gxctl project show` names
the project's tenant.

To delete a project it must not own any VMs, disks or credentials:
**Delete project** on its page, or `gxctl project delete lab` (it asks
for confirmation). Its service-account tokens are revoked with it. Nor
may it hold storage on a hyperstor cluster its tenant uses: while that
cluster's last report lists volumes, buckets or S3 keys of the project,
the delete is refused and names them. Empty them there first; the
delete goes through once the cluster's next report no longer lists
them.

On an installation with several tenants (organisations), each project
belongs to one tenant, shown in the **Tenant** column. See
[Access control](../operator-guide/access-control.md).

## A tenant of your own

Where your directory allows it, you can create tenants yourself: for a
lab, a course or a team. Your directory may call them something else
(*Labs*, say); the web UI uses its word. When you may, the header shows
**Directory**, and its **Tenants** tab shows **+ Create Tenant**: give a
slug and a name. The form says how many more you may create, and whether
a directory administrator approves it first. Or:

```bash
gxctl tenant create ml-lab --name "Machine learning lab"
```

Your directory may also make one for you the first time you sign in, if
you aren't yet a member of any; it is named after you (only a directory
administrator can rename a tenant). You become its `tenant-admin`: you add its members, give them roles and
create its projects. The directory decides:

- who may (everyone, or members of some teams);
- how many you may have created (3 unless it says otherwise; deleting
  one frees its place), and how many there may be in all;
- whether a directory administrator approves each first. Until then it
  is *pending approval* and holds no projects;
- a prefix put before your slug (`lab-ml-lab`);
- whether you may delete it yourself once it holds nothing (on its page,
  or `gxctl tenant delete <t>`; it needs a recent login).

A new tenant can hold projects; its VMs need the cluster to admit it.
Where the operator turned on automatic admission, that happens when it
is created (or approved), with the cluster's default cap; otherwise ask
the operator ([Automatic admission](../operator-guide/access-control.md#automatic-admission)).

## Clusters of other organizations

A tenant can use a cluster another organization runs (a storage
cluster, say). Its page's **Clusters of other organizations** card lists
the ones it uses, with what each last reported of it, and how it got
there:

- **With an offer**: that cluster's operator sends the tenant's
  administrator an offer token; paste it in **Use a cluster** and
  **Accept offer**.
- **With none**, for a cluster your directory trusts as a whole: it is
  listed under **Trusted by your directory**, with **Opt in**. The
  cluster admits the tenant at once, or marks it *pending* until its
  operator approves; a *refused* tenant may **Ask again**. Your
  directory may also opt every tenant in by itself.

**Opt out** leaves a cluster, or withdraws a pending opt-in; what the
tenant has there stays until that cluster's operator removes it. Opting
in and out takes the tenant's administrator and a recent login. Or:

```bash
gxctl tenant clusters ml-lab --available
gxctl tenant opt-in ml-lab --cluster <id>
gxctl tenant opt-out ml-lab --cluster <id>
```
