//! Cloud Hypervisor: the whole VM config on its command line (D9,
//! spec/12-reconciliation.md §8.2), and the runtime operations over its HTTP
//! API (`glidex-hv-client`).
//!
//! The command line is the `vm.create` payload of earlier releases, option
//! for option. Verified against v53.0 (spec §4, F1/F2), and on v54.1 and
//! the pinned v55.0 by the functional boot tests:
//! `image_type=` takes lower-case names (`vhd`, not the API's `FixedVhd`),
//! `mtu=` is accepted although `--help` does not list it, and a value
//! containing `,` must be double-quoted.

use super::{
    ConsoleDevice, HypervisorDriver, HypervisorError, HypervisorType, LaunchArgs,
    needs_shared_memory, resolve_binary, vfio_device_id, vfio_nics, vm_disks,
};
use crate::images::qemu_img::ImageType;
use crate::models::{VmConfig, VsockBinding};
use glidex_hv_client::{Observed, ch::ChClient};
use glidex_ovs::vm_port::VmPortBinding;
use std::path::Path;

/// Where `glidex-install` puts Cloud-Hypervisor's EDK2 UEFI firmware:
/// `~/.glidex/CLOUDHV.fd` on x86_64, `~/.glidex/CLOUDHV_EFI.fd` on aarch64.
/// Returns the path even if the file has not been downloaded.
pub fn default_firmware_path() -> Option<std::path::PathBuf> {
    let name = if cfg!(target_arch = "aarch64") {
        "CLOUDHV_EFI.fd"
    } else {
        "CLOUDHV.fd"
    };
    dirs::home_dir().map(|home| home.join(".glidex").join(name))
}

/// A value inside CH's `key=value,…` options: quoted when it holds a
/// comma (F2). Admission refuses `"` in paths (`check_command_line_path`).
fn q(value: &str) -> String {
    if value.contains(',') {
        format!("\"{}\"", value)
    } else {
        value.to_string()
    }
}

/// CH's command-line name of an image type.
fn image_type_name(t: ImageType) -> &'static str {
    match t {
        ImageType::Raw => "raw",
        ImageType::Qcow2 => "qcow2",
        ImageType::Vhdx => "vhdx",
        ImageType::FixedVhd => "vhd",
    }
}

/// `--disk` values, `[root, data disks…, seed]` (`vm_disks`).
fn disk_args(config: &VmConfig) -> Vec<String> {
    vm_disks(config)
        .into_iter()
        .map(|d| {
            // A hyperstor volume: hyperstor-vhost serves its socket, one
            // queue unless it offers more (spec/24-storage.md §11.2).
            if d.vhost {
                return format!("vhost_user=on,socket={},num_queues=1", q(&d.path));
            }
            let mut v = format!("path={}", q(&d.path));
            if d.read_only {
                v.push_str(",readonly=on");
            }
            // CH deprecated image-type auto-detection in v52; `None`
            // (unreadable image) leaves it out so CH reports the open error.
            if let Some(t) = d.format {
                v.push_str(",image_type=");
                v.push_str(image_type_name(t));
            }
            // CH refuses qcow2 backing files unless asked; only set for
            // linked disks glidex created.
            if d.backing_files {
                v.push_str(",backing_files=on");
            }
            v
        })
        .collect()
}

/// `--net` values.
fn net_args(config: &VmConfig) -> Vec<String> {
    config
        .nic_bindings
        .iter()
        // A DPU VF is a `--device` (`vfio_nics`), not a `--net`.
        .filter(|nic| !matches!(nic.binding, VmPortBinding::Vfio { .. }))
        .map(|nic| {
            let mut v = format!(
                "id={},mac={},num_queues={}",
                nic.id,
                nic.mac,
                2 * nic.queue_pairs.max(1) as u16
            );
            if let Some(mtu) = nic.mtu {
                v.push_str(&format!(",mtu={}", mtu));
            }
            match &nic.binding {
                VmPortBinding::Tap { ifname } => v.push_str(&format!(",tap={}", ifname)),
                // OVS's dpdkvhostuserclient is the client, so CH serves.
                VmPortBinding::VhostUser { socket } => v.push_str(&format!(
                    ",vhost_user=on,socket={},vhost_mode=server,queue_size={}",
                    q(&socket.to_string_lossy()),
                    glidex_ovs::tuning::VHOST_QUEUE_SIZE
                )),
                VmPortBinding::Vfio { .. } => unreachable!("filtered above"),
            }
            v
        })
        .collect()
}

/// Whether a `sched_ext` scheduler (such as `scx_pylon`) is attached,
/// per `sched_ext` (`/sys/kernel/sched_ext`).
fn sched_ext_enabled(sched_ext: &Path) -> bool {
    std::fs::read_to_string(sched_ext.join("state")).is_ok_and(|s| s.trim() == "enabled")
}

/// Turns off Cloud Hypervisor's kernel core scheduling (on by default,
/// `vm`) while a `sched_ext` scheduler is attached (spec/30-pylon.md P20).
/// On kernels without the `sched_ext` core-scheduling fixes a cookie next
/// to `sched_ext` can hang the host (CMKL-APEX/pylon#15), so `pylond`'s
/// guard refuses one with `EPERM`, and Cloud Hypervisor then won't start
/// the VM (glidex#547). Pylon's VMM runs without on that refusal, so Pylon
/// VMs keep their own driver's arguments.
fn core_scheduling_off(sched_ext: &Path, argv: &mut [String]) {
    if !sched_ext_enabled(sched_ext) {
        return;
    }
    if let Some(i) = argv.iter().position(|a| a == "--cpus")
        && let Some(cpus) = argv.get_mut(i + 1)
    {
        cpus.push_str(",core_scheduling=off");
    }
}

/// No `nested=on` on an aarch64 host whose KVM offers a guest no EL2
/// (spec/32-live-migration.md decision 23): Cloud Hypervisor refuses to
/// create such a VM. Without the boot step's file, nothing says it does,
/// so it is off too. x86_64 keeps it on (decision 10).
fn nested_needs_el2(
    arch: &str,
    kvm: Option<&glidex_hv_client::cpuid::KvmCpuidFile>,
    argv: &mut [String],
) {
    if arch != "aarch64" || kvm.and_then(|f| f.arm_el2) == Some(true) {
        return;
    }
    if let Some(i) = argv.iter().position(|a| a == "--cpus")
        && let Some(cpus) = argv.get_mut(i + 1)
    {
        *cpus = cpus.replace(",nested=on", "");
    }
}

