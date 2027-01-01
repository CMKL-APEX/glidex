//! `glidex-install uninstall`: undo what the installer and glidex-netd did.
//!
//! Order matters: stop every VM unit (glidex-vm@*.service: each gets its
//! power button and grace), the control plane and netd, tear down
//! host networking with netd's own code (uplinks put the host's IP back on
//! its NIC and restore NIC drivers; NAT, bridges and VM ports are removed),
//! then remove units, binaries, configuration and state. Kernel settings
//! the installer changed (ip_forward, hugepages) go back to their recorded
//! previous values. OVS packages, DPDK settings (and the hugepages they
//! need), cloud-hypervisor, `~/.glidex`, the service user's data and the
//! site configuration in `/etc/glidex` (control-plane.json, netd.json,
//! policies) stay unless asked for, as does a locally edited
//! `/etc/pam.d/glidex`.

use crate::sysconfig;
use anyhow::{Context, Result, bail};
use colored::Colorize;
use std::path::{Path, PathBuf};
use std::process::Command;

/// In stop order: the UI, the control plane (stops VMs), glidex-authd and
/// glidex-stord, then netd.
pub const UNITS: &[&str] = &[
    "glidex-ui.service",
    "glidex-metad.service",
    "glidex-control-plane.service",
    "glidex-pylond.service",
    "glidex-authd.service",
    "glidex-authd.socket",
    "glidex-stord.service",
    "glidex-netd.service",
    "glidex-kvm-cpuid.service",
    // Stopping it unbinds nothing: devices stay on vfio-pci until reboot.
    "glidex-vfio-boot.service",
];
/// Units of the pinned OVS source build (removed only with --remove-ovs).
pub const OVS_SOURCE_UNITS: &[&str] =
    &["glidex-ovs-vswitchd.service", "glidex-ovsdb-server.service"];
pub const UNIT_DIR: &str = "/etc/systemd/system";
pub const NETD_DB: &str = "/var/lib/glidex/netd.db";
pub const SYSTEM_BIN_DIR: &str = "/usr/local/bin";
pub const BINARIES: &[&str] = &[
    "glidex-control-plane",
    "glidex-image-check",
    "gxctl",
    "glidex-netd",
    "glidex-ui",
    "glidex-authd",
    "glidex-stord",
    "glidex-vm-shim",
    "glidex-metad",
];
/// The VM unit template and its slice (spec/12-reconciliation.md §13).
pub const VM_UNIT_FILES: &[&str] = &[
    "glidex-vm@.service",
    "glidex-vms.slice",
    "glidex-image-check@.service",
];
pub const GROUP: &str = "glidex";
/// The web UI's user; its own group of the same name.
pub const UI_USER: &str = crate::UI_USER;
/// The metadata endpoint's user; its own group of the same name.
pub const METAD_USER: &str = crate::METAD_USER;
/// Groups of people (spec/11-security.md §4), removed with glidex.
pub const PEOPLE_GROUPS: &[&str] = &[crate::USERS_GROUP, crate::ADMIN_GROUP];
pub const CONFIG_DIR: &str = "/etc/glidex";
/// What the installer itself puts in `CONFIG_DIR`. The rest (control-plane.json,
/// netd.json, site policies, TLS files…) is the administrator's and is kept
/// unless --purge-user-data.
pub const INSTALLER_CONFIG: &[&str] = &[
    "install.conf",
    "authd.json",
    "control-plane.json.example",
    "vm-shim.json",
    // --vfio-devices / --sriov (spec/27-gpu-vms.md §10).
    "vfio-devices.json",
];
/// The system user the control plane and UI run as, and its home (the
/// control plane's VM database, images and disks).
pub const SERVICE_USER: &str = "glidex";
pub const SERVICE_HOME: &str = crate::SERVICE_HOME;
/// The built web UI.
pub const UI_ASSET_ROOT: &str = "/usr/local/share/glidex";
/// Directories owned entirely by glidex.
/// (`/var/lib/glidex-ui` holds only the UI's self-signed certificate.)
pub const STATE_DIRS: &[&str] = &[
    "/var/lib/glidex",
    "/var/lib/glidex-ui",
    "/run/glidex",
    "/run/glidex-cp",
    "/run/glidex-authd",
    "/run/glidex-stord",
];
pub const SOURCE_PREFIX: &str = "/opt/glidex";
pub const DISTRO_OVS_PACKAGES: &[&str] = &["openvswitch-switch-dpdk", "openvswitch-switch"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    pub dry_run: bool,
    pub yes: bool,
    pub remove_ovs: bool,
    pub reset_dpdk: bool,
    pub remove_cloud_hypervisor: bool,
    pub remove_pylon: bool,
    pub purge_user_data: bool,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Self> {
        let mut o = Options::default();
        for a in args {
            match a.as_str() {
                "--dry-run" | "-n" => o.dry_run = true,
                "--yes" | "-y" => o.yes = true,
                "--remove-ovs" => o.remove_ovs = true,
                "--reset-dpdk" => o.reset_dpdk = true,
                "--remove-cloud-hypervisor" => o.remove_cloud_hypervisor = true,
                "--remove-pylon" => o.remove_pylon = true,
                "--purge-user-data" => o.purge_user_data = true,
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                other => bail!("unknown option '{}' (see --help)", other),
            }
        }
        Ok(o)
    }

    fn to_args(&self) -> Vec<&'static str> {
        let mut v = vec!["uninstall"];
        for (on, flag) in [
            (self.yes, "--yes"),
            (self.remove_ovs, "--remove-ovs"),
            (self.reset_dpdk, "--reset-dpdk"),
            (self.remove_cloud_hypervisor, "--remove-cloud-hypervisor"),
            (self.remove_pylon, "--remove-pylon"),
            (self.purge_user_data, "--purge-user-data"),
        ] {
            if on {
                v.push(flag);
            }
        }
        v
    }
}

