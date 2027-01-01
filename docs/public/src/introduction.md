# Introduction

Glidex is a control plane for KVM virtual machines. It runs VMs on
[Cloud Hypervisor](https://www.cloudhypervisor.org/) (the default),
[QEMU](https://www.qemu.org/) or Pylon, a Cloud Hypervisor fork for
elastic VMs, and you drive it from a web UI, the
`gxctl` CLI, or its REST and RPC APIs. It runs on a single Linux host,
or on many hosts joined into one cluster.

## Features

- **Three hypervisors.** Cloud Hypervisor, QEMU and
  Pylon all boot distribution cloud images through UEFI firmware, or a
  kernel directly, take networks, disks and PCI (VFIO) devices, and
  support pause, resume and graceful shutdown.
- **Checkpoints and forks.** Checkpoint a running Cloud Hypervisor or
  Pylon VM and start forks from it, each with its own clone of the
  disks.
- **Elastic CPU.** A VM can have a range of vCPUs and a CPU weight. On
  Pylon the host parks idle vCPUs in microseconds; on Cloud Hypervisor
  and QEMU you change a running VM's vCPUs within the range.
- **Images and disks.** Pull checksum-verified cloud images (Ubuntu,
  Debian, Fedora, AlmaLinux) from a built-in catalog, or any image from
  an HTTPS URL. Each VM gets a thin root disk linked to its image, grown
  together with its root partition. Upload your own images and kernels
  to a project, share them, and publish them to the whole cluster.
- **Datastores.** Keep disks on each node's own disk, on a shared
  filesystem (NFS, CephFS), in LVM-thin pools, or in a hyperstor
  cluster, and move them between datastores.
- **GPUs and host resources.** Pass through GPUs and other PCI devices,
  by address or from device pools shared out to projects, with NUMA
  placement, dedicated CPUs and hugepages.
- **Guest logins.** Store a username with a password and/or SSH keys
  once, and pick it when you create a VM. Glidex puts it into a
  cloud-init seed it generates for the VM.
- **Networking.** NAT networks with DHCP, isolated networks, and
  bridged networks on the host's own LAN, built on Open vSwitch. Attach
  and detach a VM's networks after it is created. Uplinks
  can use the kernel, AF_XDP or DPDK; VM ports are tap or vhost-user.
- **Console.** Each VM's serial console in the browser or in `gxctl`,
  shared by any number of clients and logged to disk.
- **Projects and access control.** Projects with members and quotas,
  roles and teams, tenants and directories, API tokens, login with
  local accounts (PAM), single sign-on (OIDC, Google, JumpCloud) or
  passkeys, invitations, Cedar policies, and an audit log.
- **Self-service tenants.** A directory can let its users create
  tenants of their own (a lab, a team), within limits and with optional
  approval, or give each new user one at first sign-in. The operator
  can admit them automatically with a default cap and open device pools
  to all of them.
- **Workload identity.** Software in a VM gets short-lived identity
  tokens, and can act as a service account, from the VM's metadata
  endpoint, with no secret stored in the guest.
  Kubernetes API servers can accept those tokens.
- **Usage.** Metered CPU, memory, disk and network use, per project,
  VM, disk or network, by hour, day or billing month.
- **Clustering.** Many hosts act as one. Servers keep the cluster's
  state in a replicated store; agents only run VMs. Nodes join with a
  one-time token over mutual TLS, a scheduler places VMs and explains
  its choice, and nodes can be drained, removed and rejoined. Every node
  serves the web UI.
- **Live migration and long operations.** Move running Cloud Hypervisor
  and Pylon VMs between nodes, or evacuate a node. Migrations, evacuations, disk
  moves and image pulls run as operations you can follow and cancel.
- **Metrics.** Each server has a Prometheus endpoint.
- **Cluster networks.** With OVN, networks span every node, NAT traffic
  leaves through shared gateway nodes, and projects can have their own
  routers.

## How these docs are organized

- [Quick start](quick-start.md): install Glidex on one host and boot
  your first VM.
- [Concepts](concepts.md): the objects Glidex manages and the words
  these docs use for them.
- [User guide](user-guide/README.md): everyday work with VMs, images,
  disks, credentials, networks, projects, the console and usage.
- [Operator guide](operator-guide/README.md): installing, configuring,
  securing and running hosts and clusters.
- [Developer guide](developer-guide/README.md): the architecture, design
  decisions, algorithms and performance figures, for contributors.
- [`gxctl` reference](reference/gxctl.md): the CLI's commands.
- [API reference](api/README.md): the REST and RPC APIs.

If you use VMs on a Glidex host someone else runs, start with
[Logging in](user-guide/logging-in.md). If you are setting up a host,
start with the [Quick start](quick-start.md).