/// Where a VM's VFIO devices go (spec/27-gpu-vms.md G3, G21): segment 0
/// holds the virtio devices and, unless the VM is `aligned` over several
/// host nodes, the VFIO devices that share no switch; `aligned` gives guest
/// node *i* segment *i+1*; then each switch group gets a segment of its own
/// on its guest node.
struct Segments {
    count: usize,
    /// Each VFIO device's segment.
    of: std::collections::BTreeMap<String, usize>,
    /// Each guest NUMA node's segments.
    per_node: Vec<Vec<usize>>,
}

fn segments(config: &VmConfig) -> Segments {
    let layout = super::guest_numa_layout(config);
    let multi = config.host_numa_node.is_none() && !layout.is_empty();
    let node_of = |p: &String| {
        layout
            .iter()
            .position(|(_, _, ds)| ds.contains(p))
            .filter(|_| multi)
    };
    let mut per_node: Vec<Vec<usize>> = if multi {
        (0..layout.len())
            .map(|i| if i == 0 { vec![0, 1] } else { vec![i + 1] })
            .collect()
    } else {
        vec![vec![0]]
    };
    let mut count = per_node.len() + usize::from(multi);
    let mut of: std::collections::BTreeMap<String, usize> = config
        .vfio_devices
        .iter()
        .map(|p| (p.clone(), node_of(p).map_or(0, |i| i + 1)))
        .collect();
    for g in &config.vfio_switch_groups {
        let members: Vec<&String> = g
            .iter()
            .filter(|p| config.vfio_devices.contains(p))
            .collect();
        if members.len() < 2 {
            continue;
        }
        per_node[node_of(members[0]).unwrap_or(0)].push(count);
        for p in members {
            of.insert(p.clone(), count);
        }
        count += 1;
    }
    Segments {
        count,
        of,
        per_node,
    }
}