fn print_help() {
    println!(
        "Usage: glidex-install uninstall [options]\n\n\
         Removes glidex's systemd units, binaries, configuration and state,\n\
         and tears down glidex host networking (restoring uplink NICs).\n\n\
         Options:\n\
         \x20 -n, --dry-run                show the plan, change nothing\n\
         \x20 -y, --yes                    don't ask for confirmation\n\
         \x20     --remove-ovs             also remove Open vSwitch (distro packages\n\
         \x20                              or the glidex source build in /opt/glidex)\n\
         \x20     --reset-dpdk             clear DPDK settings glidex put in OVS\n\
         \x20     --remove-cloud-hypervisor also delete the cloud-hypervisor binary\n\
         \x20     --remove-pylon           also delete the pylon and pylond binaries\n\
         \x20     --purge-user-data        also delete ~/.glidex and the glidex user's home,\n\
         \x20                              /var/lib/glidex-control-plane (VMs, credentials,\n\
         \x20                              firmware, images, disks), and the site\n\
         \x20                              configuration in /etc/glidex (control-plane.json,\n\
         \x20                              netd.json, policies/)"
    );
}

/// What the plan needs to know about the host (fakeable in tests).
pub trait HostView {
    fn exists(&self, path: &Path) -> bool;
    fn unit_known(&self, unit: &str) -> bool;
    fn group_exists(&self, name: &str) -> bool;
    fn user_exists(&self, name: &str) -> bool;
    fn has_net_admin(&self, bin: &Path) -> bool;
    fn package_installed(&self, name: &str) -> bool;
    fn read(&self, path: &Path) -> Option<String>;
    /// Names of the entries of a directory (empty if it can't be read).
    fn list(&self, dir: &Path) -> Vec<String>;
    /// Files matching `/tmp/cloud-hypervisor-*.cloudinit.img`.
    fn seed_images(&self) -> Vec<PathBuf>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// A command run as root.
    Run(Vec<String>),
    /// Tear down glidex networking from netd's state database.
    NetworkTeardown(PathBuf),
    /// Stop dnsmasq processes started by glidex-netd.
    StopGlidexDnsmasq,
    /// Drop netd's `inet glidex` and `inet glidex_meter` nftables tables
    /// if they are still there.
    DropNftTable,
    /// Remove a file or a directory tree.
    Remove(PathBuf),
    /// Replace a file's contents.
    Write(PathBuf, String),
    Note(String),
}

impl Step {
    pub fn describe(&self) -> String {
        match self {
            Step::Run(argv) => format!("run: {}", argv.join(" ")),
            Step::NetworkTeardown(db) => format!(
                "tear down glidex networking from {} (VM ports, uplinks → NICs restored, NAT, bridges)",
                db.display()
            ),
            Step::StopGlidexDnsmasq => "stop dnsmasq processes started by glidex-netd".into(),
            Step::DropNftTable => format!(
                "drop nftables tables inet {} and inet {} if present",
                glidex_ovs::nat::NFT_TABLE,
                glidex_ovs::nat_meter::METER_TABLE
            ),
            Step::Remove(p) => format!("remove: {}", p.display()),
            Step::Write(p, _) => format!("rewrite: {}", p.display()),
            Step::Note(n) => format!("note: {}", n),
        }
    }
}

fn run(argv: &[&str]) -> Step {
    Step::Run(argv.iter().map(|s| s.to_string()).collect())
}

/// Where the installer may have put binaries for `user_home`.
fn bin_dirs(user_home: &Path) -> Vec<PathBuf> {
    vec![PathBuf::from(SYSTEM_BIN_DIR), user_home.join(".local/bin")]
}

