# Installation

`glidex-install` installs Glidex and everything it needs on one host, and
brings an existing install up to date. Run it again at any time: it only
changes what is missing or outdated.

## Requirements

- Linux on x86_64 or aarch64, with KVM enabled (`/dev/kvm`), kernel 6.8
  or later: the pinned Cloud Hypervisor (v55.0 on x86_64, Pylon's 56.0
  build on aarch64) supports no older host kernel. QEMU is installed on x86_64 only; on aarch64 VMs run on Cloud
  Hypervisor, from Pylon's release (see [Cloud Hypervisor on
  aarch64](#cloud-hypervisor-on-aarch64)).
- systemd, for the services. Without it the installer still builds and
  installs the binaries, and you start them by hand.
- A package manager the installer knows: `apt-get`, `dnf`, `yum` or
  `pacman`.
- `sudo` rights. Run the installer as your normal user; it asks for your
  sudo password when it first needs root.
- `git` and a Rust toolchain (`cargo`) to build and run the installer
  itself. The installer keeps Rust up to date with `rustup` afterwards.
- Internet access to the distribution's package mirrors and to GitHub
  (Cloud Hypervisor, its firmware, Bun). Rustup, Bun, Cloud Hypervisor
  and its firmware are checked against a pinned SHA-256 before use.
  Once running, Glidex itself also connects out for image downloads,
  logins and, if you use them, directory sync and kernel extraction:
  see [Outbound connections](configuration.md#outbound-connections).

For [LVM-thin datastores](datastores.md#lvm-thin) only: LVM with
thin-pool support (`lvm2` and the thin-provisioning tools), and a volume
group with a thin pool that you make. The installer installs neither.

If `/dev/kvm` is missing, the installer says how to enable it (CPU
virtualization in the firmware setup, then `modprobe kvm_intel` or
`kvm_amd`; on aarch64, KVM is built in and needs a kernel entered at EL2)
and carries on; no VM can start until it is there.

## Install

```bash
git clone https://github.com/CMKL-APEX/glidex.git && cd glidex
cargo run -p glidex-install
```

The installer prints its plan, then:

1. Installs or updates system packages: build tools, OpenSSL headers,
   the disk and cloud-init tools (`qemu-img`, `sgdisk`, `growpart`,
   `mkdosfs`, `mtools`), QEMU and OVMF, `setcap`, and OVN and
   `conntrack` for cluster networks.
2. Installs Rust (if missing) and a pinned Bun release, then builds the
   Glidex binaries and the web UI. With `--prebuilt` it skips this step.
3. Creates the service users and groups (see [Users and
   groups](#users-and-groups)).
4. Installs a pinned Cloud Hypervisor release, a pinned
   [Pylon](#pylon) release when asked for, the Glidex binaries and the
   web UI, and the UEFI firmware.
5. Sets up VM networking: Open vSwitch, `glidex-netd` and the boot
   devices, if any (see [Host networking](host-networking.md)).
6. Writes the systemd units and configuration files, then starts or
   restarts the services.
7. Joins a cluster (with `--join`), registers datastores, and on a
   cluster member brings OVN up to the cluster's version (see [OVN on
   cluster members](#ovn-on-cluster-members)).

At the end it prints where the web UI and the API are, and the SHA-256
fingerprints of their certificates:

```text
     web UI:  https://<host>:5173
     API:     /run/glidex-cp/api.sock (members of glidex-users), https://<host>:8841 (tokens)
     web UI certificate SHA-256: <fingerprint>
     API certificate SHA-256: <fingerprint>
```

Compare these with what your browser shows before you accept the
certificate warning (see [TLS certificates](tls.md)). With
`--tailscale-cert`, the summary also gives the
`https://<node>.<tailnet>.ts.net:5173` address, and says whether the
UI already serves the Tailscale certificate there.

The installer added you to `glidex-users` and `glidex-admin`. Log out and
back in so your session has the new groups, then check:

```bash
systemctl status glidex-control-plane glidex-ui glidex-authd.socket
gxctl whoami
```

The installer does not change the firewall. Open what remote clients
need: TCP 5173 for the web UI, 8841 for the API (remote `gxctl` and API
clients), and 8842 between the nodes of a cluster.

## Options

Choices are saved in `/etc/glidex/install.conf` and reused by later runs;
a flag on the command line overrides the saved choice. Pass options after
`--`:

```bash
cargo run -p glidex-install -- --no-qemu --ovs-profile dpdk
```

| Option | Effect |
|---|---|
| `--no-qemu` | Skip QEMU and OVMF (Cloud Hypervisor only). |
| `--no-networking` | Skip Open vSwitch, `glidex-netd` and the host network settings. VMs then have no NICs. |
| `--no-services` | Don't install the systemd units, users and groups. You run `glidex-control-plane` and `glidex-ui` yourself. |
| `--ovs-profile kernel\|dpdk` | Open vSwitch datapath. `kernel` (default) needs nothing special, and turns off DPDK an earlier `dpdk` profile left on; `dpdk` reserves hugepages and PMD cores. See [Back to the kernel profile](host-networking.md#back-to-the-kernel-profile). |
| `--pmd-cpu-mask MASK` | OVS-DPDK PMD CPU mask, in hex. `auto` clears it. |
| `--allow-ovs-restart` | Allow restarting `ovs-vswitchd` while it has bridges (interrupts their traffic), also to turn DPDK off under the kernel profile. Not saved. |
| `--release-hugepages` | Kernel profile only: give back the hugepages an earlier `dpdk` profile reserved, once DPDK is off. Kept by default. Not saved. |
| `--vm-hugepages 1G=NODE:COUNT[,NODE:COUNT…]` | Reserve 1 GiB hugepages for VMs on these NUMA nodes, such as `1G=5:32,7:32`: writes a GRUB drop-in and runs `update-grub`. Takes effect at the next reboot; the installer doesn't reboot. `none` removes the drop-in. Needs GRUB with `update-grub` and Linux 5.16 or later. Not saved: the drop-in keeps the counts, and runs without the flag leave it alone. See [Hugepages](host-resources.md#hugepages). |
| `--gxctl-default-url URL` | The server a bare `gxctl auth login` offers on this host when it has no login profile and no control plane of its own (an agent): written to `/etc/glidex/gxctl.json`. Without the flag the file is left alone, so a provisioning tool can own it. Not saved. |
| `--no-ovn` | Skip OVN. Cluster networks need it; by default it is installed with its services off until the host is in a cluster. |
| `--tailscale-cert` | Serve the web UI with this node's Tailscale certificate, trusted by browsers at `https://<node>.<tailnet>.ts.net:5173`. Grants `glidex-ui` `TS_PERMIT_CERT_UID` in a `tailscaled` drop-in and restarts `tailscaled` once; refused, changing nothing, when another user already holds it or there is no `tailscaled`. Off unless chosen: an interactive run on a node with HTTPS certificates asks once. See [Tailscale certificates](tls.md#tailscale-certificates). |
| `--no-tailscale-cert` | Turn it off: removes the drop-ins the installer wrote (a grant you set by hand stays) and restarts `tailscaled` if it removed its grant. |
| `--with-pylon` (or `--pylon`) | Install the [Pylon](../user-guide/vms.md#elastic-cpu) hypervisor and its `pylond` core arbiter from the Pylon release this Glidex pins, checking each file's SHA-256, and keep them at that release on later runs. x86_64 only: on another architecture the install (and `deps`) refuses it before changing anything. See [Pylon](#pylon). |
| `--no-pylon` | Stop installing and updating Pylon, and stop and disable `glidex-pylond`. The binaries stay, so `--with-pylon` turns it back on; `glidex-install uninstall --remove-pylon` deletes them. Pylon VMs already on the host keep running, unmanaged; in a cluster, new ones go to other nodes. |
| `--pylon-from DIR` | For this run only, install a local Pylon build instead of the release: `DIR/pylon` (or `DIR/cloud-hypervisor`) and `DIR/pylond`, such as a `CMKL-APEX/pylon` checkout's `target/release`. The installer prints the build's version and warns when it has uncommitted changes. The next run without it installs the pinned release again. |
| `--qemu`, `--networking`, `--services`, `--ovn` | Undo an earlier `--no-…`. |
| `--datastore NAME=PATH` | Register `PATH` (a directory under `/srv/glidex`, mounted on every node) as shared datastore `NAME`. Repeatable. Not saved. See [Registering at install time](datastores.md#registering-at-install-time). |
| `--local-datastore NAME=PATH` | Register `PATH` as a node-local datastore `NAME`. Repeatable. Not saved. |
| `--datastore-default` | Make the first of these datastores the default for new disks. Not saved. |
| `--stord-allow-vg VG` | Let `glidex-stord` make LVM-thin volumes in volume group `VG`: adds it to `allowed_vgs` in `/etc/glidex/stord.json` (never removes one) and restarts `glidex-stord`. Repeatable. Not saved; the file keeps the list. You make the volume group and its thin pool. See [LVM-thin](datastores.md#lvm-thin). |
| `--vfio-devices LIST` | Bind these to `vfio-pci` at every boot, before glidex and other hypervisors start: pools or PCI addresses, comma-separated, each with its IOMMU group. A pool is looked up in the cluster's setting (from the running control plane), else in this host's `control-plane.json`, else read as a discovered pool's name (`amd-7551`). This host's `pci.overrides` set its window size, and devices `pci.exclude` keeps are never bound. A device already on `vfio-pci` is left alone. Recorded and enabled only (`glidex-vfio-boot.service`, `/etc/glidex/vfio-devices.json`, `/etc/modules-load.d/glidex-vfio.conf`); applied at the next boot. Not with `--no-networking`. See [Keep it across reboots](pci-passthrough.md#keep-it-across-reboots). |
| `--sriov PF=N` | Give physical function `PF` `N` SR-IOV VFs at every boot, before the binding. Repeatable or comma-separated; the last count for a PF wins. |
| `--no-vfio-devices` | Stop both at boot, and remove the unit and its files (what is bound now stays so until the next boot). |
| `--now` | Apply `--vfio-devices` and `--sriov` now as well, not only at the next boot. Never touches a device on `vfio-pci`, nor the VF count of a PF with a VF on `vfio-pci`. Not saved. |
| `--prebuilt` | Install the binaries already in `target/release` (or `$CARGO_TARGET_DIR/release`) and the built UI in `crates/glidex-ui/ui/dist` (built on another host with the same OS) instead of installing Rust and Bun and building. Refused, naming what is missing, unless every binary and the UI are there. Not saved. Installing one build on several servers keeps their UI files the same, which a load balancer needs (see [Behind a load balancer or tunnel](clusters.md#behind-a-load-balancer-or-tunnel)). The guest helper is not checked: without `target/<arch>-unknown-linux-musl/release/glidex-meta` the installer only prints a note, and guests reach metadata over the network only (see [the guest helper](#the-guest-helper-with---prebuilt)). |
| `--no-packages` | Install and upgrade no system packages, for a host whose packages a provisioning tool manages. Every dependency is checked first; if one is missing, the run stops before changing anything and names each missing package and how it was checked. Open vSwitch is started but not installed, and an OVN older than the cluster's is reported, not upgraded. Saved; `--packages` undoes it. See [Hosts managed by a provisioning tool](#hosts-managed-by-a-provisioning-tool). |
| `--assets DIR` | Take Cloud Hypervisor, its UEFI firmware and the Pylon release from `DIR` instead of downloading them. Each file has its release name and is checked against the pinned SHA-256; a missing or different file stops the run before anything changes. Not saved. |
| `-h`, `--help` | Show the options. |

`/etc/glidex/install.conf` holds `qemu`, `networking`, `services`,
`ovs_profile`, `pmd_cpu_mask`, `ovn`, and, once chosen,
`tailscale_cert`, `with_pylon`, `vfio_devices` and `sriov`, and
`packages=false` after `--no-packages`. The options
marked *not saved* above apply to the run they are given on only.

Without `--datastore` or `--local-datastore`, an interactive run
offers each filesystem mounted directly under `/srv/glidex` that isn't
a datastore yet: register it as a shared datastore named after its
directory (default no), and make it the default for new disks (default
no). Datastores are registered only when the services are installed
(not with `--no-services`); if that fails, the installer warns and goes
on.

Options for joining or leaving a cluster (`--join`, `--role`,
`--token-file`, `--advertise`, `--node-name`, `--import`, `--rejoin`,
`--node-id`, `--leave`, `--keep-resources --offline`) are described in
[Clusters](clusters.md). None of them is saved.

### OVN on cluster members

A member's OVN must be at least as new as the cluster's `ovn-northd`:
an older `ovn-controller` can't run the flows a newer northd compiles,
and VMs on that node lose their traffic on cluster networks. On a
cluster member with OVN on, the installer checks this after a join and
on every re-run:

1. It reads northd's version from the cluster's southbound database,
   with the node's own certificate. Until the cluster's OVN is on here,
   it says so and skips the check; re-run the installer later.
2. If the local `ovn-controller` is older, on `apt-get` hosts it
   upgrades `ovn-host` (and `ovn-common`, `ovn-central` where
   installed): from the distribution when it has a new enough version,
   else, on Ubuntu, from the Ubuntu Cloud Archive pocket that has one.
   For the Cloud Archive it installs `ubuntu-cloud-keyring` and writes
   `/etc/apt/sources.list.d/glidex-uca-ovn.list` and
   `/etc/apt/preferences.d/glidex-uca-ovn`, pinned so that only OVN
   comes from there.
3. It refuses to upgrade when the upgrade would remove another package
   (a vendor's OVS, say), and on other package managers it asks you to
   install the right OVN version yourself. Both stop the installer with
   the version needed.

An agent installs `ovn-host` only; servers and standalone hosts also get
`ovn-central`.

With `--no-packages`, step 2 doesn't upgrade: the installer stops with
the OVN version to install.

### Hosts managed by a provisioning tool

On a host whose packages a provisioning tool installs, the installer can
say what it needs and leave the installing to the tool:

1. `glidex-install deps --json [options]` prints what an install with
   those options needs, without changing anything or asking for sudo.
   Give the options you will install with (`--prebuilt`, `--no-qemu`,
   `--no-ovn`, `--with-pylon`, `--ovs-profile`), and `--role server`,
   `agent` or `standalone` (default: this host's role if it is in a
   cluster, else standalone). Without `--json` it prints a table.
   - `dependencies`: each system package (`package` for this host's
     package manager, and `packages` for apt, dnf and pacman), how the
     installer checks it (`probe`: a `command`, a `pkg_config` module or
     `any_file` of a list), whether it is for the `build` or at
     `runtime`, and `min_version` (`null` while glidex needs no
     particular version).
   - `downloads`: each pinned file (Cloud Hypervisor, its firmware, the
     Pylon release with `--with-pylon`) with its `name`, `url` and
     `sha256`, for the architecture `deps` runs on (`platform.arch`): on
     aarch64, `cloud-hypervisor-static-aarch64` from Pylon's release and
     `CLOUDHV_EFI.fd`. To
     prepare an aarch64 host's files, run the aarch64 build of
     `glidex-install`. Pylon's `pylon` and `pylond` are x86_64 only, so on aarch64
     `deps` and the install both refuse `--with-pylon` (without
     `--pylon-from`) before doing anything.
2. The tool installs the packages and puts the downloads in a directory.
   Installing OVN starts its services on Debian and Ubuntu; hold them off
   for that run (`policy-rc.d`) and start again only those that were
   running. glidex-netd starts what a cluster needs.
3. Install with `--prebuilt --no-packages --assets DIR`. With
   `--prebuilt` no build tools are needed (`clang`, `pkg-config`, the
   OpenSSL headers, `unzip`), and the installer needs no internet access.

#### The guest programs with `--prebuilt`

The installer builds the guest programs, the metadata helper
(`glidex-meta`) and the guest agent (`glidex-agent`), as static musl
binaries only when it builds glidex itself. With `--prebuilt`, build them
on the build host as well, or the installed host's VMs reach metadata
over the network only (VMs on OVN, isolated and bridged networks get
none) and have no agent:

```bash
scripts/build-guest-helper.sh out   # glidex-meta-x86_64, glidex-agent-x86_64, ...
```

Then copy each `out/<program>-<arch>` to
`target/<arch>-unknown-linux-musl/release/<program>` beside the
`target/release` the installer takes (`$CARGO_TARGET_DIR` if set). Each
release from v0.0.10 on also has `glidex-meta`'s files attached, with
their `SHA256SUMS`, and releases after v0.0.11 `glidex-agent`'s too.

## What gets installed

| Path | What |
|---|---|
| `/usr/local/bin/glidex-control-plane` | The control plane (API server). |
| `/usr/local/bin/gxctl` | The CLI. |
| `/usr/local/bin/glidex-ui` | The web UI server. |
| `/usr/local/bin/glidex-vm-shim` | Supervises one VM's hypervisor. |
| `/usr/local/bin/glidex-image-check` | Checks a downloaded image with `qemu-img`, confined, before glidex takes it. |
| `/usr/local/bin/glidex-netd` | The host networking helper (unless `--no-networking`). |
| `/usr/local/bin/glidex-authd` | The PAM helper for local passwords (unless `--no-services`). |
| `/usr/local/bin/glidex-stord` | The storage helper for LVM-thin datastores (unless `--no-services`). |
| `/usr/local/bin/glidex-metad` | The metadata endpoint for guests (unless `--no-networking` or `--no-services`). |
| `/usr/local/bin/cloud-hypervisor` | The pinned Cloud Hypervisor. |
| `/usr/local/bin/pylon`, `/usr/local/bin/pylond` | Pylon and its core arbiter, with `--with-pylon`. |
| `/usr/local/share/glidex/glidex-meta` | The guest metadata helper, which glidex puts on the seed disk of VMs with `metadata_helper` on (unless `--no-networking` or `--no-services`). Read by the control plane, never run on the host. |
| `/usr/local/share/glidex/glidex-agent` | The guest agent, which glidex puts on the seed disk of VMs with `guest_agent` on (unless `--no-networking` or `--no-services`). Read by the control plane, never run on the host. |
| `/usr/local/share/glidex/pylon-guest-agent` | Pylon's guest agent, with `--with-pylon`, for Pylon VMs' seed disks. |
| `/usr/local/share/glidex/vmm.json` | Which VMM is at `/usr/local/bin/cloud-hypervisor` (upstream Cloud Hypervisor, or Pylon's on aarch64), its release and its SHA-256, for the node's `versions.vmm`. |
| `/usr/local/share/glidex/ui/` | The built web UI. After an update, its `assets/` also holds the previous build's files, for pages opened before the update (see [Updating](#updating)). |
| `/etc/systemd/system/glidex-*.service`, `glidex-authd.socket`, `glidex-vm@.service`, `glidex-vms.slice` | The systemd units (see [Operator guide](README.md#components)). |
| `/etc/systemd/system/glidex-ui.service.d/50-tailscale-cert.conf`, `/etc/systemd/system/tailscaled.service.d/50-glidex-cert.conf` | With `--tailscale-cert`: the drop-ins that turn the UI's Tailscale certificate on and let `glidex-ui` fetch it. |
| `/etc/polkit-1/rules.d/50-glidex-vm.rules` | Lets the `glidex` user start, stop and kill its own `glidex-vm@` units and `glidex-image-check@` units, and nothing else. |
| `/etc/glidex/control-plane.json.example` | Every control plane setting with its default. The installer never writes `control-plane.json` itself. |
| `/etc/glidex/authd.json` | `glidex-authd` settings, written once and then left alone. |
| `/etc/glidex/gxctl.json` | gxctl's default server for a bare `gxctl auth login` (`default_url`), mode 0644. Written only with `--gxctl-default-url`. |
| `/etc/glidex/stord.json` | The volume groups `glidex-stord` may use (`allowed_vgs`). Written only with `--stord-allow-vg`; without it stord allows none. Yours to edit; kept on uninstall like your other files there. |
| `/etc/glidex/vm-shim.json` | The hypervisor binaries VMs may run. |
| `/etc/glidex/policies/` | Site policy files (`root:glidex`, mode 0750), empty. |
| `/etc/glidex/install.conf` | The installer's saved choices. |
| `/etc/pam.d/glidex` | The PAM service for web logins with local passwords. |
| `/etc/sysctl.d/90-glidex.conf` | `net.ipv4.ip_forward=1` for NAT networks and, with `--ovs-profile dpdk`, `vm.nr_hugepages` (kept after going back to the kernel profile unless `--release-hugepages`). The previous values are recorded for the uninstaller. |
| `/etc/default/grub.d/glidex-hugepages.cfg` | With `--vm-hugepages`: the 1 GiB pages the kernel reserves at boot, per NUMA node. |
| `/etc/modules-load.d/glidex.conf` | Loads `vfio-pci` at boot, with `--ovs-profile dpdk`. |
| `/etc/glidex/vfio-devices.json`, `/etc/modules-load.d/glidex-vfio.conf`, `/etc/systemd/system/glidex-vfio-boot.service` | With `--vfio-devices` or `--sriov`: what to bind and set at boot, and the unit that does it. |
| `/etc/systemd/system/glidex-kvm-cpuid.service`, `/run/glidex/kvm-cpuid.json` | The unit that reads what the host's KVM offers guests at each boot, and the file it writes. |
| `/srv/glidex/` | The datastore root (`root:root`, mode 0755), empty: mount or create [datastores](datastores.md) under it. |
| `/var/lib/glidex-control-plane/` | The `glidex` user's home. Its `.glidex/` holds the database, images, disks, firmware and the self-signed certificate. |

The installer also puts a copy of the Cloud Hypervisor firmware in your
own `~/.glidex/`, for a control plane you run by hand.

## Cloud Hypervisor on aarch64

On aarch64 the installer puts Pylon's `cloud-hypervisor-static-aarch64`
at `/usr/local/bin/cloud-hypervisor`, from the Pylon release Glidex pins
(`v0.0.13`, Cloud Hypervisor 56.0), checked against its pinned SHA-256.
It does so with or without `--with-pylon`, which stays x86_64 only.
Pylon's VMM is Cloud Hypervisor with Pylon's fixes, and one of them is
why it is used here: when it restores a VM, it leaves the CPU's
identification registers (MIDR, REVIDR and AIDR) to the host. Upstream
Cloud Hypervisor restores them, and KVM refuses a value other than its
own, so a VM can't move between two hosts whose KVMs report different
values, as on a chip with two kinds of core, such as the DGX Spark's.

- **Restart Cloud Hypervisor VMs after the switch.** A running VM keeps
  the binary it started with, and a VM moves only between nodes running
  the same VMM.
- **Which build a host runs.** `cloud-hypervisor --version` prints
  `cloud-hypervisor v56.0.0` for Pylon's build, so the installer writes
  what it installed, with its SHA-256, to
  `/usr/local/share/glidex/vmm.json` (on x86_64 too). The node reports it
  as `versions.vmm` while the binary still matches. A migration's check
  uses it ([Clusters](clusters.md)): replace the binary by hand and the
  node counts as running upstream Cloud Hypervisor until the installer
  runs again.

## Pylon

With `--with-pylon`, the installer downloads `pylon-x86_64`,
`pylond-x86_64` and `pylon-guest-agent-static` from the
[Pylon release](https://github.com/CMKL-APEX/pylon/releases) this
Glidex pins (`v0.0.13`), checks each against its pinned SHA-256, and
installs them as `/usr/local/bin/pylon`, `/usr/local/bin/pylond` and
`/usr/local/share/glidex/pylon-guest-agent` (the agent Glidex puts in
Pylon guests).
A file is replaced only when its SHA-256 differs; a new `pylond`
restarts `glidex-pylond`.

- **Restart Pylon VMs after an update.** A running VM keeps its `pylon`,
  and the VMM and `pylond` must come from the same release: a release
  can change what they share (v0.0.8-rc2 and v0.0.8-rc4 did), and
  `pylond` then refuses VMs started with the older `pylon`. Stop and
  start Pylon VMs once the installer has updated Pylon. From v0.0.8-rc4
  to v0.0.8 only the version they report changed, so VMs started with
  rc4's `pylon` keep registering. v0.0.9 and its release candidates
  share the same page as v0.0.8 (ABI version 3), so VMs started with
  v0.0.8's `pylon` keep registering too; restart them to get v0.0.9's
  VMM (Cloud Hypervisor v55.0). From rc1 to rc2, and from rc2 to rc3,
  only `pylond` changed, and from rc3 to v0.0.9 only the version they
  report, so a Pylon VM started with any v0.0.9 release candidate's
  `pylon` needs no restart. v0.0.10 shares the same page as v0.0.9, so
  VMs started with v0.0.9's `pylon` keep registering with v0.0.10's
  `pylond` and need no restart. v0.0.12 shares the same page too, so VMs
  started with v0.0.10's `pylon` keep registering with v0.0.12's
  `pylond`; restart them to get v0.0.12's VMM, which can snapshot a
  Pylon VM. VMs started with v0.0.12's `pylon` keep registering with
  v0.0.13's `pylond` too, and their kicks reach the guest, so they need
  no restart; restart them to get v0.0.13's VMM (Cloud Hypervisor 56.0).
  While `pylond` restarts, its VMs run unmanaged for a few seconds,
  until the new one listens and they register again.

- **Checkpoints of Pylon VMs** ([Checkpoints and forks](../user-guide/checkpoints.md))
  need a Pylon that can pause and snapshot a Pylon VM: v0.0.12 or later
  (Glidex pins v0.0.13). Restart Pylon VMs started with an older
  `pylon` to checkpoint them. A Pylon VM still running an older `pylon`
  is never paused for a checkpoint: the checkpoint fails, saying so.

- **Forks and the guest agent** ([Checkpoints and forks](../user-guide/checkpoints.md)).
  The guest agent goes on a VM's seed when the VM is created. Only VMs
  created, without `--no-guest-agent`, after their host was upgraded to
  a release whose agent freezes and runs the post-fork hook get
  filesystem-consistent checkpoints and forks that make themselves
  their own and bring their NICs up. Older VMs keep working, but their
  checkpoints are crash-consistent and their forks' NICs stay held until
  someone fixes the guest by hand and runs `gxctl nic-up`. The agent
  talks only to `glidex-metad` on the VM's own vsock port, which the
  host runs already; it needs nothing opened.

- **What it needs.** The release is built on Ubuntu 24.04: it needs
  glibc 2.38 or later, and `pylond` needs `libelf`, `zlib` and `zstd`
  (`libelf1t64`, `zlib1g` and `libzstd1`), which the installer adds. On
  another architecture or an older distribution, build Pylon yourself
  and install it with `--pylon-from`.

- **Its own slice.** `glidex-pylond` runs in `pylon.slice`, not
  `system.slice`. Keep it there: on Ubuntu's 6.17 kernel, under
  `system.slice`, any other thread the kernel places on `pylond`'s engine
  CPU (CPU 1 by default) gets no CPU time while the engine runs, the
  kernel's own workers included (#687). The 6.8 and 7.0 kernels share
  that CPU fairly either way.
- **Which Pylon a host runs.** `pylon --version` of the release prints
  Cloud Hypervisor's version (`cloud-hypervisor v56.0.0` for v0.0.13),
  not the release, so compare
  `sha256sum /usr/local/bin/pylon /usr/local/bin/pylond` with the
  release's `SHA256SUMS`.
- **Hosts that had Pylon before.** Earlier installers took Pylon from a
  local build without `--with-pylon`. They no longer do: a host that
  never chose it keeps its binaries as they are, and the installer says
  so. Run once with `--with-pylon` to move it to the release.

The host runs `glidex-pylond.service`. It listens
on `/run/pylon/pylond.sock` (group `glidex`) and starts before the
control plane. Pylon VMs register with it, and it parks and wakes their
vCPUs (see [Elastic CPU](../user-guide/vms.md#elastic-cpu)).

- **Which CPUs it manages.** `pylond` arbitrates the host CPUs in
  `PYLON_CORES`, `2-7` by default. To change it, write
  `PYLON_CORES=<list>` (such as `PYLON_CORES=4-31`) to
  `/etc/default/glidex-pylond` and restart `glidex-pylond`.
- **CPUs it reserves.** While `pylond` runs, the control plane reserves
  the first two cores of the host for it, with their hyperthreads: no VM
  is placed on them, and `gxctl node topology` shows them as reserved
  for `pylon`. See [Host resources](host-resources.md).
- **The `sched_ext` scheduler.** On a kernel built with `sched_ext`
  (6.12 or later), `pylond` attaches Pylon's `scx_pylon` kernel
  scheduler when it starts, and falls back to its own core table if
  that fails; the journal says which (`journalctl -u glidex-pylond`,
  at `RUST_LOG=info`, which the unit sets). `scx_pylon` then
  schedules every task on the host, not only VMs, until `pylond` stops.
  Check it with `cat /sys/kernel/sched_ext/state /sys/kernel/sched_ext/root/ops`
  (`enabled`, `pylon`). To keep it off, start `pylond` with
  `--no-scx` in a drop-in (`sudo systemctl edit glidex-pylond`):

  ```ini
  [Service]
  ExecStart=
  ExecStart=/usr/local/bin/pylond --socket /run/pylon/pylond.sock --cores ${PYLON_CORES} --no-scx
  ```
- **Cloud Hypervisor VMs next to `scx_pylon`.** While a `sched_ext`
  scheduler is attached, Glidex starts plain Cloud Hypervisor VMs with
  `core_scheduling=off`: on kernels without the `sched_ext`
  core-scheduling fixes, `pylond` refuses the kernel's core-scheduling
  cookies (a cookie there can hang the host), and Cloud Hypervisor would
  otherwise not start. Those VMs then aren't kept off each other's
  sibling hyperthreads on that host. Pylon VMs are: `scx_pylon` keeps
  their vCPUs apart itself. Hosts without `scx_pylon` keep Cloud
  Hypervisor's core scheduling.
- **The guest agent.** `pylond` sees a guest's demand only through
  `pylon-guest-agent` in the guest. On a host where `scx_pylon` is
  attached, Glidex puts the host's copy
  (`/usr/local/share/glidex/pylon-guest-agent`) on a Pylon VM's
  cloud-init seed, which installs and starts it at the first boot, and
  starts the VM with `min_vcpus` running; the agent's first report lets
  `pylond` park the rest. Elsewhere a Pylon VM gets no agent and keeps
  every vCPU running: without `scx_pylon` a parked vCPU doesn't wake on
  an interrupt, and the guest stalls on it.
- **Where a VM parks its vCPUs.** Glidex starts a Pylon VM with
  `park=kvm` when `scx_pylon` is attached on its host, and `park=vmm`
  otherwise: `pylond` refuses a VM that parks in KVM without
  `scx_pylon`. A VM keeps its mode until it restarts.
- **Is a VM managed?** `gxctl get <vm>` shows `Pylon: not managed`, and
  the VM's page *Not managed by pylond* under its vCPUs, when
  `pylond` has no registration for a running Pylon VM: it refused the
  VM (the VMM writes why in the VM's console log, `gxctl log <vm>`), or
  `pylond` isn't running. The VM still runs, with all its vCPUs, but
  nothing parks them. When `glidex-pylond` restarts, its VMs run
  unmanaged until the new `pylond` listens and then register again by
  themselves (from v0.0.8-rc4); a VM `pylond` refused registers again
  only when it restarts.

A host offers Pylon when `/usr/local/bin/pylon` is there; Pylon VMs also
need `pylond` running to scale. Elastic VMs run on any host with Cloud
Hypervisor or QEMU.

## Users and groups

| Name | Kind | Purpose |
|---|---|---|
| `glidex` | system user and group | Runs the control plane and the VM units. Only this user is in the `glidex` group, which opens `glidex-netd`'s, `glidex-authd`'s and `glidex-stord`'s sockets. |
| `glidex-ui` | system user and group | Runs the web UI. It may only use the control plane's UI socket. |
| `glidex-metad` | system user and group | Runs the metadata endpoint. It may only use the control plane's `metad.sock`. |
| `glidex-check` | system user and group | Runs `glidex-image-check@<image>.service`, which reads a downloaded image's header and converts raw images, with no network and only that image's work directory writable. The `glidex` user is in its group, to hand it the image. |
| `glidex-users` | group | People who may use `gxctl` on the local socket, `/run/glidex-cp/api.sock`, and log in to the web UI with their local password. |
| `glidex-admin` | group | Break-glass administrators: full rights on the local socket, whatever the policies say. |

The installer adds you to `glidex-users` and `glidex-admin`, and takes you
out of `glidex` if an earlier install put you there. Add other people with
`usermod`:

```bash
sudo usermod -aG glidex-users alice     # gxctl on this host, web UI login
sudo usermod -aG glidex-admin bob       # break-glass administrator
```

Keep `glidex-admin` small. On the first start, every member of
`glidex-admin` becomes a Glidex administrator (see [Access
control](access-control.md#the-first-administrators)); after that, give
people roles instead of adding them to this group.

## Updating

Pull the new source and run the installer again:

```bash
git pull
cargo run -p glidex-install
```

It updates system packages that came from its own list, Rust, Bun,
Cloud Hypervisor (on aarch64, Pylon's build), the binaries and the UI, and restarts the services
whose binary or unit changed. Running VMs keep running across a control
plane restart: each runs in its own `glidex-vm@<id>` unit. A running VM
keeps the Cloud Hypervisor binary it started with until it is restarted.
On Ubuntu, `needrestart` only lists the services that use an upgraded
library (such as Open vSwitch or a QEMU VM's unit); the installer
doesn't let it restart them, so restart them yourself when it suits.
Reload web UI tabs that were open before the update to get the new UI.
Until you do, they keep working: the installer keeps the previous UI
build's files beside the new one until the next update, and a tab that
asks for a file that is gone (open across two updates) reloads itself
once.

With the kernel profile saved, the installer also turns off DPDK it
finds on in `ovs-vswitchd`, for example after `gxctl ovs dpdk-init` or
a profile switch in the web UI, which don't change the saved profile.
With bridges it only says so unless you pass `--allow-ovs-restart`. To
keep DPDK, save the profile once with `--ovs-profile dpdk`.

On a cluster member, a re-run also brings OVN up to the cluster's
`ovn-northd` (see [OVN on cluster members](#ovn-on-cluster-members)).

### Upgrading from v0.0.9

- A cluster gets checkpoints and long operations only once every server
  runs v0.0.10 (see [Rolling upgrades](clusters.md#rolling-upgrades)).
- VMs started before the upgrade have no vsock device, so the guest
  metadata helper can't reach glidex from them. Stop and start a VM
  (a reboot from inside the guest is not enough) to give it one.
- While nodes run both releases, live-migrate (or evacuate) VMs only
  onto nodes already on v0.0.10. A VM started on v0.0.10 has the vsock
  device and the guest helper; moved onto a node still on v0.0.9, it
  keeps running but gets no metadata or identity tokens there, until it
  moves to, or restarts on, a node on v0.0.10. From v0.0.10 the
  migration check refuses such a move (*runs a release without the
  vsock relay*), so an evacuation leaves that VM where it is.
- Downloads and uploads of images are checked in the confined
  `glidex-image-check@` unit, which works in
  `<data dir>/images/check`. If you set `GLIDEX_IMAGE_DIR` to another
  directory, every download fails with *the image check unit works in
  …*; see [Configuration](configuration.md#environment-variables).
- A server that joined or rejoined a cluster while OVN was off, under
  an earlier release, may keep a stale mark that makes it act as if its
  OVN join were still pending. Before turning OVN on, delete
  `<data dir>/cluster/ovn-join-pending` on such a server.
- On aarch64, the installer replaces upstream Cloud Hypervisor with
  Pylon's build. Stop and start Cloud Hypervisor VMs there once every
  aarch64 node is upgraded; until then they can't move between nodes
  (see [Cloud Hypervisor on aarch64](#cloud-hypervisor-on-aarch64)).
- Pylon moves to v0.0.13. Pylon VMs started with v0.0.12 need no
  restart (see [Pylon](#pylon)).
- `system-admin` gives no directory role. If someone who runs the
  hosts can't see the directory's tenants, users or connectors, a
  `directory-admin` can now give them `directory-admin` or
  `directory-auditor` (`gxctl directory bind local directory-admin
  <principal>`, or **Users & roles**, **Directory roles**); they must be
  in the `admin` tenant first. See [Giving
  roles](access-control.md#giving-roles).
- Before you live-migrate VMs, run hyperstor v0.0.9 or later on
  every node (its `hyperstor-vhost` has
  [hyperstor#739](https://github.com/CMKL-APEX/hyperstor/pull/739)); with an older one a migrated guest's disk can hang (see
  [Clusters](clusters.md)).

If something else listens on port 8841 or 5173 (a control plane or UI you
started by hand), the installer leaves the service stopped and tells you
how to start it once the port is free.

## Uninstall

See what would be removed, then remove it:

```bash
cargo run -p glidex-install -- uninstall --dry-run
cargo run -p glidex-install -- uninstall
```

The uninstaller stops every VM (each gets its power button and grace
period), the services and `glidex-netd`; tears down Glidex host
networking (uplinks give the host's address back to its NIC, NAT,
bridges and VM ports are removed); then removes the units, binaries,
installer-written configuration, runtime directories, the users and the
groups. It also removes the boot devices' unit and files (devices stay
on `vfio-pci` until the next boot), and the `--vm-hugepages` drop-in (the
pages are given back at the next reboot). Kernel settings the installer
changed go back to their previous values. With `--tailscale-cert` on, it also removes the installer's
`tailscaled` drop-in and restarts `tailscaled`; a `TS_PERMIT_CERT_UID`
you set yourself stays.

By default it keeps your data and site configuration, and says so:

- `/var/lib/glidex-control-plane` and `~/.glidex` (VM database,
  credentials, images, disks, firmware);
- your files in `/etc/glidex` (`control-plane.json`, `netd.json`,
  policies, certificates);
- a locally edited `/etc/pam.d/glidex`;
- Open vSwitch, its DPDK settings and the hugepages they need, and the
  `cloud-hypervisor`, `pylon` and `pylond` binaries.

It never touches `/srv/glidex` and the datastores under it, nor the
volume groups of LVM-thin datastores and the volumes in them, not even
with `--purge-user-data`: unmount and remove them yourself.

| Option | Effect |
|---|---|
| `-n`, `--dry-run` | Show the plan and change nothing. |
| `-y`, `--yes` | Don't ask for confirmation. |
| `--remove-ovs` | Also remove Open vSwitch: the `openvswitch-switch` / `openvswitch-switch-dpdk` packages (via `apt-get`), or the source build in `/opt/glidex`. |
| `--reset-dpdk` | Clear the DPDK settings Glidex put in Open vSwitch. |
| `--remove-cloud-hypervisor` | Also delete the `cloud-hypervisor` binary. |
| `--remove-pylon` | Also delete the `pylon` and `pylond` binaries. |
| `--purge-user-data` | Also delete `~/.glidex`, `/var/lib/glidex-control-plane` (every VM, disk, image and credential) and the site configuration in `/etc/glidex`. This can't be undone. |

Take a host out of its cluster before you uninstall it (see
[Clusters](clusters.md)).