/// The command line after the binary: everything `vm.create` used to get.
pub(crate) fn args(config: &VmConfig, api_socket: &str) -> Vec<String> {
    let mut a: Vec<String> = vec!["--api-socket".into(), format!("path={}", q(api_socket))];
    a.push("--cpus".into());
    // v54 turned nested virtualization off by default; glidex keeps it on,
    // as every release before did (spec/32-live-migration.md decision 10).
    let mut cpus = format!(
        "boot={},max={},nested=on",
        config.vcpu_count,
        config.effective_max_vcpus()
    );
    // Dedicated vCPUs (spec/22-host-topology.md §7.2): vCPU i on its host CPU.
    if !config.vcpu_pins.is_empty() {
        let pins: Vec<String> = config
            .vcpu_pins
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{i}@[{c}]"))
            .collect();
        cpus.push_str(&format!(",affinity=[{}]", pins.join(",")));
    }
    a.push(cpus);
    let mut mem = String::new();
    if needs_shared_memory(config) {
        mem.push_str(",shared=on");
    }
    if config.wants_hugepages() {
        mem.push_str(",hugepages=on");
        if let Some(size) = &config.hugepage_size {
            mem.push_str(&format!(",hugepage_size={size}"));
        }
    }
    let layout = super::guest_numa_layout(config);
    let segs = segments(config);
    let list = |v: &[usize]| {
        v.iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    match config.host_numa_node {
        // `aligned` over several host NUMA nodes (spec/27-gpu-vms.md §5): a
        // zone, a guest NUMA node and a PCI segment for its devices per
        // share. Segment 0 (virtio devices) is guest node 0's.
        None if !config.host_numa.is_empty() => {
            a.push("--memory".into());
            a.push("size=0".into());
            a.push("--memory-zone".into());
            a.extend(config.host_numa.iter().enumerate().map(|(i, s)| {
                format!(
                    "id=mem{i},size={}M{mem},host_numa_node={}",
                    s.memory_mib, s.node
                )
            }));
            a.push("--platform".into());
            a.push(format!("num_pci_segments={}", segs.count));
            a.push("--numa".into());
            a.extend(layout.iter().enumerate().map(|(i, (first, last, _))| {
                format!(
                    "guest_numa_id={i},cpus=[{first}-{last}],memory_zones=mem{i},pci_segments=[{}]",
                    list(&segs.per_node[i])
                )
            }));
        }
        // Guest RAM in one zone bound to the host NUMA node, seen by the
        // guest as its one NUMA node.
        Some(node) => {
            a.push("--memory".into());
            a.push("size=0".into());
            a.push("--memory-zone".into());
            a.push(format!(
                "id=mem0,size={}M{mem},host_numa_node={node}",
                config.mem_size_mib
            ));
            let segments = if segs.count > 1 {
                a.push("--platform".into());
                a.push(format!("num_pci_segments={}", segs.count));
                format!(",pci_segments=[{}]", list(&segs.per_node[0]))
            } else {
                String::new()
            };
            a.push("--numa".into());
            a.push(format!(
                "guest_numa_id=0,cpus=[0-{}],memory_zones=mem0{segments}",
                config.vcpu_count.saturating_sub(1)
            ));
        }
        None => {
            a.push("--memory".into());
            a.push(format!("size={}M{mem}", config.mem_size_mib));
            if segs.count > 1 {
                a.push("--platform".into());
                a.push(format!("num_pci_segments={}", segs.count));
            }
        }
    }

    // Firmware boot hands off to the disk's own bootloader.
    match &config.firmware_path {
        Some(fw) => {
            a.push("--firmware".into());
            a.push(fw.clone());
        }
        None => {
            a.push("--kernel".into());
            a.push(config.kernel_image_path.clone());
            if let Some(initrd) = &config.initrd_path {
                a.push("--initramfs".into());
                a.push(initrd.clone());
            }
            a.push("--cmdline".into());
            a.push(config.kernel_args.clone());
        }
    }
    // `tty` is CH's stdio: the shim's PTY, on whichever device the guest's
    // console is (spec/23-kernel-boot.md §5.2).
    let (console, serial) = match ConsoleDevice::of(config) {
        ConsoleDevice::Serial => ("off", "tty"),
        ConsoleDevice::Virtio => ("tty", "off"),
    };

    let disks = disk_args(config);
    if !disks.is_empty() {
        a.push("--disk".into());
        a.extend(disks);
    }
    let nets = net_args(config);
    if !nets.is_empty() {
        a.push("--net".into());
        a.extend(nets);
    }
    let nic_devices = vfio_nics(config);
    if !config.vfio_devices.is_empty() || !nic_devices.is_empty() {
        a.push("--device".into());
        a.extend(config.vfio_devices.iter().map(|p| {
            // `aligned`: on its guest NUMA node's segment; a switch group on
            // its own.
            let segment = match segs.of.get(p) {
                Some(&s) if s > 0 => format!(",pci_segment={s}"),
                _ => String::new(),
            };
            format!("path={},id={}{segment}", q(p), vfio_device_id(p))
        }));
        // DPU VFs, with the NIC's id (`net<i>`), so the device controller
        // never takes them for a user's VFIO device. Segment 0, with the
        // virtio NICs they stand in for.
        a.extend(nic_devices.iter().map(|(id, bdf)| {
            format!("path={},id={id}", q(&format!("/sys/bus/pci/devices/{bdf}")))
        }));
    }
    if let Some(VsockBinding {
        cid,
        socket: Some(socket),
    }) = &config.vsock
    {
        a.push("--vsock".into());
        a.push(format!("cid={cid},socket={}", q(socket)));
    }
    a.extend([
        "--console".into(),
        console.into(),
        "--serial".into(),
        serial.into(),
    ]);
    a
}

/// The kernel extractor's run (spec/23-kernel-boot.md §10.2): the appliance,
/// the image read-only, the raw output disk, the serial port on stdio; no
/// API socket, no NIC, 1 vCPU and 1 GiB.
pub(crate) fn extractor_args(
    bin: &str,
    (kernel, initrd): (&str, &str),
    cmdline: &str,
    (disk, format, backing_files): (&str, ImageType, bool),
    out: &str,
) -> Vec<String> {
    [
        bin,
        "--cpus",
        "boot=1",
        "--memory",
        "size=1024M",
        "--kernel",
        kernel,
        "--initramfs",
        initrd,
        "--cmdline",
        cmdline,
        "--disk",
    ]
    .map(String::from)
    .into_iter()
    .chain([
        // A linked disk glidex made opens its image (§10.5).
        format!(
            "path={},readonly=on,image_type={}{}",
            q(disk),
            image_type_name(format),
            if backing_files {
                ",backing_files=on"
            } else {
                ""
            }
        ),
        format!("path={},image_type=raw", q(out)),
    ])
    .chain(["--serial", "tty", "--console", "off"].map(String::from))
    .collect()
}

const GIB: u64 = 1 << 30;

/// The VM's 64-bit device BARs fit their PCI segments' windows, as Cloud
/// Hypervisor v53 lays them out (spec/27-gpu-vms.md G13): the 64-bit space
/// runs from above guest RAM (4 GiB, or RAM + 1 GiB past 3 GiB) to the top
/// of the guest's physical addresses less 64 KiB and 1 MiB of platform
/// devices; segments share it equally in 4 GiB units, the last taking the
/// rest; each segment places its devices' BARs in config order, top down,
/// each aligned to its size. CH's own error names no device. `phys_bits`:
/// the host's, capped at CH's default 46. `bars` gives a device's 64-bit
/// BAR sizes in bytes. Virtio devices' small BARs on segment 0 are left
/// out.
pub(crate) fn check_mmio64(
    config: &VmConfig,
    phys_bits: u32,
    bars: &dyn Fn(&str) -> Vec<u64>,
) -> Result<(), String> {
    if config.vfio_devices.is_empty() {
        return Ok(());
    }
    let layout = super::guest_numa_layout(config);
    let multi = config.host_numa_node.is_none() && !layout.is_empty();
    let ram = if multi {
        config.host_numa.iter().map(|s| s.memory_mib).sum::<u64>()
    } else {
        u64::from(config.mem_size_mib)
    } << 20;
    let end = (1u64 << phys_bits.min(46)) - (1 << 16) - (1 << 20);
    let start = if ram <= 3 * GIB { 4 * GIB } else { ram + GIB };
    let segs = segments(config);
    let segments = segs.count as u64;
    let unit = end.saturating_sub(start) / (4 * GIB * segments) * 4 * GIB;
    if unit == 0 {
        return Err(format!(
            "no room for 64-bit PCI devices: the guest's {} GiB of memory leaves too little \
             below the host's {phys_bits}-bit physical addresses for {segments} PCI segment(s)",
            ram / GIB
        ));
    }
    for seg in 0..segments {
        let lo = start + unit * seg;
        let hi = if seg + 1 == segments { end } else { lo + unit };
        // Free ranges [from, to), highest last.
        let mut free = vec![(lo, hi)];
        let on_seg = config
            .vfio_devices
            .iter()
            .filter(|p| segs.of.get(*p).copied().unwrap_or(0) as u64 == seg);
        for p in on_seg {
            for size in bars(p) {
                let align = size.max(4096);
                let placed = free.iter().enumerate().rev().find_map(|(i, &(from, to))| {
                    let at = to.checked_sub(size)? / align * align;
                    (at >= from).then_some((i, at))
                });
                let Some((i, at)) = placed else {
                    return Err(format!(
                        "{}'s 64-bit BAR of {} MiB doesn't fit PCI segment {seg}'s window \
                         ({} GiB at {lo:#x}) with the devices before it: give the VM fewer \
                         devices on that NUMA node, shrink the GPU's window (a pool's \
                         bar_mib), or use QEMU",
                        super::vfio_bdf(p),
                        size >> 20,
                        (hi - lo) / GIB
                    ));
                };
                let (from, to) = free.remove(i);
                if at + size < to {
                    free.insert(i, (at + size, to));
                }
                if from < at {
                    free.insert(i, (from, at));
                }
            }
        }
    }
    Ok(())
}

/// The host's physical address bits (`/proc/cpuinfo`'s `address sizes`).
fn host_phys_bits() -> Option<u32> {
    std::fs::read_to_string("/proc/cpuinfo")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("address sizes")?.split(':').nth(1))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// [`check_mmio64`] against this host's devices; skipped when the host's
/// address bits can't be read.
pub(crate) fn check_mmio64_here(config: &VmConfig) -> Result<(), HypervisorError> {
    match host_phys_bits() {
        Some(bits) => check_mmio64(config, bits, &super::device_bars64)
            .map_err(HypervisorError::InvalidConfig),
        None => Ok(()),
    }
}

/// Cloud Hypervisor's event monitor, beside its API socket in the VM's
/// directory: a live migration's source reads its send's passes from it
/// (spec/32-live-migration.md §14). Cloud Hypervisor truncates it when it
/// starts.
pub const EVENTS_FILE: &str = "ch-events.json";

/// `--event-monitor path=<the API socket's directory>/ch-events.json`.
pub(super) fn event_monitor_args(api_socket: &str) -> [String; 2] {
    let path = Path::new(api_socket).with_file_name(EVENTS_FILE);
    [
        "--event-monitor".into(),
        format!("path={}", q(&path.to_string_lossy())),
    ]
}

pub struct CloudHypervisorDriver;

/// A live migration's target for a VM on `hypervisor`
/// (spec/32-live-migration.md §4): a VMM with no VM, which the shim then
/// asks to receive one over `migration_socket` (`LaunchFile::receive`).
/// The VM's configuration comes from the source, so nothing of it is on
/// this command line. A Pylon VM needs Pylon's own VMM: Cloud Hypervisor
/// doesn't know its `--pylon` options (decision 29).
pub(crate) fn receive_args(
    hypervisor: HypervisorType,
    api_socket: &str,
    migration_socket: &str,
) -> Result<(LaunchArgs, String), HypervisorError> {
    let name = match hypervisor {
        HypervisorType::CloudHypervisor => "cloud-hypervisor",
        HypervisorType::Pylon => "pylon",
        HypervisorType::Qemu => {
            return Err(HypervisorError::Unsupported(
                "QEMU VMs don't live-migrate".into(),
            ));
        }
    };
    let bin = resolve_binary(name).ok_or_else(|| {
        HypervisorError::ProcessStart(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{name} is not installed"),
        ))
    })?;
    Ok((
        LaunchArgs {
            argv: receive_argv(&bin.to_string_lossy(), api_socket),
            fallback: None,
        },
        format!("unix:{migration_socket}"),
    ))
}