/// Build the uninstall plan. Pure: all host facts come from `host`.
pub fn plan(host: &dyn HostView, opts: &Options, user_home: &Path) -> Vec<Step> {
    let mut steps = Vec::new();

    // 1. Services: every VM first (they outlive the control plane; each
    // stop presses the guest's power button and waits its grace), then the
    // control plane, then netd.
    if host.exists(&Path::new(UNIT_DIR).join("glidex-vm@.service")) {
        steps.push(run(&["systemctl", "stop", "glidex-vm@*.service"]));
    }
    let units: Vec<&str> = UNITS
        .iter()
        .copied()
        .filter(|u| host.unit_known(u))
        .collect();
    if !units.is_empty() {
        let mut argv = vec!["systemctl", "disable", "--now"];
        argv.extend(&units);
        steps.push(run(&argv));
    }

    // 2. Host networking, with netd's own teardown logic.
    if host.exists(Path::new(NETD_DB)) {
        steps.push(Step::NetworkTeardown(PathBuf::from(NETD_DB)));
    }
    steps.push(Step::StopGlidexDnsmasq);
    if host.exists(Path::new("/usr/sbin/nft")) {
        // The teardown normally removes it; this catches tables netd's
        // state doesn't know about (missing or damaged netd.db).
        steps.push(Step::DropNftTable);
    }

    // 3. Capabilities / binaries.
    for dir in bin_dirs(user_home) {
        let ch = dir.join("cloud-hypervisor");
        if host.exists(&ch) {
            if opts.remove_cloud_hypervisor {
                steps.push(Step::Remove(ch));
            } else if host.has_net_admin(&ch) {
                steps.push(run(&["setcap", "-r", &ch.to_string_lossy()]));
            }
        }
        let pylon = dir.join("pylon");
        if host.exists(&pylon) {
            if opts.remove_pylon {
                steps.push(Step::Remove(pylon));
            } else if host.has_net_admin(&pylon) {
                steps.push(run(&["setcap", "-r", &pylon.to_string_lossy()]));
            }
        }
        let pylond = dir.join("pylond");
        if host.exists(&pylond) && opts.remove_pylon {
            steps.push(Step::Remove(pylond));
        }
        for b in BINARIES {
            let p = dir.join(b);
            if host.exists(&p) {
                steps.push(Step::Remove(p));
            }
        }
    }

    // 4. Unit files, and the polkit rule for the VM units.
    let mut removed_units = false;
    for u in UNITS.iter().chain(VM_UNIT_FILES) {
        let p = Path::new(UNIT_DIR).join(u);
        if host.exists(&p) {
            steps.push(Step::Remove(p));
            removed_units = true;
        }
    }

    // Drop-ins of the Tailscale certificate (spec/21-tailscale-tls.md §4.6):
    // the UI's, and tailscaled's grant while it is ours (marked); a grant
    // set by hand stays. tailscaled restarts without it below.
    let mut restart_tailscaled = false;
    for (file, is_tailscaled) in [
        (crate::tailscale::UI_DROPIN, false),
        (crate::tailscale::TAILSCALED_DROPIN, true),
    ] {
        let path = Path::new(file);
        let Some(text) = host.read(path) else {
            continue;
        };
        if !text.contains(crate::PAM_MARKER) {
            continue;
        }
        let dir = path.parent().expect("a drop-in has a directory");
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        // The directory too when nothing else is in it.
        if host.list(dir) == [name] {
            steps.push(Step::Remove(dir.to_path_buf()));
        } else {
            steps.push(Step::Remove(path.to_path_buf()));
        }
        removed_units = true;
        restart_tailscaled |= is_tailscaled;
    }

    // 5. OVS (optional).
    if opts.reset_dpdk && !opts.remove_ovs && host.exists(Path::new("/usr/bin/ovs-vsctl")) {
        steps.push(run(&[
            "ovs-vsctl",
            "--if-exists",
            "remove",
            "Open_vSwitch",
            ".",
            "other_config",
            "dpdk-init",
            "dpdk-socket-mem",
            "pmd-cpu-mask",
            "dpdk-lcore-mask",
            "pmd-auto-lb",
            "userspace-tso-enable",
        ]));
        steps.push(Step::Note(
            "restart Open vSwitch for the DPDK change to take effect (e.g. systemctl restart openvswitch-switch)".into(),
        ));
    }
    if opts.remove_ovs {
        let src_units: Vec<&str> = OVS_SOURCE_UNITS
            .iter()
            .copied()
            .filter(|u| host.unit_known(u))
            .collect();
        if !src_units.is_empty() {
            let mut argv = vec!["systemctl", "disable", "--now"];
            argv.extend(&src_units);
            steps.push(run(&argv));
        }
        for u in OVS_SOURCE_UNITS {
            let p = Path::new(UNIT_DIR).join(u);
            if host.exists(&p) {
                steps.push(Step::Remove(p));
                removed_units = true;
            }
        }
        if host.exists(Path::new(SOURCE_PREFIX)) {
            steps.push(Step::Remove(PathBuf::from(SOURCE_PREFIX)));
        }
        let pkgs: Vec<&str> = DISTRO_OVS_PACKAGES
            .iter()
            .copied()
            .filter(|p| host.package_installed(p))
            .collect();
        if !pkgs.is_empty() {
            let mut argv = vec!["apt-get", "remove", "-y"];
            argv.extend(&pkgs);
            steps.push(run(&argv));
        }
    }
    if host.exists(Path::new(crate::POLKIT_RULE)) {
        steps.push(Step::Remove(PathBuf::from(crate::POLKIT_RULE)));
    }
    for names in [
        glidex_ovs::srcroute::RT_PROTOS_FILE,
        glidex_ovs::roce::RT_ADDRPROTOS_FILE,
    ] {
        if host.exists(Path::new(names)) {
            steps.push(Step::Remove(PathBuf::from(names)));
        }
    }
    if removed_units {
        steps.push(run(&["systemctl", "daemon-reload"]));
    }
    if restart_tailscaled {
        steps.push(run(&["systemctl", "try-restart", "tailscaled.service"]));
    }

    // 6. State, configuration, runtime files.
    config_dir(host, opts, &mut steps);
    if let Some(text) = host.read(Path::new(crate::PAM_FILE)) {
        if text.contains(crate::PAM_MARKER) {
            steps.push(Step::Remove(PathBuf::from(crate::PAM_FILE)));
        } else {
            steps.push(Step::Note(format!(
                "keeping {} (edited locally: no \"{}\" line)",
                crate::PAM_FILE,
                crate::PAM_MARKER
            )));
        }
    }
    for d in STATE_DIRS.iter().chain([&UI_ASSET_ROOT]) {
        if host.exists(Path::new(d)) {
            steps.push(Step::Remove(PathBuf::from(d)));
        }
    }
    for img in host.seed_images() {
        steps.push(Step::Remove(img));
    }
    // Users first: groupdel refuses a user's primary group. (userdel may
    // already remove a same-named group; groupdel then just warns.)
    for user in [SERVICE_USER, UI_USER, METAD_USER, crate::CHECK_USER] {
        if host.user_exists(user) {
            steps.push(run(&["userdel", user]));
        }
    }
    for group in [GROUP, UI_USER, METAD_USER, crate::CHECK_USER]
        .iter()
        .chain(PEOPLE_GROUPS)
    {
        if host.group_exists(group) {
            steps.push(run(&["groupdel", group]));
        }
    }
    host_settings(host, opts, &mut steps);

    // 7. User data (optional): the services' and the user's own.
    for data in [PathBuf::from(SERVICE_HOME), user_home.join(".glidex")] {
        if host.exists(&data) {
            if opts.purge_user_data {
                steps.push(Step::Remove(data));
            } else {
                steps.push(Step::Note(format!(
                    "keeping {} (VM database, credentials, firmware, images and disks); use --purge-user-data to remove it",
                    data.display()
                )));
            }
        }
    }
    steps
}

/// `/etc/glidex`: removed whole when it holds only what the installer put
/// there (or with --purge-user-data); otherwise just the installer's files,
/// keeping the administrator's configuration and site policies.
fn config_dir(host: &dyn HostView, opts: &Options, steps: &mut Vec<Step>) {
    let dir = Path::new(CONFIG_DIR);
    if !host.exists(dir) {
        return;
    }
    let policies_empty = host.list(Path::new(crate::POLICY_DIR)).is_empty();
    let mut theirs: Vec<String> = host
        .list(dir)
        .into_iter()
        .filter(|e| !INSTALLER_CONFIG.contains(&e.as_str()) && !(e == "policies" && policies_empty))
        .collect();
    theirs.sort();
    if opts.purge_user_data || theirs.is_empty() {
        steps.push(Step::Remove(dir.to_path_buf()));
        return;
    }
    for f in INSTALLER_CONFIG {
        let p = dir.join(f);
        if host.exists(&p) {
            steps.push(Step::Remove(p));
        }
    }
    steps.push(Step::Note(format!(
        "keeping {} ({}: site configuration); use --purge-user-data to remove it",
        CONFIG_DIR,
        theirs.join(", ")
    )));
}