/// A VMM with no VM and only its API socket: a migration's target, or a
/// VMM a snapshot is restored into.
pub(crate) fn receive_argv(bin: &str, api_socket: &str) -> Vec<String> {
    let mut a = vec![
        bin.to_string(),
        "--api-socket".into(),
        format!("path={}", q(api_socket)),
    ];
    // The guest it receives may be sent on from here later.
    a.extend(event_monitor_args(api_socket));
    a
}

impl HypervisorDriver for CloudHypervisorDriver {
    fn hypervisor_type(&self) -> HypervisorType {
        HypervisorType::CloudHypervisor
    }

    fn launch_args(
        &self,
        config: &VmConfig,
        api_socket: &str,
    ) -> Result<LaunchArgs, HypervisorError> {
        let bin = resolve_binary("cloud-hypervisor").ok_or_else(|| {
            HypervisorError::ProcessStart(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "cloud-hypervisor is not installed",
            ))
        })?;
        check_mmio64_here(config)?;
        let mut argv = vec![bin.to_string_lossy().into_owned()];
        argv.extend(args(config, api_socket));
        argv.extend(event_monitor_args(api_socket));
        core_scheduling_off(Path::new("/sys/kernel/sched_ext"), &mut argv);
        let kvm = glidex_hv_client::cpuid::KvmCpuidFile::read(&crate::node::kvm_cpuid_path()).ok();
        nested_needs_el2(std::env::consts::ARCH, kvm.as_ref(), &mut argv);
        Ok(LaunchArgs {
            argv,
            fallback: None,
        })
    }

    fn observe(&self, api_socket: &str) -> Result<Observed, HypervisorError> {
        Ok(ChClient::new(api_socket).observe()?)
    }

    fn pause(&self, api_socket: &str) -> Result<(), HypervisorError> {
        Ok(ChClient::new(api_socket).pause()?)
    }

    fn resume(&self, api_socket: &str) -> Result<(), HypervisorError> {
        Ok(ChClient::new(api_socket).resume()?)
    }

    fn snapshot(
        &self,
        api_socket: &str,
        dir: &Path,
        wait: std::time::Duration,
    ) -> Result<(), HypervisorError> {
        Ok(ChClient::new(api_socket).snapshot(dir, wait)?)
    }

    fn restore_args(&self, api_socket: &str) -> Result<LaunchArgs, HypervisorError> {
        let bin = resolve_binary("cloud-hypervisor").ok_or_else(|| {
            HypervisorError::ProcessStart(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "cloud-hypervisor is not installed",
            ))
        })?;
        Ok(LaunchArgs {
            argv: receive_argv(&bin.to_string_lossy(), api_socket),
            fallback: None,
        })
    }

    fn add_device(&self, api_socket: &str, device_path: &str) -> Result<(), HypervisorError> {
        Ok(ChClient::new(api_socket).add_device(device_path, &vfio_device_id(device_path))?)
    }

    fn remove_device(&self, api_socket: &str, device_path: &str) -> Result<(), HypervisorError> {
        let ch = ChClient::new(api_socket);
        // A guest launched before ids started with a letter has the old one.
        ch.remove_device(&vfio_device_id(device_path))
            .or_else(|_| ch.remove_device(&super::legacy_vfio_device_id(device_path)))?;
        Ok(())
    }

    fn resize_vcpus(&self, api_socket: &str, desired: u8) -> Result<(), HypervisorError> {
        Ok(ChClient::new(api_socket).resize_vcpus(desired)?)
    }
}

#[cfg(test)]
mod tests {
    /// QEMU VMs don't migrate, so nothing receives one (decision 29); which
    /// binary receives the others is the cluster tests'.
    #[test]
    fn nothing_receives_a_qemu_vm() {
        assert!(matches!(
            super::receive_args(super::HypervisorType::Qemu, "/a.sock", "/m.sock"),
            Err(super::HypervisorError::Unsupported(_))
        ));
    }

    /// A migration's target starts with no VM: only its API socket, and
    /// its event monitor beside it, for a later send from there.
    #[test]
    fn a_receiving_vmm_has_only_its_api_socket_and_events() {
        assert_eq!(
            super::receive_argv(
                "/usr/local/bin/cloud-hypervisor",
                "/run/glidex/vms/v/api.sock"
            ),
            [
                "/usr/local/bin/cloud-hypervisor",
                "--api-socket",
                "path=/run/glidex/vms/v/api.sock",
                "--event-monitor",
                "path=/run/glidex/vms/v/ch-events.json"
            ]
        );
        assert_eq!(
            super::event_monitor_args("/run/glidex/vms/a,b/api.sock")[1],
            "path=\"/run/glidex/vms/a,b/ch-events.json\""
        );
    }

    use super::*;
    use crate::images::qemu_img::{DiskFormat, detect_image_type};
    use crate::models::{NicBinding, VolumeBinding};

    fn config(extra: serde_json::Value) -> VmConfig {
        let mut base = serde_json::json!({
            "vcpu_count": 2, "mem_size_mib": 1024, "rootfs_path": "/d", "kernel_args": "console=hvc0 root=/dev/vda",
            "kernel_image_path": "/k"
        });
        base.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    /// The values that follow `flag` up to the next flag.
    fn values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        let Some(i) = args.iter().position(|a| a == flag) else {
            return Vec::new();
        };
        args[i + 1..]
            .iter()
            .take_while(|a| !a.starts_with("--"))
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn core_scheduling_is_off_only_under_sched_ext() {
        let dir = tempfile::tempdir().unwrap();
        let cpus = |state: Option<&str>| {
            if let Some(st) = state {
                std::fs::write(dir.path().join("state"), st).unwrap();
            }
            let mut a = args(&config(serde_json::json!({})), "/s");
            core_scheduling_off(dir.path(), &mut a);
            values(&a, "--cpus")
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        // No sched_ext at all, or none attached: Cloud Hypervisor's default.
        assert_eq!(cpus(None), ["boot=2,max=2,nested=on"]);
        assert_eq!(cpus(Some("disabled\n")), ["boot=2,max=2,nested=on"]);
        assert_eq!(
            cpus(Some("enabled\n")),
            ["boot=2,max=2,nested=on,core_scheduling=off"]
        );
        // Nothing to change without `--cpus`.
        let mut none = vec!["--memory".to_string(), "size=1M".to_string()];
        core_scheduling_off(dir.path(), &mut none);
        assert_eq!(none, ["--memory", "size=1M"]);
    }

    #[test]
    fn nested_on_aarch64_only_with_el2() {
        use glidex_hv_client::cpuid::KvmCpuidFile;
        let cpus = |arch: &str, el2: Option<bool>, file: bool| {
            let mut a = args(&config(serde_json::json!({})), "/s");
            let f = KvmCpuidFile {
                arm_el2: el2,
                ..Default::default()
            };
            nested_needs_el2(arch, file.then_some(&f), &mut a);
            values(&a, "--cpus")
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(cpus("x86_64", None, true), ["boot=2,max=2,nested=on"]);
        assert_eq!(cpus("x86_64", None, false), ["boot=2,max=2,nested=on"]);
        assert_eq!(
            cpus("aarch64", Some(true), true),
            ["boot=2,max=2,nested=on"]
        );
        assert_eq!(cpus("aarch64", Some(false), true), ["boot=2,max=2"]);
        assert_eq!(cpus("aarch64", None, false), ["boot=2,max=2"]);
    }

    #[test]
    fn kernel_boot_command_line() {
        let a = args(
            &config(serde_json::json!({})),
            "/run/glidex-cp/vms/x/api.sock",
        );
        assert_eq!(
            values(&a, "--api-socket"),
            ["path=/run/glidex-cp/vms/x/api.sock"]
        );
        assert_eq!(values(&a, "--cpus"), ["boot=2,max=2,nested=on"]);
        assert_eq!(values(&a, "--memory"), ["size=1024M"]);
        assert_eq!(values(&a, "--kernel"), ["/k"]);
        assert_eq!(values(&a, "--cmdline"), ["console=hvc0 root=/dev/vda"]);
        assert!(values(&a, "--firmware").is_empty());
        assert!(values(&a, "--initramfs").is_empty());
        // `console=hvc0`: the virtio console is the guest console.
        assert_eq!(
            (values(&a, "--console"), values(&a, "--serial")),
            (vec!["tty"], vec!["off"])
        );
        assert!(
            !a.iter()
                .any(|x| x == "--net" || x == "--device" || x == "--vsock")
        );
    }

    /// The vsock device: the fixed CID and the VM directory's socket
    /// (spec/29-workload-identity.md §7.2); a binding with no socket
    /// (QEMU's kind) gives none.
    #[test]
    fn the_vsock_device_is_on_the_command_line() {
        let mut c = config(serde_json::json!({}));
        c.vsock = Some(VsockBinding {
            cid: 3,
            socket: Some("/run/glidex-cp/vms/x/vsock.sock".into()),
        });
        let a = args(&c, "/run/glidex-cp/vms/x/api.sock");
        assert_eq!(
            values(&a, "--vsock"),
            ["cid=3,socket=/run/glidex-cp/vms/x/vsock.sock"]
        );
        c.vsock = Some(VsockBinding {
            cid: 7,
            socket: None,
        });
        assert!(!args(&c, "/x/api.sock").iter().any(|x| x == "--vsock"));
    }

    #[test]
    fn elastic_cpus_boot_and_max() {
        let a = args(
            &config(serde_json::json!({
                "vcpu_count": 2,
                "min_vcpus": 1,
                "max_vcpus": 8,
            })),
            "/run/glidex-cp/vms/x/api.sock",
        );
        assert_eq!(values(&a, "--cpus"), ["boot=2,max=8,nested=on"]);
    }

    #[test]
    fn kernel_boot_with_initramfs_on_the_serial_port() {
        let a = args(
            &config(serde_json::json!({
                "initrd_path": "/boot/initrd.img",
                "kernel_args": "console=ttyS0 root=LABEL=cloudimg-rootfs ro"
            })),
            "/s",
        );
        // CH takes the payload options in any order; this one is fixed.
        let i = |flag: &str| a.iter().position(|x| x == flag).unwrap();
        assert!(i("--kernel") < i("--initramfs") && i("--initramfs") < i("--cmdline"));
        assert_eq!(values(&a, "--initramfs"), ["/boot/initrd.img"]);
        assert_eq!(
            values(&a, "--cmdline"),
            ["console=ttyS0 root=LABEL=cloudimg-rootfs ro"]
        );
        assert_eq!(
            (values(&a, "--console"), values(&a, "--serial")),
            (vec!["off"], vec!["tty"])
        );
    }

    #[test]
    fn sixty_four_bit_bars_must_fit_their_pci_segment() {
        const GIB: u64 = 1 << 30;
        let dev = |a: &str| format!("/sys/bus/pci/devices/{a}");
        // An A100: 64 GiB and 32 MiB; an R9700 shrunk to 16 GiB, and 256 MiB.
        let bars = |p: &str| -> Vec<u64> {
            if p.ends_with(":03:00.0") {
                vec![16 * GIB, 256 << 20]
            } else {
                vec![64 * GIB, 32 << 20]
            }
        };
        // One segment, 4 GiB of RAM, 48 bits: an R9700 fits.
        let mut c = config(serde_json::json!({"mem_size_mib": 4096}));
        c.vfio_devices = vec![dev("0000:03:00.0")];
        assert_eq!(check_mmio64(&c, 48, &bars), Ok(()));
        assert_eq!(
            check_mmio64(&config(serde_json::json!({})), 30, &bars),
            Ok(())
        );

        // Two guest NUMA nodes (3 segments), 64 GiB, 39 bits: segments of
        // 148 GiB, the last 150 GiB with the rest, and a second 64 GiB BAR,
        // aligned to 64 GiB, finds no room under the first.
        let numa = |d0: Vec<&str>, d1: Vec<&str>| {
            let mut c = config(serde_json::json!({"mem_size_mib": 65536, "vcpu_count": 4}));
            c.host_numa = [d0, d1]
                .into_iter()
                .enumerate()
                .map(|(i, ds)| crate::models::NumaShare {
                    node: i as u32,
                    vcpus: 2,
                    memory_mib: 32768,
                    devices: ds.iter().map(|a| a.to_string()).collect(),
                })
                .collect();
            c.vfio_devices = ["0000:07:00.0", "0000:0b:00.0", "0000:87:00.0"]
                .into_iter()
                .map(dev)
                .collect();
            c
        };
        let apart = numa(vec!["0000:07:00.0"], vec!["0000:0b:00.0", "0000:87:00.0"]);
        let e = check_mmio64(&apart, 39, &bars).unwrap_err();
        assert!(
            e.starts_with(
                "0000:87:00.0's 64-bit BAR of 65536 MiB doesn't fit PCI segment 2's window (150 GiB"
            ),
            "{e}"
        );
        let mut one_each = numa(vec!["0000:07:00.0"], vec!["0000:0b:00.0"]);
        one_each.vfio_devices.pop();
        assert_eq!(check_mmio64(&one_each, 39, &bars), Ok(()));
        // The same three on 46 bits: room enough.
        assert_eq!(check_mmio64(&apart, 46, &bars), Ok(()));
        // CH caps the bits at 46: a 52-bit host gives no more room.
        assert_eq!(
            check_mmio64(&apart, 52, &bars),
            check_mmio64(&apart, 46, &bars)
        );

        // RAM up to near the top of 36 bits: no 4 GiB unit per segment.
        let mut big = config(serde_json::json!({"mem_size_mib": 61440}));
        big.vfio_devices = vec![dev("0000:03:00.0")];
        let e = check_mmio64(&big, 36, &bars).unwrap_err();
        assert!(e.starts_with("no room for 64-bit PCI devices"), "{e}");
    }

    #[test]
    fn firmware_boot_uses_the_serial_port() {
        let a = args(
            &config(serde_json::json!({"firmware_path": "/fw/CLOUDHV.fd"})),
            "/s",
        );
        assert_eq!(values(&a, "--firmware"), ["/fw/CLOUDHV.fd"]);
        assert!(values(&a, "--kernel").is_empty() && values(&a, "--cmdline").is_empty());
        assert_eq!(
            (values(&a, "--console"), values(&a, "--serial")),
            (vec!["off"], vec!["tty"])
        );
    }

    #[test]
    fn managed_disks_use_recorded_format_and_seed_stays_last() {
        let mut c = config(serde_json::json!({"cloud_init_path": "/run/x,y/seed.img"}));
        c.root_disk_binding = Some(VolumeBinding::File {
            path: "/disks/root.qcow2".into(),
            format: DiskFormat::Qcow2,
            backing_files: true,
            lock: None,
        });
        c.data_disk_bindings = vec![
            VolumeBinding::File {
                path: "/disks/data.raw".into(),
                format: DiskFormat::Raw,
                backing_files: false,
                lock: None,
            },
            // An LVM volume (spec/24-storage.md §19, H6).
            VolumeBinding::Block {
                path: "/dev/vg0/gx-d-1".into(),
            },
        ];
        assert_eq!(
            values(&args(&c, "/s"), "--disk"),
            [
                "path=/disks/root.qcow2,image_type=qcow2,backing_files=on",
                "path=/disks/data.raw,image_type=raw",
                "path=/dev/vg0/gx-d-1,image_type=raw",
                "path=\"/run/x,y/seed.img\",readonly=on,image_type=raw",
            ]
        );
        // An unreadable user-supplied rootfs: CH reports the open error.
        let c = config(serde_json::json!({"rootfs_path": "/nonexistent/root.img"}));
        assert_eq!(
            values(&args(&c, "/s"), "--disk"),
            ["path=/nonexistent/root.img"]
        );
    }

    /// A hyperstor volume (spec/24-storage.md §11.2): its vhost-user-blk socket,
    /// and guest memory shared with hyperstor-vhost.
    #[test]
    fn hyperstor_disks_are_vhost_user_sockets_with_shared_memory() {
        let mut c = config(serde_json::json!({}));
        c.root_disk_binding = Some(VolumeBinding::VhostUserBlk {
            socket: "/run/hyperstor/vhost/0123.sock".into(),
            volume: "0123".into(),
            map: "10.0.0.5:8849".into(),
        });
        let a = args(&c, "/s");
        assert_eq!(
            values(&a, "--disk"),
            ["vhost_user=on,socket=/run/hyperstor/vhost/0123.sock,num_queues=1"]
        );
        assert!(values(&a, "--memory")[0].contains("shared=on"), "{a:?}");
    }

    #[test]
    fn image_type_names_are_chs_cli_names() {
        assert_eq!(
            [
                ImageType::Raw,
                ImageType::Qcow2,
                ImageType::Vhdx,
                ImageType::FixedVhd
            ]
            .map(image_type_name),
            ["raw", "qcow2", "vhdx", "vhd"]
        );
    }

    #[test]
    fn numa_bound_memory_and_pinned_vcpus() {
        let mut c =
            config(serde_json::json!({"vcpu_count": 2, "hugepages": true, "hugepage_size": "2M"}));
        c.host_numa_node = Some(3);
        c.vcpu_pins = vec![49, 177];
        let a = args(&c, "/s");
        assert_eq!(
            values(&a, "--cpus"),
            ["boot=2,max=2,nested=on,affinity=[0@[49],1@[177]]"]
        );
        assert_eq!(values(&a, "--memory"), ["size=0"]);
        assert_eq!(
            values(&a, "--memory-zone"),
            ["id=mem0,size=1024M,hugepages=on,hugepage_size=2M,host_numa_node=3"]
        );
        assert_eq!(
            values(&a, "--numa"),
            ["guest_numa_id=0,cpus=[0-1],memory_zones=mem0"]
        );
    }

    /// spec/27-gpu-vms.md G21: a NIC and a GPU under one host switch get a
    /// segment of their own; a device alone stays on segment 0.
    #[test]
    fn a_switch_group_gets_its_own_segment() {
        let dev = |a: &str| format!("/sys/bus/pci/devices/0000:{a}");
        let mut c = config(serde_json::json!({"vcpu_count": 2}));
        c.vfio_devices = vec![dev("47:00.0"), dev("4b:00.0"), dev("4e:00.0")];
        c.vfio_switch_groups = vec![vec![dev("4b:00.0"), dev("4e:00.0")]];
        let segment = |a: &[String], addr: &str| {
            values(a, "--device")
                .iter()
                .find(|d| d.contains(addr))
                .map(|d| d.split(",pci_segment=").nth(1).unwrap_or("0").to_string())
                .unwrap()
        };
        let a = args(&c, "/s");
        assert_eq!(values(&a, "--platform"), ["num_pci_segments=2"]);
        assert_eq!(
            [
                segment(&a, "47:00.0"),
                segment(&a, "4b:00.0"),
                segment(&a, "4e:00.0")
            ],
            ["0", "1", "1"]
        );
        // On one host NUMA node: the guest's node holds both segments.
        c.host_numa_node = Some(1);
        let a = args(&c, "/s");
        assert_eq!(
            values(&a, "--numa"),
            ["guest_numa_id=0,cpus=[0-1],memory_zones=mem0,pci_segments=[0,1]"]
        );
        // Without a group, nothing changes.
        c.vfio_switch_groups.clear();
        let a = args(&c, "/s");
        assert!(values(&a, "--platform").is_empty());
        assert_eq!(
            values(&a, "--numa"),
            ["guest_numa_id=0,cpus=[0-1],memory_zones=mem0"]
        );
    }

    #[test]
    fn aligned_gets_a_zone_a_guest_node_and_a_segment_per_host_node() {
        let mut c = config(serde_json::json!({"vcpu_count": 4, "mem_size_mib": 4096}));
        c.vfio_devices = ["87:00.0", "90:00.0", "b7:00.0", "bd:00.0", "41:00.0"]
            .iter()
            .map(|a| format!("/sys/bus/pci/devices/0000:{a}"))
            .collect();
        c.host_numa = vec![
            crate::models::NumaShare {
                node: 5,
                vcpus: 2,
                memory_mib: 2048,
                devices: vec!["0000:b7:00.0".into(), "0000:bd:00.0".into()],
            },
            crate::models::NumaShare {
                node: 7,
                vcpus: 2,
                memory_mib: 2048,
                devices: vec!["0000:87:00.0".into(), "0000:90:00.0".into()],
            },
        ];
        let a = args(&c, "/s");
        assert_eq!(values(&a, "--memory"), ["size=0"]);
        assert_eq!(
            values(&a, "--memory-zone"),
            [
                "id=mem0,size=2048M,host_numa_node=5",
                "id=mem1,size=2048M,host_numa_node=7"
            ]
        );
        assert_eq!(values(&a, "--platform"), ["num_pci_segments=3"]);
        assert_eq!(
            values(&a, "--numa"),
            [
                "guest_numa_id=0,cpus=[0-1],memory_zones=mem0,pci_segments=[0,1]",
                "guest_numa_id=1,cpus=[2-3],memory_zones=mem1,pci_segments=[2]",
            ]
        );
        let devices = values(&a, "--device");
        let seg = |addr: &str| {
            devices
                .iter()
                .find(|d| d.contains(addr))
                .map(|d| d.split(",pci_segment=").nth(1).unwrap_or("0").to_string())
                .unwrap()
        };
        assert_eq!(
            (
                seg("b7:00.0"),
                seg("bd:00.0"),
                seg("87:00.0"),
                seg("90:00.0"),
                seg("41:00.0")
            ),
            ("1".into(), "1".into(), "2".into(), "2".into(), "0".into()),
            "{devices:?}"
        );
        // G21: two of node 0's devices under one switch move to a segment
        // of their own, still on guest node 0.
        c.vfio_switch_groups = vec![vec![
            "/sys/bus/pci/devices/0000:b7:00.0".into(),
            "/sys/bus/pci/devices/0000:bd:00.0".into(),
        ]];
        let a = args(&c, "/s");
        assert_eq!(values(&a, "--platform"), ["num_pci_segments=4"]);
        assert_eq!(
            values(&a, "--numa"),
            [
                "guest_numa_id=0,cpus=[0-1],memory_zones=mem0,pci_segments=[0,1,3]",
                "guest_numa_id=1,cpus=[2-3],memory_zones=mem1,pci_segments=[2]",
            ]
        );
        let devices = values(&a, "--device");
        assert!(
            devices
                .iter()
                .any(|d| d.contains("b7:00.0") && d.ends_with(",pci_segment=3")),
            "{devices:?}"
        );
    }

    #[test]
    fn hugepages_of_a_given_size() {
        let c = config(serde_json::json!({"hugepages": true, "hugepage_size": "2M"}));
        assert_eq!(
            values(&args(&c, "/s"), "--memory"),
            ["size=1024M,hugepages=on,hugepage_size=2M"]
        );
    }

    #[test]
    fn nics_hugepages_and_vfio() {
        use glidex_ovs::vm_port::VmPortBinding;
        let mut c = config(
            serde_json::json!({"hugepages": true, "vfio_devices": ["/sys/bus/pci/devices/0000:41:00.0"]}),
        );
        c.nic_bindings = vec![
            NicBinding {
                id: "net0".into(),
                mac: "02:00:00:00:00:01".into(),
                binding: VmPortBinding::Tap {
                    ifname: "gxabc-0".into(),
                },
                queue_pairs: 1,
                mtu: None,
            },
            NicBinding {
                id: "net1".into(),
                mac: "02:00:00:00:00:02".into(),
                binding: VmPortBinding::VhostUser {
                    socket: "/run/glidex/vhost/x.net1.sock".into(),
                },
                queue_pairs: 2,
                mtu: Some(9000),
            },
        ];
        let a = args(&c, "/s");
        assert_eq!(
            values(&a, "--net"),
            [
                "id=net0,mac=02:00:00:00:00:01,num_queues=2,tap=gxabc-0",
                "id=net1,mac=02:00:00:00:00:02,num_queues=4,mtu=9000,vhost_user=on,socket=/run/glidex/vhost/x.net1.sock,vhost_mode=server,queue_size=1024",
            ]
        );
        // vhost-user needs shared guest memory.
        assert_eq!(
            values(&a, "--memory"),
            ["size=1024M,shared=on,hugepages=on"]
        );
        assert_eq!(
            values(&a, "--device"),
            ["path=/sys/bus/pci/devices/0000:41:00.0,id=vfio_0000_41_00_0"]
        );
    }

    #[test]
    fn a_dpu_nic_is_a_vfio_device_without_shared_memory() {
        use glidex_ovs::vm_port::VmPortBinding;
        let mut c = config(serde_json::json!({
            "vfio_devices": ["/sys/bus/pci/devices/0000:41:00.0"]
        }));
        c.nic_bindings = vec![
            NicBinding {
                id: "net0".into(),
                mac: "02:00:00:00:00:01".into(),
                binding: VmPortBinding::Tap {
                    ifname: "gxabc-0".into(),
                },
                queue_pairs: 1,
                mtu: None,
            },
            NicBinding {
                id: "net1".into(),
                mac: "02:00:00:00:00:02".into(),
                binding: VmPortBinding::Vfio {
                    bdf: "0000:61:02.3".into(),
                },
                queue_pairs: 4,
                mtu: Some(1442),
            },
        ];
        let a = args(&c, "/s");
        // The tap stays a `--net`; the VF is no `--net` at all.
        assert_eq!(
            values(&a, "--net"),
            ["id=net0,mac=02:00:00:00:00:01,num_queues=2,tap=gxabc-0"]
        );
        // The user's device keeps its `vfio_…` id; the VF has the NIC's,
        // which the device controller never takes for a user's device.
        assert_eq!(
            values(&a, "--device"),
            [
                "path=/sys/bus/pci/devices/0000:41:00.0,id=vfio_0000_41_00_0",
                "path=/sys/bus/pci/devices/0000:61:02.3,id=net1",
            ]
        );
        assert_eq!(super::super::observed_vfio_id("net1"), None);
        // The VF does its own DMA: no shared guest memory.
        assert_eq!(values(&a, "--memory"), ["size=1024M"]);

        // A short address (as `virtnet` prints it) gets its domain.
        c.vfio_devices.clear();
        c.nic_bindings.truncate(1);
        c.nic_bindings.push(NicBinding {
            id: "net1".into(),
            mac: "02:00:00:00:00:02".into(),
            binding: VmPortBinding::Vfio {
                bdf: "61:02.3".into(),
            },
            queue_pairs: 1,
            mtu: None,
        });
        assert_eq!(
            values(&args(&c, "/s"), "--device"),
            ["path=/sys/bus/pci/devices/0000:61:02.3,id=net1"]
        );
    }

    #[test]
    fn detect_image_type_from_magic() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path.to_string_lossy().into_owned()
        };
        let mut qcow2 = b"QFI\xfb\x00\x00\x00\x03".to_vec();
        qcow2.resize(4096, 0);
        assert_eq!(
            detect_image_type(&write("a.qcow2", &qcow2)),
            Some(ImageType::Qcow2)
        );
        let mut vhdx = b"vhdxfile".to_vec();
        vhdx.resize(4096, 0);
        assert_eq!(
            detect_image_type(&write("a.vhdx", &vhdx)),
            Some(ImageType::Vhdx)
        );
        let mut vhd = vec![0u8; 4096];
        let footer = vhd.len() - 512;
        vhd[footer..footer + 8].copy_from_slice(b"conectix");
        vhd[footer + 60..footer + 64].copy_from_slice(&2u32.to_be_bytes());
        assert_eq!(
            detect_image_type(&write("a.vhd", &vhd)),
            Some(ImageType::FixedVhd)
        );
        assert_eq!(
            detect_image_type(&write("a.raw", &[0u8; 4096])),
            Some(ImageType::Raw)
        );
        assert_eq!(detect_image_type("/nonexistent/disk.img"), None);
    }

    /// F1: the pinned CH parses the whole command line (it fails only
    /// when opening the missing files). Skipped without cloud-hypervisor.
    #[test]
    fn cloud_hypervisor_parses_the_full_command_line() {
        use glidex_ovs::vm_port::VmPortBinding;
        let Some(bin) = resolve_binary("cloud-hypervisor") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut c = config(serde_json::json!({
            "firmware_path": "/nonexistent/CLOUDHV.fd", "cloud_init_path": "/nonexistent/a,b/seed.img",
            "vfio_devices": ["/sys/bus/pci/devices/0000:41:00.0"]
        }));
        c.root_disk_binding = Some(VolumeBinding::File {
            path: "/nonexistent/root.qcow2".into(),
            format: DiskFormat::Qcow2,
            backing_files: true,
            lock: None,
        });
        c.nic_bindings = vec![NicBinding {
            id: "net0".into(),
            mac: "02:00:00:00:00:01".into(),
            binding: VmPortBinding::Tap {
                ifname: "gxnope-0".into(),
            },
            queue_pairs: 2,
            mtu: Some(1500),
        }];
        c.vsock = Some(VsockBinding {
            cid: crate::vsock::HYBRID_GUEST_CID,
            socket: Some(dir.path().join("vsock.sock").to_string_lossy().into_owned()),
        });
        let api = dir.path().join("api.sock");
        // The kernel extractor's command line parses too (§10.2).
        let x = extractor_args(
            bin.to_str().unwrap(),
            ("/nonexistent/kernel", "/nonexistent/initrd"),
            "console=ttyS0 panic=-1 quiet",
            ("/nonexistent/a,b/disk.qcow2", ImageType::Qcow2, false),
            "/nonexistent/out.raw",
        );
        let out = std::process::Command::new(&x[0])
            .args(&x[1..])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(
            !err.contains("ParsingConfig") && !err.contains("required arguments"),
            "{err}"
        );
        assert!(
            x.contains(
                &"path=\"/nonexistent/a,b/disk.qcow2\",readonly=on,image_type=qcow2".to_string()
            ),
            "{x:?}"
        );
        // Firmware boot, then kernel boot with an initramfs.
        let mut kernel = c.clone();
        kernel.firmware_path = None;
        kernel.kernel_image_path = "/nonexistent/vmlinuz".into();
        kernel.initrd_path = Some("/nonexistent/initrd.img".into());
        for c in [c, kernel] {
            let out = std::process::Command::new(&bin)
                .args(args(&c, api.to_str().unwrap()))
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success());
            assert!(
                !err.contains("ParsingConfig") && !err.contains("required arguments"),
                "{err}"
            );
        }
    }
}