/// Put back the kernel settings the installer changed. Hugepages and
/// vfio-pci stay while OVS keeps its DPDK configuration, which fails to
/// start without them.
fn host_settings(host: &dyn HostView, opts: &Options, steps: &mut Vec<Step>) {
    let keep_dpdk = !(opts.remove_ovs || opts.reset_dpdk);
    if let Some(text) = host.read(Path::new(sysconfig::SYSCTL_DROPIN)) {
        let settings = sysconfig::parse(&text);
        let (restore, keep) = sysconfig::split_for_uninstall(&settings, keep_dpdk);
        for s in &restore {
            match &s.previous {
                Some(prev) if *prev != s.value => {
                    steps.push(run(&["sysctl", "-w", &format!("{}={}", s.key, prev)]));
                }
                Some(_) => {}
                None => steps.push(Step::Note(format!(
                    "{} = {} left as is (previous value unknown)",
                    s.key, s.value
                ))),
            }
        }
        if keep.is_empty() {
            steps.push(Step::Remove(PathBuf::from(sysconfig::SYSCTL_DROPIN)));
        } else {
            steps.push(Step::Write(
                PathBuf::from(sysconfig::SYSCTL_DROPIN),
                sysconfig::render(&keep),
            ));
            steps.push(Step::Note(format!(
                "keeping {} in {} for OVS-DPDK; use --reset-dpdk or --remove-ovs to release it",
                sysconfig::NR_HUGEPAGES,
                sysconfig::SYSCTL_DROPIN
            )));
        }
    }
    for f in [
        crate::VFIO_MODULES,
        glidex_ovs::boot_devices::CLAIM_MODPROBE_FILE,
        glidex_ovs::boot_devices::CLAIM_UDEV_FILE,
    ] {
        if host.exists(Path::new(f)) {
            steps.push(Step::Remove(PathBuf::from(f)));
        }
    }
    if !keep_dpdk && host.exists(Path::new(sysconfig::MODULES_DROPIN)) {
        steps.push(Step::Remove(PathBuf::from(sysconfig::MODULES_DROPIN)));
    }
    let grub = Path::new(glidex_ovs::vm_hugepages::GRUB_DROPIN);
    if host.exists(grub) {
        steps.push(Step::Remove(grub.to_path_buf()));
        steps.push(run(&["update-grub"]));
        steps.push(Step::Note(
            "the 1G hugepages reserved for VMs are given back at the next reboot".into(),
        ));
    }
}

// ---- real host ---------------------------------------------------------------

struct RealHost;

impl HostView for RealHost {
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
    fn unit_known(&self, unit: &str) -> bool {
        Path::new(UNIT_DIR).join(unit).exists()
            || Command::new("systemctl")
                .args(["is-active", "--quiet", unit])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
    }
    fn group_exists(&self, name: &str) -> bool {
        Command::new("getent")
            .args(["group", name])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    fn user_exists(&self, name: &str) -> bool {
        Command::new("getent")
            .args(["passwd", name])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    fn has_net_admin(&self, bin: &Path) -> bool {
        Command::new("getcap")
            .arg(bin)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("cap_net_admin"))
            .unwrap_or(false)
    }
    fn package_installed(&self, name: &str) -> bool {
        Command::new("dpkg-query")
            .args(["-W", "-f=${Status}", name])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("install ok installed"))
            .unwrap_or(false)
    }
    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    fn list(&self, dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
    fn seed_images(&self) -> Vec<PathBuf> {
        std::fs::read_dir("/tmp")
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| {
                        p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                            n.starts_with("cloud-hypervisor-") && n.ends_with(".cloudinit.img")
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Tear down everything glidex-netd created, using its own code on its own
/// state database (netd must be stopped: the database is single-process).
fn network_teardown(db: &Path) -> Result<Vec<String>> {
    use glidex_netd::auth::Peer;
    use glidex_netd::proto::{BridgeRecord, NatInfo, Op, UplinkResult, VmPortRecord};
    use glidex_netd::server::{Config, Netd};
    use glidex_netd::supervisor::FakeSupervisor;
    use std::sync::Arc;

    let netd = Netd::new(
        Arc::new(glidex_ovs::SystemExec::new()),
        Arc::new(FakeSupervisor::default()),
        Config {
            state_path: db.to_path_buf(),
            ..Config::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("{} (is glidex-netd still running?)", e))?;
    let root = Peer {
        uid: 0,
        gid: 0,
        pid: std::process::id() as i32,
    };
    let call = |op: Op| {
        netd.handle(op, &root)
            .map_err(|e| anyhow::anyhow!(e.to_string()))
    };
    let mut done = Vec::new();
    let mut failed = Vec::new();

    let ports: Vec<VmPortRecord> = serde_json::from_value(call(Op::ListVmPorts)?)?;
    for p in ports {
        match call(Op::ReleaseVm {
            vm_id: p.spec.vm_id.clone(),
        }) {
            Ok(_) => done.push(format!("VM port {}", p.port)),
            Err(e) => failed.push(format!("VM port {}: {}", p.port, e)),
        }
    }
    let uplinks: Vec<UplinkResult> = serde_json::from_value(call(Op::ListUplinks)?)?;
    for u in uplinks {
        let spec = &u.record.spec;
        match call(Op::DeleteUplink {
            bridge: spec.bridge.clone(),
            name: spec.name.clone(),
        }) {
            Ok(_) => done.push(format!("uplink {} (NIC restored)", spec.name)),
            Err(e) => failed.push(format!("uplink {}: {}", spec.name, e)),
        }
    }
    let nats: Vec<NatInfo> = serde_json::from_value(call(Op::ListNat)?)?;
    for n in nats {
        match call(Op::DeleteNat {
            bridge: n.state.bridge.clone(),
        }) {
            Ok(_) => done.push(format!("NAT on {}", n.state.bridge)),
            Err(e) => failed.push(format!("NAT {}: {}", n.state.bridge, e)),
        }
    }
    let bridges: Vec<BridgeRecord> = serde_json::from_value(call(Op::ListBridges)?)?;
    for b in bridges {
        match call(Op::DeleteBridge {
            name: b.spec.name.clone(),
        }) {
            Ok(_) => done.push(format!("bridge {}", b.spec.name)),
            Err(e) => failed.push(format!("bridge {}: {}", b.spec.name, e)),
        }
    }
    if !failed.is_empty() {
        bail!("network teardown incomplete:\n  {}", failed.join("\n  "));
    }
    Ok(done)
}

/// dnsmasq started by netd runs with --conf-file=/run/glidex/dnsmasq/*.conf.
fn stop_glidex_dnsmasq() -> usize {
    let mut stopped = 0;
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return 0;
    };
    for p in procs.filter_map(|e| e.ok()) {
        let Ok(pid) = p.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(p.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<String> = cmdline
            .split(|b| *b == 0)
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let is_dnsmasq = args
            .first()
            .is_some_and(|a| a.rsplit('/').next() == Some("dnsmasq"));
        if is_dnsmasq
            && args
                .iter()
                .any(|a| a.starts_with("--conf-file=/run/glidex/dnsmasq/"))
            && unsafe { libc::kill(pid, libc::SIGTERM) } == 0
        {
            stopped += 1;
        }
    }
    stopped
}

fn execute(step: &Step) -> Result<()> {
    match step {
        Step::Run(argv) => {
            let status = Command::new(&argv[0])
                .args(&argv[1..])
                .status()
                .with_context(|| argv[0].clone())?;
            // Best effort: keep going so the rest of the cleanup happens.
            if !status.success() {
                println!(
                    "  {} {} exited with {}",
                    "warning:".yellow(),
                    argv.join(" "),
                    status
                );
            }
        }
        Step::NetworkTeardown(db) => {
            for d in network_teardown(db)? {
                println!("  removed {}", d);
            }
        }
        Step::DropNftTable => {
            // netd's script for "no NAT networks": create-then-delete, so
            // it succeeds whether or not the table exists.
            let mut child = Command::new("nft")
                .args(["-f", "-"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .context("nft")?;
            use std::io::Write as _;
            // The metering table goes too: the only place it is deleted
            // (spec/13-metering.md D14).
            let script =
                glidex_ovs::nat::nft_script(&[], &[], &[]) + &glidex_ovs::nat_meter::drop_script();
            child
                .stdin
                .take()
                .expect("piped stdin")
                .write_all(script.as_bytes())?;
            let status = child.wait()?;
            if !status.success() {
                bail!("nft -f - exited with {}", status);
            }
        }
        Step::StopGlidexDnsmasq => {
            let n = stop_glidex_dnsmasq();
            if n > 0 {
                println!("  stopped {} dnsmasq process(es)", n);
            }
        }
        Step::Remove(p) => {
            let r = if p.is_dir() {
                std::fs::remove_dir_all(p)
            } else {
                std::fs::remove_file(p)
            };
            match r {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| p.display().to_string()),
            }
        }
        Step::Write(p, contents) => {
            std::fs::write(p, contents).with_context(|| p.display().to_string())?
        }
        Step::Note(_) => {}
    }
    Ok(())
}

fn invoking_user_home() -> PathBuf {
    let user = std::env::var("SUDO_USER").ok().filter(|u| u != "root");
    if let Some(u) = user
        && let Ok(out) = Command::new("getent").args(["passwd", &u]).output()
        && let Some(home) = String::from_utf8_lossy(&out.stdout)
            .trim()
            .split(':')
            .nth(5)
    {
        return PathBuf::from(home);
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/root"))
}

pub fn main(args: &[String]) -> Result<()> {
    let opts = Options::parse(args)?;
    let is_root = unsafe { libc::geteuid() } == 0;
    if !is_root && !opts.dry_run {
        // Re-run as root; sudo keeps SUDO_USER so ~ still means the user's home.
        let exe = std::env::current_exe()?;
        let status = Command::new("sudo")
            .arg(exe)
            .args(opts.to_args())
            .status()?;
        std::process::exit(status.code().unwrap_or(1));
    }

    let home = invoking_user_home();
    let steps = plan(&RealHost, &opts, &home);
    println!("{}", "glidex uninstall plan:".cyan().bold());
    if steps.iter().all(|s| {
        matches!(
            s,
            Step::Note(_) | Step::StopGlidexDnsmasq | Step::DropNftTable
        )
    }) {
        println!("  nothing glidex-owned found");
    }
    for s in &steps {
        println!("  - {}", s.describe());
    }
    if opts.dry_run {
        println!("{}", "dry run: nothing changed".yellow());
        return Ok(());
    }
    if !opts.yes && !crate::confirm_yn("Proceed?", false)? {
        println!("Cancelled");
        return Ok(());
    }
    let mut errors = 0;
    for s in &steps {
        if let Step::Note(n) = s {
            println!("{} {}", "Note:".yellow(), n);
            continue;
        }
        println!("{} {}", "→".cyan(), s.describe());
        if let Err(e) = execute(s) {
            errors += 1;
            println!("  {} {:#}", "error:".red(), e);
            if matches!(s, Step::NetworkTeardown(_)) {
                // Don't delete netd's state while it still describes live
                // host changes (e.g. a migrated IP): it's needed to undo them.
                bail!("stopping before removing state: fix the error above and re-run");
            }
        }
    }
    if errors == 0 {
        println!("{}", "glidex uninstalled".green().bold());
    } else {
        println!(
            "{} {} step(s) failed",
            "Finished with errors:".yellow(),
            errors
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    #[derive(Default)]
    struct FakeHost {
        paths: HashSet<PathBuf>,
        units: HashSet<String>,
        groups: HashSet<String>,
        users: HashSet<String>,
        caps: HashSet<PathBuf>,
        packages: HashSet<String>,
        seeds: Vec<PathBuf>,
        files: HashMap<PathBuf, String>,
        dirs: HashMap<PathBuf, Vec<String>>,
    }

    impl HostView for FakeHost {
        fn exists(&self, p: &Path) -> bool {
            self.paths.contains(p)
        }
        fn unit_known(&self, u: &str) -> bool {
            self.units.contains(u)
        }
        fn group_exists(&self, g: &str) -> bool {
            self.groups.contains(g)
        }
        fn user_exists(&self, u: &str) -> bool {
            self.users.contains(u)
        }
        fn has_net_admin(&self, b: &Path) -> bool {
            self.caps.contains(b)
        }
        fn package_installed(&self, n: &str) -> bool {
            self.packages.contains(n)
        }
        fn read(&self, p: &Path) -> Option<String> {
            self.files.get(p).cloned()
        }
        fn list(&self, d: &Path) -> Vec<String> {
            self.dirs.get(d).cloned().unwrap_or_default()
        }
        fn seed_images(&self) -> Vec<PathBuf> {
            self.seeds.clone()
        }
    }

    fn full_install() -> FakeHost {
        let mut h = FakeHost::default();
        for p in [
            "/etc/systemd/system/glidex-control-plane.service",
            "/etc/systemd/system/glidex-netd.service",
            "/etc/systemd/system/glidex-ui.service",
            "/usr/local/bin/glidex-netd",
            "/usr/local/bin/glidex-ui",
            "/usr/local/share/glidex",
            "/var/lib/glidex-control-plane",
            "/usr/local/bin/cloud-hypervisor",
            "/home/alice/.local/bin/glidex-control-plane",
            "/home/alice/.local/bin/gxctl",
            "/var/lib/glidex/netd.db",
            "/var/lib/glidex",
            "/run/glidex",
            "/usr/sbin/nft",
            "/usr/bin/ovs-vsctl",
            "/home/alice/.glidex",
            "/etc/systemd/system/glidex-authd.socket",
            "/etc/systemd/system/glidex-authd.service",
            "/usr/local/bin/glidex-authd",
            "/run/glidex-cp",
            "/etc/glidex",
            "/etc/glidex/install.conf",
            "/etc/glidex/authd.json",
            "/etc/glidex/control-plane.json.example",
            "/etc/glidex/policies",
            "/etc/pam.d/glidex",
        ] {
            h.paths.insert(PathBuf::from(p));
        }
        h.units.extend(
            [
                "glidex-ui.service",
                "glidex-control-plane.service",
                "glidex-authd.socket",
                "glidex-netd.service",
            ]
            .map(String::from),
        );
        h.groups
            .extend(["glidex", "glidex-ui", "glidex-users", "glidex-admin"].map(String::from));
        h.users.extend(["glidex", "glidex-ui"].map(String::from));
        h.files.insert(
            PathBuf::from(crate::PAM_FILE),
            std::fs::read_to_string(crate::workspace_root().join("packaging/glidex.pam")).unwrap(),
        );
        h.dirs.insert(
            PathBuf::from("/etc/glidex"),
            [
                "authd.json",
                "control-plane.json.example",
                "install.conf",
                "policies",
            ]
            .map(String::from)
            .to_vec(),
        );
        h.caps
            .insert(PathBuf::from("/usr/local/bin/cloud-hypervisor"));
        h.packages.insert("openvswitch-switch".into());
        h.seeds
            .push(PathBuf::from("/tmp/cloud-hypervisor-abc.cloudinit.img"));
        h
    }

    fn lines(steps: &[Step]) -> Vec<String> {
        steps.iter().map(Step::describe).collect()
    }

    #[test]
    fn default_plan_order_and_contents() {
        let steps = plan(
            &full_install(),
            &Options::default(),
            Path::new("/home/alice"),
        );
        let l = lines(&steps);
        let pos = |needle: &str| {
            l.iter()
                .position(|s| s.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle}: {l:#?}"))
        };
        // Services stop before networking is torn down, which happens before
        // netd's state (which describes it) is deleted.
        assert!(
            pos(
                "systemctl disable --now glidex-ui.service glidex-control-plane.service glidex-authd.socket glidex-netd.service"
            ) < pos("tear down glidex networking")
        );
        assert!(pos("userdel glidex") < pos("groupdel glidex"));
        assert!(pos("userdel glidex-ui") < pos("groupdel glidex-ui"));
        assert!(pos("tear down glidex networking") < pos("remove: /var/lib/glidex"));
        // The nft fallback runs after the teardown, as an idempotent script.
        assert!(
            pos("tear down glidex networking")
                < pos("drop nftables tables inet glidex and inet glidex_meter if present")
        );
        assert!(!l.iter().any(|s| s.contains("nft delete table")), "{l:#?}");
        for needle in [
            "setcap -r /usr/local/bin/cloud-hypervisor",
            "remove: /usr/local/bin/glidex-netd",
            "remove: /home/alice/.local/bin/glidex-control-plane",
            "remove: /home/alice/.local/bin/gxctl",
            "remove: /etc/systemd/system/glidex-netd.service",
            "systemctl daemon-reload",
            "remove: /run/glidex",
            "remove: /tmp/cloud-hypervisor-abc.cloudinit.img",
            "groupdel glidex",
            "remove: /etc/systemd/system/glidex-ui.service",
            "remove: /usr/local/bin/glidex-ui",
            "remove: /usr/local/share/glidex",
            "keeping /var/lib/glidex-control-plane",
            "keeping /home/alice/.glidex",
            "remove: /etc/systemd/system/glidex-authd.socket",
            "remove: /etc/systemd/system/glidex-authd.service",
            "remove: /usr/local/bin/glidex-authd",
            "remove: /etc/pam.d/glidex",
            "remove: /run/glidex-cp",
            "groupdel glidex-users",
            "groupdel glidex-admin",
        ] {
            pos(needle);
        }
        // Only installer files in /etc/glidex (policies/ empty): all of it goes.
        assert!(l.iter().any(|s| s == "remove: /etc/glidex"), "{l:#?}");
        // Not without the flags.
        for absent in [
            "apt-get remove",
            "remove: /usr/local/bin/cloud-hypervisor",
            "remove: /home/alice/.glidex",
            "remove: /var/lib/glidex-control-plane",
            "dpdk-init",
        ] {
            assert!(!l.iter().any(|s| s.contains(absent)), "unexpected {absent}");
        }
    }

    /// The Tailscale certificate's drop-ins (spec/21-tailscale-tls.md §4.6):
    /// ours go (their directory too when they were alone), tailscaled
    /// restarts after the reload; a grant set by hand and an administrator's
    /// own drop-ins stay.
    #[test]
    fn tailscale_dropins() {
        use crate::tailscale::{TAILSCALED_DROPIN, UI_DROPIN, tailscaled_dropin, ui_dropin};
        let ui_dir = Path::new(UI_DROPIN).parent().unwrap().to_path_buf();
        let ts_dir = Path::new(TAILSCALED_DROPIN).parent().unwrap().to_path_buf();
        let name = |p: &str| {
            Path::new(p)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };

        let mut h = full_install();
        h.files.insert(UI_DROPIN.into(), ui_dropin());
        h.files
            .insert(TAILSCALED_DROPIN.into(), tailscaled_dropin());
        h.dirs.insert(ui_dir.clone(), vec![name(UI_DROPIN)]);
        h.dirs.insert(ts_dir.clone(), vec![name(TAILSCALED_DROPIN)]);
        let l = lines(&plan(&h, &Options::default(), Path::new("/home/alice")));
        let pos = |needle: &str| {
            l.iter()
                .position(|s| s == needle)
                .unwrap_or_else(|| panic!("missing {needle}: {l:#?}"))
        };
        pos(&format!("remove: {}", ui_dir.display()));
        let ts_removed = pos(&format!("remove: {}", ts_dir.display()));
        let reload = pos("run: systemctl daemon-reload");
        let restart = pos("run: systemctl try-restart tailscaled.service");
        assert!(ts_removed < reload && reload < restart, "{l:#?}");

        // Set by hand (no marker): kept, no restart. The UI's directory
        // holds an administrator's drop-in too: only ours goes.
        h.files.insert(
            TAILSCALED_DROPIN.into(),
            "[Service]\nEnvironment=TS_PERMIT_CERT_UID=glidex-ui\n".into(),
        );
        h.dirs
            .insert(ui_dir.clone(), vec!["10-tls.conf".into(), name(UI_DROPIN)]);
        let l = lines(&plan(&h, &Options::default(), Path::new("/home/alice")));
        assert!(l.contains(&format!("remove: {UI_DROPIN}")), "{l:#?}");
        for absent in [
            format!("remove: {}", ui_dir.display()),
            format!("remove: {}", ts_dir.display()),
            format!("remove: {TAILSCALED_DROPIN}"),
            "run: systemctl try-restart tailscaled.service".into(),
        ] {
            assert!(!l.contains(&absent), "unexpected {absent}: {l:#?}");
        }

        // Without them: nothing about tailscaled.
        let l = lines(&plan(
            &full_install(),
            &Options::default(),
            Path::new("/home/alice"),
        ));
        assert!(!l.iter().any(|s| s.contains("tailscale")), "{l:#?}");
    }

    #[test]
    fn optional_removals() {
        let mut host = full_install();
        host.paths.insert(PathBuf::from("/opt/glidex"));
        host.paths.insert(PathBuf::from(
            "/etc/systemd/system/glidex-ovs-vswitchd.service",
        ));
        host.units.insert("glidex-ovs-vswitchd.service".into());
        let opts = Options {
            remove_ovs: true,
            remove_cloud_hypervisor: true,
            purge_user_data: true,
            ..Options::default()
        };
        let l = lines(&plan(&host, &opts, Path::new("/home/alice")));
        for needle in [
            "systemctl disable --now glidex-ovs-vswitchd.service",
            "remove: /etc/systemd/system/glidex-ovs-vswitchd.service",
            "remove: /opt/glidex",
            "apt-get remove -y openvswitch-switch",
            "remove: /usr/local/bin/cloud-hypervisor",
            "remove: /home/alice/.glidex",
            "remove: /var/lib/glidex-control-plane",
        ] {
            assert!(
                l.iter().any(|s| s.contains(needle)),
                "missing {needle}: {l:#?}"
            );
        }
        assert!(
            !l.iter().any(|s| s.contains("setcap -r")),
            "binary removed instead"
        );
    }

    #[test]
    fn pylon_removal_and_setcap_reset() {
        let mut host = full_install();
        host.paths.insert(PathBuf::from("/usr/local/bin/pylon"));
        host.paths.insert(PathBuf::from("/usr/local/bin/pylond"));
        host.paths
            .insert(PathBuf::from("/etc/systemd/system/glidex-pylond.service"));
        host.units.insert("glidex-pylond.service".into());
        host.caps.insert(PathBuf::from("/usr/local/bin/pylon"));

        // Default uninstall: drops capabilities, disables unit, keeps binaries
        let l_default = lines(&plan(&host, &Options::default(), Path::new("/home/alice")));
        assert!(
            l_default
                .iter()
                .any(|s| s.contains("systemctl disable --now")
                    && s.contains("glidex-pylond.service"))
        );
        assert!(
            l_default
                .iter()
                .any(|s| s == "run: setcap -r /usr/local/bin/pylon")
        );
        assert!(
            !l_default
                .iter()
                .any(|s| s == "remove: /usr/local/bin/pylon")
        );

        // --remove-pylon: removes binaries
        let opts = Options {
            remove_pylon: true,
            ..Options::default()
        };
        let l_remove = lines(&plan(&host, &opts, Path::new("/home/alice")));
        assert!(l_remove.iter().any(|s| s == "remove: /usr/local/bin/pylon"));
        assert!(
            l_remove
                .iter()
                .any(|s| s == "remove: /usr/local/bin/pylond")
        );
        assert!(
            l_remove
                .iter()
                .any(|s| s == "remove: /etc/systemd/system/glidex-pylond.service")
        );
    }

    #[test]
    fn reset_dpdk_only_when_keeping_ovs() {
        let opts = Options {
            reset_dpdk: true,
            ..Options::default()
        };
        let l = lines(&plan(&full_install(), &opts, Path::new("/home/alice")));
        assert!(l.iter().any(|s| s.contains("remove Open_vSwitch . other_config dpdk-init dpdk-socket-mem pmd-cpu-mask dpdk-lcore-mask pmd-auto-lb userspace-tso-enable")));
    }

    #[test]
    fn clean_host_has_nothing_to_do() {
        let l = lines(&plan(
            &FakeHost::default(),
            &Options::default(),
            Path::new("/home/alice"),
        ));
        assert_eq!(l, vec!["stop dnsmasq processes started by glidex-netd"]);
    }

    fn with_sysctls(mut h: FakeHost) -> FakeHost {
        let text = sysconfig::render(&[
            sysconfig::Setting {
                key: "net.ipv4.ip_forward".into(),
                value: "1".into(),
                previous: Some("0".into()),
            },
            sysconfig::Setting {
                key: "vm.nr_hugepages".into(),
                value: "2048".into(),
                previous: Some("0".into()),
            },
        ]);
        h.files
            .insert(PathBuf::from(sysconfig::SYSCTL_DROPIN), text);
        h.paths.insert(PathBuf::from(sysconfig::MODULES_DROPIN));
        h
    }

    #[test]
    fn sysctls_restored_but_hugepages_kept_for_ovs_dpdk() {
        let steps = plan(
            &with_sysctls(full_install()),
            &Options::default(),
            Path::new("/home/alice"),
        );
        let l = lines(&steps);
        assert!(
            l.contains(&"run: sysctl -w net.ipv4.ip_forward=0".to_string()),
            "{l:#?}"
        );
        assert!(!l.iter().any(|s| s.contains("vm.nr_hugepages=0")), "{l:#?}");
        let Some(Step::Write(_, kept)) = steps.iter().find(|s| matches!(s, Step::Write(..))) else {
            panic!("{l:#?}")
        };
        let kept = sysconfig::parse(kept);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].key, "vm.nr_hugepages");
        assert!(
            !l.iter().any(|s| s.contains("modules-load.d")),
            "vfio-pci kept with DPDK"
        );
    }

    #[test]
    fn sysctls_fully_restored_with_reset_dpdk() {
        let opts = Options {
            reset_dpdk: true,
            ..Options::default()
        };
        let l = lines(&plan(
            &with_sysctls(full_install()),
            &opts,
            Path::new("/home/alice"),
        ));
        for needle in [
            "run: sysctl -w net.ipv4.ip_forward=0",
            "run: sysctl -w vm.nr_hugepages=0",
            "remove: /etc/sysctl.d/90-glidex.conf",
            "remove: /etc/modules-load.d/glidex.conf",
        ] {
            assert!(l.iter().any(|s| s == needle), "missing {needle}: {l:#?}");
        }
    }

    #[test]
    fn the_boot_claim_goes_with_the_boot_devices() {
        let mut host = full_install();
        for f in [
            crate::VFIO_MODULES,
            "/etc/modprobe.d/glidex-vfio.conf",
            "/etc/udev/rules.d/70-glidex-vfio-claim.rules",
        ] {
            host.paths.insert(PathBuf::from(f));
        }
        let l = lines(&plan(&host, &Options::default(), Path::new("/home/alice")));
        for needle in [
            "remove: /etc/modules-load.d/glidex-vfio.conf",
            "remove: /etc/modprobe.d/glidex-vfio.conf",
            "remove: /etc/udev/rules.d/70-glidex-vfio-claim.rules",
        ] {
            assert!(l.iter().any(|s| s == needle), "missing {needle}: {l:#?}");
        }
    }

    #[test]
    fn the_vm_hugepages_reservation_goes_from_grub() {
        let mut host = full_install();
        let before = lines(&plan(&host, &Options::default(), Path::new("/home/alice")));
        assert!(!before.iter().any(|s| s.contains("grub")), "{before:#?}");
        host.paths
            .insert(PathBuf::from(glidex_ovs::vm_hugepages::GRUB_DROPIN));
        let l = lines(&plan(&host, &Options::default(), Path::new("/home/alice")));
        let removed = l
            .iter()
            .position(|s| s == "remove: /etc/default/grub.d/glidex-hugepages.cfg")
            .unwrap_or_else(|| panic!("{l:#?}"));
        assert_eq!(l[removed + 1], "run: update-grub");
    }

    #[test]
    fn site_configuration_and_local_pam_are_kept() {
        let mut host = full_install();
        host.dirs
            .get_mut(Path::new("/etc/glidex"))
            .unwrap()
            .extend(["control-plane.json".to_string(), "netd.json".to_string()]);
        host.dirs.insert(
            PathBuf::from("/etc/glidex/policies"),
            vec!["site.cedar".into()],
        );
        host.files.insert(
            PathBuf::from(crate::PAM_FILE),
            "auth required pam_sss.so\n".into(),
        );
        let l = lines(&plan(&host, &Options::default(), Path::new("/home/alice")));
        for needle in [
            "remove: /etc/glidex/install.conf",
            "remove: /etc/glidex/authd.json",
            "remove: /etc/glidex/control-plane.json.example",
            "note: keeping /etc/glidex (control-plane.json, netd.json, policies: site configuration)",
            "note: keeping /etc/pam.d/glidex (edited locally",
        ] {
            assert!(
                l.iter().any(|s| s.starts_with(needle)),
                "missing {needle}: {l:#?}"
            );
        }
        assert!(
            !l.iter()
                .any(|s| s == "remove: /etc/glidex" || s == "remove: /etc/pam.d/glidex"),
            "{l:#?}"
        );
        // --purge-user-data takes the site configuration too.
        let opts = Options {
            purge_user_data: true,
            ..Options::default()
        };
        let l = lines(&plan(&host, &opts, Path::new("/home/alice")));
        assert!(l.iter().any(|s| s == "remove: /etc/glidex"), "{l:#?}");
    }

    #[test]
    fn options_round_trip_for_sudo() {
        let args: Vec<String> = ["--yes", "--remove-ovs", "--purge-user-data"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let o = Options::parse(&args).unwrap();
        assert_eq!(
            o.to_args(),
            vec!["uninstall", "--yes", "--remove-ovs", "--purge-user-data"]
        );
        assert!(Options::parse(&["--bogus".to_string()]).is_err());
    }
}
