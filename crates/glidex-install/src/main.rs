use anyhow::{Context, Result, bail};
use colored::Colorize;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::TempDir;

mod ovn_match;
mod sysconfig;
mod tailscale;
mod uninstall;

/// Cloud Hypervisor release, verified against `cloud_hypervisor_asset`
/// (the digests GitHub lists for the release's assets). Bump together.
/// x86_64 only: aarch64 takes `PYLON_VMM_AARCH64`.
const CLOUD_HYPERVISOR_VERSION: &str = "v55.0";
/// Release tag of <https://github.com/cloud-hypervisor/edk2/releases> to fetch
/// the UEFI firmware from. Bump together with the digests in
/// `firmware_asset`.
const EDK2_FIRMWARE_VERSION: &str = "ch-811ce5ea35";
/// Pylon release (github.com/CMKL-APEX/pylon/releases), verified against
/// `PYLON_ASSETS` (the release's SHA256SUMS, and GitHub's digest for the
/// guest agent, which SHA256SUMS doesn't list). Bump together. Installed
/// only with `--with-pylon` (spec/30-pylon.md P10, P11, P19).
const PYLON_VERSION: &str = "v0.0.13";
/// Where the guest agent goes: the control plane puts it in Pylon VMs'
/// seed disks (spec/30-pylon.md P19).
const PYLON_GUEST_AGENT: &str = "/usr/local/share/glidex/pylon-guest-agent";
/// On aarch64, Cloud Hypervisor VMs run on Pylon's static VMM from
/// `PYLON_VERSION`, with or without `--with-pylon`: its restore leaves
/// MIDR, REVIDR and AIDR out, so a VM can move between hosts whose KVMs
/// took them from different kinds of core (32-live-migration.md decision
/// 27). The asset's name and its sha256 (GitHub's digest; the release's
/// SHA256SUMS lists only x86_64 files). Bump with `PYLON_VERSION`.
const PYLON_VMM_AARCH64: (&str, &str) = (
    "cloud-hypervisor-static-aarch64",
    "2c1f1790db03c5e3b9c3b46eab0ccd8fe9da03a1f3922294e945cdeefef74dcf",
);
/// `glidex-meta`, the guest helper, built static for this host's
/// architecture: the control plane puts it on the seeds it generates
/// (spec/29-workload-identity.md W16; `glidex_control_plane::vsock::GUEST_HELPER`).
const GUEST_HELPER: &str = "/usr/local/share/glidex/glidex-meta";
/// `glidex-agent`, the guest agent, built and put on seeds the same way
/// (spec/33-agent-sandboxes.md D26; `glidex_control_plane::vsock::GUEST_AGENT`).
const GUEST_AGENT: &str = "/usr/local/share/glidex/glidex-agent";
/// The guest programs: each package, and where the control plane reads it.
const GUEST_PROGRAMS: [(&str, &str); 2] =
    [("glidex-meta", GUEST_HELPER), ("glidex-agent", GUEST_AGENT)];
/// Each Pylon release asset, where it is installed, its mode and its
/// sha256. x86_64 only.
const PYLON_ASSETS: [(&str, &str, &str, &str); 3] = [
    (
        "pylon-x86_64",
        "/usr/local/bin/pylon",
        "0755",
        "e58d20d0544452abdd5f31a09fd70d2ca9ecdce736f3f7cefccae59fac26044a",
    ),
    (
        "pylond-x86_64",
        "/usr/local/bin/pylond",
        "0755",
        "dcd9bc7a1145b1f63337a25c372c1b4ce47ee01d02f68c2e754eeedebce83f7b",
    ),
    (
        "pylon-guest-agent-static",
        PYLON_GUEST_AGENT,
        "0644",
        "c763b09b4558aab1170d0f16ccbfd68d6a1db1fbbd41af4864384007a81f7967",
    ),
];
/// rustup-init from `static.rust-lang.org/rustup/archive/<version>/<target>/`,
/// verified against `rustup_asset` (the `rustup-init.sha256` published next
/// to it) before it runs. Only used when Rust is missing; after that
/// `rustup update` keeps it current.
const RUSTUP_VERSION: &str = "1.29.1";
/// Bun release (github.com/oven-sh/bun/releases, tag `bun-v<version>`),
/// verified against `bun_asset` (the release's SHASUMS256.txt). Bun builds
/// the web UI, so it is pinned like the rest of the build.
const BUN_VERSION: &str = "1.4.2";

/// The system user the control plane runs as. Its primary group is the
/// one allowed to use glidex-netd and glidex-authd: nobody else is in it
/// (spec/11-security.md §4).
const SERVICE_USER: &str = "glidex";
const NETD_GROUP: &str = "glidex";
/// The web UI's own user (and group); not in `glidex`.
const UI_USER: &str = "glidex-ui";
/// The metadata endpoint's own user (and group): only it may use the
/// control plane's metad.sock (spec/29-workload-identity.md W11).
pub(crate) const METAD_USER: &str = "glidex-metad";
/// The confined image check's user; its own group of the same name, which
/// the control plane is in (spec/36-image-service.md I5).
pub(crate) const CHECK_USER: &str = "glidex-check";
/// Humans allowed to use gxctl on the control plane's api.sock.
const USERS_GROUP: &str = "glidex-users";
/// Break-glass administrators (api.sock as system-admin, netd directly).
const ADMIN_GROUP: &str = "glidex-admin";
/// The service user's home: the control plane keeps its database, images,
/// disks and firmware in `<home>/.glidex`, like an interactive run.
pub(crate) const SERVICE_HOME: &str = "/var/lib/glidex-control-plane";
const BIN_DIR: &str = "/usr/local/bin";
/// The built web UI that glidex-ui.service serves.
const UI_ASSET_DIR: &str = "/usr/local/share/glidex/ui";
/// Choices from earlier runs (flags), so a re-run keeps the same setup.
const INSTALL_CONF: &str = "/etc/glidex/install.conf";

const NETD_UNIT: &str = "/etc/systemd/system/glidex-netd.service";
/// Applies `--vfio-devices` / `--sriov` at boot (spec/27-gpu-vms.md §10).
const VFIO_BOOT_UNIT: &str = "/etc/systemd/system/glidex-vfio-boot.service";
/// Loads vfio-pci at boot for it.
pub(crate) const VFIO_MODULES: &str = "/etc/modules-load.d/glidex-vfio.conf";
/// This host's control-plane config: its `pci.pools` until the cluster
/// setting is written, and always its `pci.exclude` and `pci.overrides`.
const CP_CONFIG: &str = "/etc/glidex/control-plane.json";
const KVM_CPUID_UNIT: &str = "/etc/systemd/system/glidex-kvm-cpuid.service";
const CONTROL_PLANE_UNIT: &str = "/etc/systemd/system/glidex-control-plane.service";
const UI_UNIT: &str = "/etc/systemd/system/glidex-ui.service";
const METAD_UNIT: &str = "/etc/systemd/system/glidex-metad.service";
const AUTHD_SOCKET_UNIT: &str = "/etc/systemd/system/glidex-authd.socket";
const AUTHD_SERVICE_UNIT: &str = "/etc/systemd/system/glidex-authd.service";
const STORD_UNIT: &str = "/etc/systemd/system/glidex-stord.service";
const PYLOND_UNIT: &str = "/etc/systemd/system/glidex-pylond.service";
/// glidex-stord's settings: the volume groups it may use
/// (spec/24-storage.md S17). The administrator's; the installer only adds the
/// `--stord-allow-vg` ones.
pub(crate) const STORD_CONFIG: &str = "/etc/glidex/stord.json";
/// One instance per running VM, started by the control plane over D-Bus
/// (spec/12-reconciliation.md §13).
pub(crate) const VM_UNIT: &str = "/etc/systemd/system/glidex-vm@.service";
pub(crate) const VMS_SLICE: &str = "/etc/systemd/system/glidex-vms.slice";
/// One run per downloaded image, started by the control plane over D-Bus
/// (spec/36-image-service.md I5).
pub(crate) const IMAGE_CHECK_UNIT: &str = "/etc/systemd/system/glidex-image-check@.service";
/// Lets the service user start/stop/kill exactly its glidex-vm@ units.
pub(crate) const POLKIT_RULE: &str = "/etc/polkit-1/rules.d/50-glidex-vm.rules";
/// The hypervisor binaries glidex-vm-shim may run (root-owned, 0644).
pub(crate) const SHIM_ALLOWLIST: &str = "/etc/glidex/vm-shim.json";
/// A line only control-plane units from before detached VMs carry: such a
/// control plane still stops every VM when it stops.
const LEGACY_CP_MARKER: &str = "Stopping the service stops running VMs";
/// PAM service glidex-authd authenticates with. Rewritten only while it
/// carries `PAM_MARKER`, so an administrator's edits are kept.
pub(crate) const PAM_FILE: &str = "/etc/pam.d/glidex";
pub(crate) const PAM_MARKER: &str = "Managed by glidex-install";
/// glidex-authd's settings, written once (left alone afterwards).
pub(crate) const AUTHD_CONFIG: &str = "/etc/glidex/authd.json";
/// gxctl's site default server (spec/17-gxctl-auth.md A16); written only
/// with `--gxctl-default-url`.
pub(crate) const GXCTL_SYSTEM_CONFIG: &str = "/etc/glidex/gxctl.json";
const AUTHD_CONFIG_DEFAULT: &str =
    "{\"service_user\":\"glidex\",\"allowed_groups\":[\"glidex-users\"]}\n";
/// The control plane's settings with their defaults, for reference; the
/// installer never writes control-plane.json itself (defaults apply).
pub(crate) const CP_CONFIG_EXAMPLE: &str = "/etc/glidex/control-plane.json.example";
/// Read-only site policy files (spec/11-security.md §7.6), root:glidex 0750.
pub(crate) const POLICY_DIR: &str = "/etc/glidex/policies";
/// Where operators mount registered datastores (spec/24-storage.md S11); the
/// control plane and VM units may write under it.
pub(crate) const DATASTORE_ROOT: &str = "/srv/glidex";
/// The control plane's local API socket (RuntimeDirectory=glidex-cp).
const API_SOCKET: &str = "/run/glidex-cp/api.sock";
/// Loopback ends of the default listeners (every address, spec/11-security.md
/// §5.1), to see whether something already holds the ports.
const API_ADDR: &str = "127.0.0.1:8841";
const UI_ADDR: &str = "127.0.0.1:5173";
/// The control plane's published certificate (self-signed by default).
const CP_CERT: &str = "/run/glidex-cp/tls.crt";
/// The UI's self-signed certificate (StateDirectory=glidex-ui).
const UI_CERT: &str = "/var/lib/glidex-ui/tls/ui.crt";

struct Platform {
    os: &'static str,
    arch: &'static str,
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("uninstall") {
        return uninstall::main(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("deps") {
        return deps_main(&args[1..]);
    }
    let saved = fs::read_to_string(INSTALL_CONF).ok();
    let opts = Options::parse(saved.as_deref(), &args)?;
    if opts.leave {
        return if opts.offline {
            leave_offline()
        } else {
            leave_cluster()
        };
    }
    print_banner();

    // Asked before the long build, while someone is at the terminal.
    let mut opts = opts;
    let saved_tailscale_cert = Options::parse(saved.as_deref(), &[])?.tailscale_cert;
    let ts_node = if opts.services {
        tailscale::node()
    } else {
        None
    };
    if opts.services {
        use std::io::IsTerminal;
        let domain = ts_node.as_ref().and_then(|n| n.domains.first().cloned());
        let can_ask = io::stdin().is_terminal() && io::stdout().is_terminal() && domain.is_some();
        opts.tailscale_cert = tailscale::decide(opts.tailscale_cert, can_ask, || {
            ask_tailscale_cert(domain.as_deref().unwrap_or_default())
        })
        .1;
    }

    let platform = detect_platform()?;
    println!(
        "{} {}-{}",
        "Detected platform:".green(),
        platform.os,
        platform.arch
    );
    print_plan(&opts, &platform);
    check_pylon_arch(&opts, &platform)?;
    check_vm_hugepages(&opts)?;

    install_system_packages(&opts, &platform)?;
    // Before any change, like the packages check (D4).
    check_assets(&opts, &platform)?;
    if opts.prebuilt {
        check_prebuilt(&opts)?;
        check_kvm();
    } else {
        let cargo = install_rust(&platform)?;
        let bun = install_bun(&platform)?;
        check_kvm();
        build_project(&cargo, &opts)?;
        if guest_helper_wanted(&opts) {
            build_guest_helper(&cargo, &platform);
        }
        build_ui(&bun)?;
    }

    let user = invoking_user();
    let user_home = invoking_user_home(&user)?;
    let mut changed = Changes::default();
    if opts.services {
        ensure_service_user(user.as_deref())?;
    }
    install_cloud_hypervisor(&platform, opts.assets.as_deref())?;
    install_pylon(&opts, &platform, &mut changed)?;
    install_binaries(&opts, &user_home, &mut changed)?;
    if guest_helper_wanted(&opts) {
        install_guest_helper(&platform)?;
    }
    install_ui_assets()?;
    // Our own home, not SUDO_USER's: a root run mustn't leave root-owned
    // files in the user's ~/.glidex.
    let own_home = dirs::home_dir().context("could not determine the home directory")?;
    install_uefi_firmware(&platform, &own_home, opts.services, opts.assets.as_deref())?;
    if opts.networking {
        setup_networking(&opts, &changed)?;
    }
    setup_vm_hugepages(&opts)?;
    let mut tailscale_on = false;
    if opts.services {
        install_service_config(&opts, &mut changed)?;
        let ts = install_services(
            &changed,
            pylon_choice(&opts),
            user.as_deref(),
            &user_home,
            opts.tailscale_cert == Some(true),
            ts_node.as_ref(),
        )?;
        if let Some(ts) = ts {
            tailscale_on = ts.on;
            // Not enabled after all: keep what was saved, so this run's
            // choice isn't recorded as on (spec/21-tailscale-tls.md §4.6).
            if ts.refused.is_some() {
                opts.tailscale_cert = saved_tailscale_cert;
            }
        }
    }
    opts.save(saved.as_deref())?;
    if let Some(j) = &opts.join {
        join_cluster(j)?;
    }
    if opts.services {
        register_datastores(&opts)?;
    }
    // A member's OVN matches the cluster's ovn-northd: after a join, and on
    // every re-run (a server may have been upgraded since).
    if opts.networking && opts.ovn && cluster_identity().is_some() {
        ensure_ovn_matches_cluster(opts.join.is_some(), opts.packages)?;
    }
    let ts_domain = ts_node.and_then(|n| n.domains.into_iter().next());
    print_usage(&opts, tailscale_on.then_some(ts_domain).as_ref());
    Ok(())
}

/// Register the datastores asked for (`--datastore`), or offer the shared
/// filesystems mounted under the datastore root that aren't one yet
/// (spec/24-storage.md S13): each, and whether it becomes the default for new
/// disks (suggested: no, `local` stays).
fn register_datastores(opts: &Options) -> Result<()> {
    use std::io::IsTerminal;
    let mut regs: Vec<(DatastoreReg, bool)> = opts
        .datastores
        .iter()
        .enumerate()
        .map(|(i, d)| (d.clone(), i == 0 && opts.datastore_default))
        .collect();
    if regs.is_empty() && io::stdin().is_terminal() && io::stdout().is_terminal() {
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        for path in unregistered_mounts(&mounts, DATASTORE_ROOT, |p| {
            Path::new(p).join(".glidex-datastore").exists()
        }) {
            let name = Path::new(&path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            println!();
            println!(
                "{} is mounted and isn't a glidex datastore yet.",
                path.cyan()
            );
            if !confirm_yn(
                &format!("Register it as shared datastore {name} (the same files on every node)?"),
                false,
            )? {
                continue;
            }
            let default = confirm_yn(
                "Make it the default for new disks? (otherwise local, each node's own disk, stays)",
                false,
            )?;
            regs.push((
                DatastoreReg {
                    name,
                    path,
                    shared: true,
                },
                default,
            ));
        }
    }
    for (d, default) in regs {
        let mut args = vec![
            "datastore".to_string(),
            "create".into(),
            d.name.clone(),
            "--path".into(),
            d.path.clone(),
        ];
        if d.shared {
            args.push("--shared".into());
        }
        if default {
            args.push("--default".into());
        }
        // gxctl says what went wrong but exits 0: read what it printed. The
        // control plane may still be starting.
        let mut last = String::new();
        let mut created = false;
        for _ in 0..15 {
            let out = Command::new(format!("{}/gxctl", BIN_DIR))
                .args(&args)
                .output()
                .context("running gxctl")?;
            last = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if last.contains("Datastore created") || last.contains("already exists") {
                created = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        if created {
            println!(
                "{} datastore {} at {}",
                "Registered:".green(),
                d.name,
                d.path
            );
        } else {
            println!(
                "{} registering datastore {}: {}",
                "Warning:".yellow(),
                d.name,
                last.trim()
            );
        }
    }
    Ok(())
}

/// Mount points directly under `root` (from `/proc/self/mountinfo`) that
/// `registered` says aren't a datastore yet.
fn unregistered_mounts(
    mountinfo: &str,
    root: &str,
    registered: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut out: Vec<String> = mountinfo
        .lines()
        .filter_map(|l| l.split_whitespace().nth(4))
        // mountinfo writes a space in a path as \040.
        .map(|p| p.replace("\\040", " "))
        .filter(|p| {
            Path::new(p)
                .parent()
                .is_some_and(|parent| parent == Path::new(root))
        })
        .filter(|p| !registered(p))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Read a join token from `file` (which must be private) or stdin.
fn read_join_token(file: Option<&str>) -> Result<String> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let raw = match file {
        Some(p) => {
            let mode = fs::metadata(p)
                .with_context(|| p.to_string())?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                bail!(
                    "{p} is readable by other users: chmod 600 it (a join token is a credential)"
                );
            }
            fs::read_to_string(p).with_context(|| p.to_string())?
        }
        None => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            s
        }
    };
    let t = raw.trim().to_string();
    if t.is_empty() {
        bail!("no join token given: pass --token-file FILE or pipe it on stdin");
    }
    Ok(t)
}

/// `--leave`: this host's node was removed by a server (`gxctl node remove`);
/// make it a standalone host. Done offline, with the control plane stopped:
/// an agent has no API of its own, and the servers refuse a removed node, so
/// `gxctl cluster leave` can't reach it. The control plane only goes on when
/// the removal is confirmed (its record, or a server refusing its
/// certificate): local root has no cluster rights to start one.
fn leave_cluster() -> Result<()> {
    section("Leaving the cluster");
    offline_step(
        "--leave-removed",
        "leaving failed (see above); the host is unchanged",
    )
}

/// `--leave --keep-resources --offline` (§5.8.3): with no server reachable,
/// build the standalone database from this node's cache. Asks first: what the
/// cluster changed since the node last synced is not in it.
fn leave_offline() -> Result<()> {
    section("Leaving the cluster offline, keeping this host's VMs");
    println!("{}", "This builds a standalone database from this node's cache. Changes made in the cluster since it last synced are not included, and this node's cluster identity and key are destroyed.".yellow());
    print!("Type 'yes' to continue: ");
    std::io::Write::flush(&mut std::io::stdout())?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim() != "yes" {
        bail!("cancelled; nothing changed");
    }
    offline_step(
        "--detach-offline",
        "the offline detach failed (see above); the host is unchanged",
    )
}

/// Run one of the control plane's offline modes with the service stopped,
/// as the service user with its home (where its database is), then start it
/// again: standalone on success, as it was otherwise.
fn offline_step(mode: &str, failed: &str) -> Result<()> {
    offline_run(&[mode], None, failed)
}

/// [`offline_step`] with more arguments, and `input` on the mode's standard
/// input (a token: never on a command line).
fn offline_run(mode: &[&str], input: Option<&str>, failed: &str) -> Result<()> {
    use std::io::Write;
    let _ = sudo(&argv(&[
        "systemctl",
        "stop",
        "glidex-ui.service",
        "glidex-control-plane.service",
    ]));
    let bin = format!("{BIN_DIR}/glidex-control-plane");
    let home = format!("HOME={SERVICE_HOME}");
    // `sudo -u` whether or not we are root already (`sudo()` runs its
    // arguments as they are when root).
    if !is_root() {
        ensure_sudo()?;
    }
    let mut args = vec!["-u", SERVICE_USER, "env", &home, &bin];
    args.extend_from_slice(mode);
    let ok = (|| -> Result<bool> {
        let mut child = Command::new("sudo")
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .context("running glidex-control-plane")?;
        let mut stdin = child.stdin.take().context("its stdin")?;
        if let Some(i) = input {
            stdin.write_all(i.as_bytes())?;
        }
        drop(stdin);
        Ok(child.wait()?.success())
    })()
    .unwrap_or(false);
    sudo(&argv(&[
        "systemctl",
        "start",
        "glidex-control-plane.service",
    ]))?;
    let _ = sudo(&argv(&[
        "systemctl",
        "enable",
        "--now",
        "glidex-ui.service",
    ]));
    if !ok {
        bail!("{failed}");
    }
    Ok(())
}

/// Ask the running control plane to join (`gxctl cluster join`), handing it
/// the token on its standard input.
/// This host's cluster identity (`identity.json`: `role`, `node_id`, …),
/// read as root (the cluster directory is the service user's); `None` on a
/// standalone host.
fn cluster_identity() -> Option<serde_json::Value> {
    let path = format!("{}/identity.json", ovn_match::CLUSTER_DIR);
    let raw = if is_root() {
        fs::read_to_string(&path).ok()?
    } else {
        run_capture_sudo(&["cat", &path])?
    };
    serde_json::from_str(&raw).ok()
}

/// Bring this member's OVN up to the cluster's ovn-northd (spec/05-installer.md
/// §5a), from the distribution or else the Ubuntu Cloud Archive, OVN only.
fn ensure_ovn_matches_cluster(just_joined: bool, packages: bool) -> Result<()> {
    use ovn_match::{CLUSTER_DIR, Plan};
    section("OVN version (to match the cluster)");
    if !command_exists("ovn-controller") {
        println!(
            "{} ovn-controller is not installed; skipping.",
            "Note:".yellow()
        );
        return Ok(());
    }
    // netd sets ovn-remote once the cluster's OVN is on; give a fresh join a moment.
    let mut remote = None;
    for _ in 0..if just_joined { 45 } else { 1 } {
        remote = run_capture_sudo(&[
            "ovs-vsctl",
            "--timeout=5",
            "get",
            "Open_vSwitch",
            ".",
            "external_ids:ovn-remote",
        ])
        .as_deref()
        .and_then(ovn_match::ovn_remote);
        if remote.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    let Some(remote) = remote else {
        println!(
            "{} the cluster's OVN isn't on here yet (no ovn-remote); re-run the installer once it is, to match its version.",
            "Note:".yellow()
        );
        return Ok(());
    };
    let (key, crt, ca) = (
        format!("{CLUSTER_DIR}/node.key"),
        format!("{CLUSTER_DIR}/node.crt"),
        format!("{CLUSTER_DIR}/ca.crt"),
    );
    let northd = run_capture_sudo(&[
        "ovn-sbctl",
        "--timeout=15",
        &format!("--db={remote}"),
        "-p",
        &key,
        "-c",
        &crt,
        "-C",
        &ca,
        "get",
        "SB_Global",
        ".",
        "options:northd_internal_version",
    ]);
    let Some(want) = northd.as_deref().and_then(ovn_match::northd_series) else {
        println!(
            "{} could not read the cluster's ovn-northd version from {remote}; skipping (re-run the installer to try again).",
            "Warning:".yellow()
        );
        return Ok(());
    };
    let local_v = run_capture("ovn-controller", &["--version"])
        .ok()
        .and_then(|v| v.lines().next().map(str::to_string))
        .unwrap_or_default();
    let local = ovn_match::series(&local_v);
    if local.is_some_and(|l| l >= want) {
        println!(
            "{} {} (the cluster's ovn-northd is {})",
            "OVN matches:".green(),
            local_v.trim(),
            ovn_match::series_str(want)
        );
        return Ok(());
    }
    // A provisioning tool manages the packages (D5); else only apt is
    // upgraded here.
    if !packages || package_manager() != Some("apt-get") {
        bail!(
            "{}",
            ovn_too_old(&ovn_match::series_str(want), local_v.trim())
        );
    }
    println!(
        "{} {} is older than the cluster's ovn-northd (OVN {}); upgrading",
        "OVN:".yellow(),
        local_v.trim(),
        ovn_match::series_str(want)
    );
    let distro = run_capture("apt-cache", &["policy", "ovn-host"])
        .ok()
        .as_deref()
        .and_then(ovn_match::apt_candidate);
    let plan = match ovn_match::plan(local, want, distro.as_deref(), &[]) {
        Ok(p) => p,
        Err(_) => ovn_match::plan(local, want, distro.as_deref(), &cloud_archive_offers())?,
    };
    let pkgs: Vec<&str> = ["ovn-host", "ovn-common", "ovn-central"]
        .into_iter()
        .filter(|p| package_installed("apt-get", p))
        .collect();
    let mut upgrade = vec![
        "env",
        "DEBIAN_FRONTEND=noninteractive",
        "NEEDRESTART_MODE=l",
        "apt-get",
        "install",
        "-y",
        "--only-upgrade",
    ];
    upgrade.extend(&pkgs);
    match &plan {
        Plan::Matches => return Ok(()),
        Plan::Distro { candidate } => println!("  from the distribution: ovn-host {candidate}"),
        Plan::CloudArchive { pocket, version } => {
            let codename =
                os_release("VERSION_CODENAME").context("no VERSION_CODENAME in /etc/os-release")?;
            println!(
                "  from the Ubuntu Cloud Archive ({codename}-updates/{pocket}): ovn-host {version}, OVN only"
            );
            sudo(&argv(&[
                "env",
                "DEBIAN_FRONTEND=noninteractive",
                "NEEDRESTART_MODE=l",
                "apt-get",
                "install",
                "-y",
                "-q",
                "ubuntu-cloud-keyring",
            ]))?;
            sudo_write(
                ovn_match::UCA_LIST,
                &ovn_match::uca_source(&codename, pocket),
            )?;
            sudo_write(ovn_match::UCA_PIN, &ovn_match::uca_pin(&codename, pocket))?;
            sudo(&argv(&["apt-get", "update", "-q"]))?;
        }
    }
    // Never at another package's expense (a DOCA OVS, say).
    let mut sim = vec!["apt-get", "-s", "install", "--only-upgrade"];
    sim.extend(&pkgs);
    let simulation = run_capture(sim[0], &sim[1..]).unwrap_or_default();
    let gone = ovn_match::removals(&simulation);
    if !gone.is_empty() {
        bail!(
            "upgrading OVN would remove {}: not done; upgrade OVN to {} here by hand, then re-run the installer",
            gone.join(", "),
            ovn_match::series_str(want)
        );
    }
    sudo(&argv(&upgrade))?;
    let after = run_capture("ovn-controller", &["--version"])
        .ok()
        .and_then(|v| v.lines().next().map(str::to_string))
        .unwrap_or_default();
    if !ovn_match::series(&after).is_some_and(|s| s >= want) {
        bail!(
            "OVN is still {} after the upgrade; the cluster's ovn-northd is {}",
            after.trim(),
            ovn_match::series_str(want)
        );
    }
    println!("{} {}", "OVN upgraded:".green(), after.trim());
    Ok(())
}

/// What to do when this host's OVN is older than the cluster's ovn-northd
/// and the installer won't upgrade it.
fn ovn_too_old(want: &str, local: &str) -> String {
    format!(
        "the cluster's ovn-northd is OVN {want}, this host has {local}: install OVN {want} or newer here, then re-run the installer"
    )
}

/// (pocket, ovn-host version) for each Ubuntu Cloud Archive pocket of this
/// release; empty when not Ubuntu or not reachable.
fn cloud_archive_offers() -> Vec<(String, String)> {
    let (Some(id), Some(codename)) = (os_release("ID"), os_release("VERSION_CODENAME")) else {
        return Vec::new();
    };
    if id != "ubuntu" {
        return Vec::new();
    }
    let Ok(arch) = run_capture("dpkg", &["--print-architecture"]) else {
        return Vec::new();
    };
    let fetch = |url: &str| run_capture("curl", &["-fsSL", "--max-time", "60", url]).ok();
    let Some(index) = fetch(&format!("{}/dists/{codename}-updates/", ovn_match::UCA)) else {
        return Vec::new();
    };
    ovn_match::pockets(&index)
        .into_iter()
        .filter_map(|p| {
            let packages = fetch(&format!(
                "{}/dists/{codename}-updates/{p}/main/binary-{}/Packages",
                ovn_match::UCA,
                arch.trim()
            ))?;
            ovn_match::ovn_host_version(&packages).map(|v| (p, v))
        })
        .collect()
}

/// A field of /etc/os-release, unquoted.
fn os_release(key: &str) -> Option<String> {
    let text = fs::read_to_string("/etc/os-release").ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .map(|v| v.trim().trim_matches('"').to_string())
}

/// The control plane's offline rejoin for `j` (D37); the token goes on stdin.
fn rejoin_offline_args(j: &JoinOptions) -> Vec<&str> {
    let mut mode = vec!["--rejoin-offline", "--server", j.server.as_str()];
    if let Some(a) = &j.advertise {
        mode.extend(["--advertise", a.as_str()]);
    }
    if let Some(t) = &j.tunnel_ip {
        mode.extend(["--tunnel-ip", t.as_str()]);
    }
    mode
}

/// Waits up to `limit` for the control plane to accept on `socket`. The
/// file alone isn't enough: right after a restart it is the previous
/// process's, refusing connections until the new one binds (glidex#567).
/// Any answer other than refused or missing (a permission error, say) ends
/// the wait too, for the caller to report.
fn wait_until_listening(socket: &Path, limit: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    loop {
        match std::os::unix::net::UnixStream::connect(socket) {
            Ok(_) => return true,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                ) && start.elapsed() < limit =>
            {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(_) => return false,
        }
    }
}

fn join_cluster(j: &JoinOptions) -> Result<()> {
    use std::io::Write;
    section("Joining the cluster");
    let token = read_join_token(j.token_file.as_deref())?;
    // D37: an agent serves no API, so it rejoins with its control plane stopped.
    let agent = cluster_identity().is_some_and(|i| i["role"] == "agent");
    if j.rejoin && agent {
        return offline_run(
            &rejoin_offline_args(j),
            Some(&token),
            "the rejoin failed (see above); the host is unchanged",
        );
    }
    wait_until_listening(Path::new(API_SOCKET), std::time::Duration::from_secs(60));
    let mut args = if j.rejoin {
        vec![
            "cluster".to_string(),
            "rejoin".into(),
            "--server".into(),
            j.server.clone(),
        ]
    } else {
        vec![
            "cluster".to_string(),
            "join".into(),
            "--server".into(),
            j.server.clone(),
            "--role".into(),
            j.role.clone(),
        ]
    };
    if let Some(n) = &j.node_id {
        args.extend(["--node-id".into(), n.clone()]);
    }
    if j.import {
        args.push("--import".into());
    }
    if let Some(a) = &j.advertise {
        args.extend(["--advertise".into(), a.clone()]);
    }
    if let Some(t) = &j.tunnel_ip {
        args.extend(["--tunnel-ip".into(), t.clone()]);
    }
    if let Some(n) = j.name.as_ref().filter(|_| !j.rejoin) {
        args.extend(["--name".into(), n.clone()]);
    }
    let mut child = Command::new(format!("{}/gxctl", BIN_DIR))
        .args(&args)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .context("running gxctl")?;
    child
        .stdin
        .take()
        .context("gxctl stdin")?
        .write_all(token.as_bytes())?;
    if !child.wait()?.success() {
        bail!(
            "joining the cluster failed (see above); the host is still a working standalone host"
        );
    }
    // An agent keeps its web UI: its control plane relays the UI's requests
    // to a server, which authenticates them (spec/16-clustering-ui.md §3.6).
    if j.role == "agent" {
        println!(
            "{} the web UI here is served through the cluster's servers (log in with a server's users)",
            "Note:".green()
        );
    }
    Ok(())
}

fn print_banner() {
    let banner = r"
   _____ _ _     _
  / ____| (_)   | |
 | |  __| |_  __| | _____  __
 | | |_ | | |/ _` |/ _ \ \/ /
 | |__| | | | (_| |  __/>  <
  \_____|_|_|\__,_|\___/_/\_\
        Control Plane Installer
";
    println!("{}", banner.cyan());
}

fn detect_platform() -> Result<Platform> {
    let os = env::consts::OS;
    if os != "linux" {
        bail!(
            "Cloud-Hypervisor and QEMU only support Linux (detected: {})",
            os
        );
    }
    let arch = match env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => bail!("Unsupported architecture: {}", other),
    };
    Ok(Platform { os, arch })
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

// --- Options ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OvsProfile {
    Dpdk,
    Kernel,
}

impl OvsProfile {
    fn name(self) -> &'static str {
        match self {
            OvsProfile::Dpdk => "dpdk",
            OvsProfile::Kernel => "kernel",
        }
    }
    fn parse(s: &str) -> Result<Self> {
        match s {
            "dpdk" => Ok(OvsProfile::Dpdk),
            "kernel" => Ok(OvsProfile::Kernel),
            other => bail!("OVS profile must be dpdk or kernel, not '{}'", other),
        }
    }
}

/// What to install. Defaults, then what `INSTALL_CONF` recorded, then flags;
/// all but `allow_ovs_restart` are saved for the next run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Options {
    qemu: bool,
    networking: bool,
    services: bool,
    ovs_profile: OvsProfile,
    pmd_cpu_mask: Option<String>,
    /// Let OVS installs / DPDK init restart ovs-vswitchd while it has
    /// bridges (interrupts their traffic). Never saved.
    allow_ovs_restart: bool,
    /// `--release-hugepages` (kernel profile): give back the hugepages an
    /// earlier dpdk profile reserved. Never saved.
    release_hugepages: bool,
    /// `--vm-hugepages 1G=NODE:COUNT[,...]`: 1 GiB pages to reserve at boot
    /// (spec/22-host-topology.md H37); empty for `none`. Never saved: the
    /// drop-in keeps them, and without the flag it is left alone.
    vm_hugepages: Option<glidex_ovs::vm_hugepages::Counts>,
    /// `--gxctl-default-url URL`: the server a bare `gxctl auth login`
    /// offers on this host (spec/17-gxctl-auth.md A16), written to
    /// /etc/glidex/gxctl.json. Never saved: without it the file is left
    /// alone, so a provisioning tool can own it.
    gxctl_default_url: Option<String>,
    /// Install OVN (`ovn-host`, `ovn-central` unless joining as an agent, and
    /// `conntrack` for gateway metering): cluster networks need it on every
    /// node (spec/14-clustering.md §10.1). Its services stay off until the host
    /// is in a cluster that enables OVN. Default on; `--no-ovn` skips it.
    ovn: bool,
    /// Join a cluster once installed (spec/14-clustering.md §5.2). Never saved:
    /// it holds a one-time token's source.
    join: Option<JoinOptions>,
    /// `--leave`: this host's node was removed; go back to standalone (§5.5).
    leave: bool,
    /// `--prebuilt`: install the binaries and UI already in this workspace's
    /// `target/release` and `crates/glidex-ui/ui/dist` (built on another host
    /// with the same OS) instead of installing Rust and Bun and building.
    /// Never saved.
    prebuilt: bool,
    /// `--keep-resources --offline` with `--leave`: take this host's VMs along
    /// while no server can be reached (§5.8.3).
    offline: bool,
    /// Serve the node's Tailscale certificate from the web UI
    /// (spec/21-tailscale-tls.md §4.6). Opt-in: `None` (nothing chosen yet)
    /// asks on an interactive run, else stays off.
    tailscale_cert: Option<bool>,
    /// `--datastore NAME=PATH` (shared) and `--local-datastore NAME=PATH`:
    /// register these once the services are up (spec/24-storage.md S13).
    /// Never saved: done once.
    datastores: Vec<DatastoreReg>,
    /// `--datastore-default`: the first of them takes new disks. Never saved.
    datastore_default: bool,
    /// `--stord-allow-vg VG`: volume groups glidex-stord may make volumes
    /// in, added to stord.json (spec/24-storage.md §11.1). Never saved: the
    /// file keeps them.
    stord_allow_vgs: Vec<String>,
    /// `--vfio-devices a100,0000:87:00.0`: pools (the cluster's setting,
    /// control-plane.json, or a discovered pool's name) or PCI addresses
    /// bound to vfio-pci at boot (spec/27-gpu-vms.md §10).
    vfio_devices: Vec<String>,
    /// `--sriov PF=N`: VF counts set at boot, before the binding.
    sriov: Vec<(String, u32)>,
    /// `--now`: apply the boot devices now as well. Never saved.
    vfio_now: bool,
    /// `--with-pylon`: install the pinned Pylon release (spec/30-pylon.md §9).
    with_pylon: Option<bool>,
    /// `--pylon-from DIR`: install a local Pylon build instead, this run
    /// only (P12). Never saved.
    pylon_from: Option<PathBuf>,
    /// Install and upgrade system packages. `--no-packages` (a host whose
    /// packages a provisioning tool manages) only checks them and stops
    /// before any change if one is missing (spec/05-installer.md D2).
    packages: bool,
    /// `--assets DIR`: take the pinned downloads from DIR instead of
    /// GitHub (D4). Never saved.
    assets: Option<PathBuf>,
}

/// `a,b , c` → `[a, b, c]`.
fn split_list(v: &str) -> Vec<String> {
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// `0000:61:00.0=8` → (PF, VF count).
fn parse_sriov(v: &str) -> Result<(String, u32)> {
    let (pf, n) = v
        .split_once('=')
        .with_context(|| format!("--sriov {v}: give PF=COUNT, e.g. 0000:61:00.0=8"))?;
    let pf = pf.trim().to_ascii_lowercase();
    glidex_ovs::nic::validate_bdf(&pf).map_err(|e| anyhow::anyhow!("--sriov {v}: {e}"))?;
    let n = n
        .trim()
        .parse::<u32>()
        .with_context(|| format!("--sriov {v}: the count is a number"))?;
    Ok((pf, n))
}

/// A datastore to register (spec/24-storage.md §13).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DatastoreReg {
    name: String,
    path: String,
    shared: bool,
}

impl DatastoreReg {
    /// `NAME=PATH`.
    fn parse(v: &str, shared: bool) -> Result<Self> {
        let (name, path) = v
            .split_once('=')
            .filter(|(n, p)| !n.is_empty() && p.starts_with('/'))
            .with_context(|| format!("{v}: give NAME=/absolute/path"))?;
        Ok(DatastoreReg {
            name: name.to_string(),
            path: path.to_string(),
            shared,
        })
    }
}

/// `--join <server:8842> [--role server|agent] [--token-file F] [--advertise A] [--node-name N]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct JoinOptions {
    /// Come back as the same node (`--rejoin`, §5.7) instead of joining as a new one.
    rejoin: bool,
    /// `--import`: bring this host's VMs, disks and networks into the cluster (§5.9).
    import: bool,
    node_id: Option<String>,
    server: String,
    role: String,
    token_file: Option<String>,
    advertise: Option<String>,
    /// `--tunnel-ip`: the address OVN's tunnels use, when not the advertise IP.
    tunnel_ip: Option<String>,
    name: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            qemu: true,
            networking: true,
            services: true,
            // The kernel datapath: no hugepages or dedicated cores, and an
            // OVN br-int that can carry a gateway (spec/14-clustering.md §13.2).
            ovs_profile: OvsProfile::Kernel,
            pmd_cpu_mask: None,
            allow_ovs_restart: false,
            release_hugepages: false,
            vm_hugepages: None,
            gxctl_default_url: None,
            ovn: true,
            join: None,
            leave: false,
            offline: false,
            prebuilt: false,
            tailscale_cert: None,
            datastores: Vec::new(),
            datastore_default: false,
            stord_allow_vgs: Vec::new(),
            vfio_devices: Vec::new(),
            sriov: Vec::new(),
            vfio_now: false,
            with_pylon: None,
            pylon_from: None,
            packages: true,
            assets: None,
        }
    }
}

impl Options {
    fn parse(saved: Option<&str>, args: &[String]) -> Result<Self> {
        let mut o = Options::default();
        for line in saved.unwrap_or_default().lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let (k, v) = (k.trim(), v.trim());
            match k {
                "qemu" => o.qemu = v == "true",
                "networking" => o.networking = v == "true",
                "services" => o.services = v == "true",
                "ovs_profile" => o.ovs_profile = OvsProfile::parse(v).unwrap_or(OvsProfile::Kernel),
                "pmd_cpu_mask" => o.pmd_cpu_mask = (!v.is_empty()).then(|| v.to_string()),
                "ovn" => o.ovn = v == "true",
                "tailscale_cert" => o.tailscale_cert = Some(v == "true"),
                "with_pylon" => o.with_pylon = Some(v == "true"),
                "packages" => o.packages = v == "true",
                "vfio_devices" => o.vfio_devices = split_list(v),
                "sriov" => {
                    o.sriov = split_list(v)
                        .iter()
                        .filter_map(|s| parse_sriov(s).ok())
                        .collect()
                }
                _ => {}
            }
        }
        let mut args = args.iter();
        while let Some(a) = args.next() {
            let mut value = |name: &str| {
                args.next()
                    .cloned()
                    .with_context(|| format!("{} needs a value", name))
            };
            match a.as_str() {
                "--qemu" => o.qemu = true,
                "--no-qemu" => o.qemu = false,
                "--networking" => o.networking = true,
                "--no-networking" => o.networking = false,
                "--services" => o.services = true,
                "--no-services" => o.services = false,
                "--ovs-profile" => o.ovs_profile = OvsProfile::parse(&value("--ovs-profile")?)?,
                "--pmd-cpu-mask" => {
                    let m = value("--pmd-cpu-mask")?;
                    o.pmd_cpu_mask = (!m.is_empty() && m != "auto").then_some(m);
                }
                "--allow-ovs-restart" => o.allow_ovs_restart = true,
                "--release-hugepages" => o.release_hugepages = true,
                "--vm-hugepages" => {
                    let v = value("--vm-hugepages")?;
                    o.vm_hugepages = Some(if v == "none" {
                        Default::default()
                    } else {
                        glidex_ovs::vm_hugepages::parse_arg(&v)
                            .map_err(|e| anyhow::anyhow!("--vm-hugepages {v}: {e}"))?
                    });
                }
                "--gxctl-default-url" => {
                    let u = value("--gxctl-default-url")?;
                    if !u.starts_with("https://") {
                        bail!("--gxctl-default-url takes an https:// URL, not '{}'", u);
                    }
                    o.gxctl_default_url = Some(u);
                }
                "--ovn" => o.ovn = true,
                "--no-ovn" => o.ovn = false,
                "--tailscale-cert" => o.tailscale_cert = Some(true),
                "--with-pylon" | "--pylon" => o.with_pylon = Some(true),
                "--no-pylon" => o.with_pylon = Some(false),
                "--pylon-from" => o.pylon_from = Some(PathBuf::from(value("--pylon-from")?)),
                "--packages" => o.packages = true,
                "--no-packages" => o.packages = false,
                "--assets" => o.assets = Some(PathBuf::from(value("--assets")?)),
                "--datastore" => o
                    .datastores
                    .push(DatastoreReg::parse(&value("--datastore")?, true)?),
                "--local-datastore" => o
                    .datastores
                    .push(DatastoreReg::parse(&value("--local-datastore")?, false)?),
                "--datastore-default" => o.datastore_default = true,
                "--stord-allow-vg" => {
                    let vg = value("--stord-allow-vg")?;
                    if vg.is_empty()
                        || vg.starts_with('-')
                        || !vg
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
                    {
                        bail!("--stord-allow-vg {vg}: not a volume group name");
                    }
                    o.stord_allow_vgs.push(vg);
                }
                "--no-tailscale-cert" => o.tailscale_cert = Some(false),
                "--vfio-devices" => {
                    let list = split_list(&value("--vfio-devices")?);
                    if list.is_empty() {
                        bail!("--vfio-devices needs pools or PCI addresses (or --no-vfio-devices)");
                    }
                    o.vfio_devices = list;
                }
                "--sriov" => {
                    for s in split_list(&value("--sriov")?) {
                        let (pf, n) = parse_sriov(&s)?;
                        o.sriov.retain(|(p, _)| *p != pf);
                        o.sriov.push((pf, n));
                    }
                }
                "--no-vfio-devices" => {
                    o.vfio_devices.clear();
                    o.sriov.clear();
                }
                "--now" => o.vfio_now = true,
                "--join" => {
                    let server = value("--join")?;
                    o.join
                        .get_or_insert_with(|| JoinOptions {
                            role: "agent".into(),
                            ..Default::default()
                        })
                        .server = server;
                }
                "--rejoin" => {
                    let server = value("--rejoin")?;
                    let j = o.join.get_or_insert_with(|| JoinOptions {
                        role: "agent".into(),
                        ..Default::default()
                    });
                    j.server = server;
                    j.rejoin = true;
                }
                "--import" => o.join.get_or_insert_with(JoinOptions::default).import = true,
                "--node-id" => {
                    o.join.get_or_insert_with(JoinOptions::default).node_id =
                        Some(value("--node-id")?)
                }
                "--leave" => o.leave = true,
                "--prebuilt" => o.prebuilt = true,
                "--keep-resources" => {}
                "--offline" => o.offline = true,
                "--role" => {
                    let r = value("--role")?;
                    if r != "server" && r != "agent" {
                        bail!("--role is 'server' or 'agent'");
                    }
                    o.join.get_or_insert_with(JoinOptions::default).role = r;
                }
                // The token never goes on the command line: a file (mode 0600) or stdin.
                "--token-file" => {
                    o.join.get_or_insert_with(JoinOptions::default).token_file =
                        Some(value("--token-file")?)
                }
                "--advertise" => {
                    o.join.get_or_insert_with(JoinOptions::default).advertise =
                        Some(value("--advertise")?)
                }
                "--tunnel-ip" => {
                    o.join.get_or_insert_with(JoinOptions::default).tunnel_ip =
                        Some(value("--tunnel-ip")?)
                }
                "--node-name" => {
                    o.join.get_or_insert_with(JoinOptions::default).name =
                        Some(value("--node-name")?)
                }
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                other => bail!("unknown option '{}' (see --help)", other),
            }
        }
        if let Some(j) = &mut o.join {
            if j.server.is_empty() {
                bail!(
                    "--role, --token-file, --advertise, --tunnel-ip and --node-name go with --join <server:8842>"
                );
            }
            if j.role.is_empty() {
                j.role = "agent".into();
            }
        }
        if o.release_hugepages && o.ovs_profile != OvsProfile::Kernel {
            bail!("--release-hugepages goes with the kernel profile: OVS-DPDK needs its hugepages");
        }
        Ok(o)
    }

    fn render(&self) -> String {
        let mut text = format!(
            "# Written by glidex-install: the choices re-runs reuse (flags override).\n\
             qemu={}\nnetworking={}\nservices={}\novs_profile={}\npmd_cpu_mask={}\novn={}\n",
            self.qemu,
            self.networking,
            self.services,
            self.ovs_profile.name(),
            self.pmd_cpu_mask.as_deref().unwrap_or(""),
            self.ovn
        );
        // Only once chosen: until then an interactive run asks.
        if let Some(t) = self.tailscale_cert {
            text.push_str(&format!("tailscale_cert={t}\n"));
        }
        if let Some(w) = self.with_pylon {
            text.push_str(&format!("with_pylon={w}\n"));
        }
        // Only when off, so existing files stay as they are.
        if !self.packages {
            text.push_str("packages=false\n");
        }
        if !self.vfio_devices.is_empty() {
            text.push_str(&format!("vfio_devices={}\n", self.vfio_devices.join(",")));
        }
        if !self.sriov.is_empty() {
            let s: Vec<String> = self.sriov.iter().map(|(p, n)| format!("{p}={n}")).collect();
            text.push_str(&format!("sriov={}\n", s.join(",")));
        }
        text
    }

    fn save(&self, saved: Option<&str>) -> Result<()> {
        let text = self.render();
        if saved == Some(text.as_str()) {
            return Ok(());
        }
        sudo_write(INSTALL_CONF, &text)
    }
}

fn print_help() {
    println!(
        "Usage: glidex-install [options]\n       glidex-install uninstall --help\n\n\
         Installs glidex and its dependencies, or brings an existing install up\n\
         to date. Safe to re-run; it only asks for your sudo password.\n\
         Choices are remembered in {INSTALL_CONF}.\n\n\
         Options:\n\
         \x20     --no-qemu              skip QEMU and OVMF (Cloud Hypervisor only)\n\
         \x20     --no-networking        skip Open vSwitch, glidex-netd and host settings\n\
         \x20     --no-services          don't install the systemd units, users and groups\n\
         \x20     --ovs-profile P        kernel (default) or dpdk (reserves hugepages and PMD cores)\n\
         \x20     --pmd-cpu-mask MASK    OVS-DPDK PMD CPU mask, hex (\"auto\" to clear)\n\
         \x20     --allow-ovs-restart    allow restarting ovs-vswitchd while it has bridges (also\n\
         \x20                            what turns DPDK off when going back to the kernel profile)\n\
         \x20     --release-hugepages    kernel profile: give back the hugepages an earlier dpdk\n\
         \x20                            profile reserved (kept by default)\n\
         \x20     --vm-hugepages 1G=NODE:COUNT[,NODE:COUNT...]  reserve 1 GiB pages for VMs on\n\
         \x20                            these NUMA nodes at boot (a GRUB drop-in; takes effect\n\
         \x20                            at the next reboot, which is yours to do)\n\
         \x20     --vm-hugepages none    stop reserving them, from the next reboot\n\
         \x20     --gxctl-default-url URL  the server a bare `gxctl auth login` offers on this host\n\
         \x20                            (/etc/glidex/gxctl.json; not saved for re-runs)\n\
         \x20     --no-ovn               skip OVN (cluster networks need it; default: installed,\n\
         \x20                            its services off until the host is in a cluster)\n\
         \x20     --with-pylon           install the Pylon hypervisor and pylond, release {PYLON_VERSION}\n\
         \x20                            (x86_64; checksums verified; spec/30-pylon.md)\n\
         \x20     --no-pylon             stop installing and updating them, and stop and disable\n\
         \x20                            glidex-pylond; binaries kept (--remove-pylon on\n\
         \x20                            uninstall deletes them)\n\
         \x20     --pylon-from DIR       this run only: install DIR/pylon (or DIR/cloud-hypervisor)\n\
         \x20                            and DIR/pylond, a local Pylon build, instead\n\
         \x20     --qemu, --networking, --services   undo an earlier --no-*\n\
         \x20     --tailscale-cert       serve the web UI with this node's Tailscale certificate\n\
         \x20                            (lets glidex-ui fetch it from tailscaled; its ts.net\n\
         \x20                            name becomes public in Certificate Transparency logs)\n\
         \x20     --no-tailscale-cert    stop doing so (default: asked once when interactive)\n\
         \x20     --datastore NAME=PATH  register PATH (under /srv/glidex, mounted on every node:\n\
         \x20                            NFS, CephFS) as shared datastore NAME (default: an\n\
         \x20                            interactive run offers each such mount once)\n\
         \x20     --local-datastore NAME=PATH  register PATH as a datastore each node has its own of\n\
         \x20     --datastore-default    make the first of them the default for new disks\n\
         \x20     --stord-allow-vg VG    let glidex-stord make LVM-thin volumes in volume group VG\n\
         \x20                            (added to /etc/glidex/stord.json; the VG and its thin\n\
         \x20                            pool are yours to make: spec/24-storage.md §11.1)\n\
         \x20     --vfio-devices LIST    bind these to vfio-pci at every boot, before any VM starts:\n\
         \x20                            pools (the cluster's, this host's control-plane.json, or a\n\
         \x20                            discovered one: amd-7551) or PCI addresses, comma-separated;\n\
         \x20                            never what pci.exclude keeps\n\
         \x20     --sriov PF=N           give physical function PF N SR-IOV VFs at every boot\n\
         \x20     --no-vfio-devices      stop doing both at boot\n\
         \x20     --now                  also apply them now (never touches a device on vfio-pci)\n\
         \x20     --prebuilt             use the binaries already in target/release (and the\n\
         \x20                            built UI) instead of installing Rust and building\n\n\
         A host whose packages a provisioning tool manages (spec/05-installer.md):\n\
         \x20     --no-packages          install and upgrade no system packages: check them and\n\
         \x20                            stop before any change if one is missing\n\
         \x20     --packages             undo an earlier --no-packages\n\
         \x20     --assets DIR           take Cloud Hypervisor, its firmware and Pylon from DIR\n\
         \x20                            (release file names, checksums verified), not GitHub\n\
         \x20     glidex-install deps [--json] [--role server|agent|standalone] [options]\n\
         \x20                            list what an install with these options needs, and\n\
         \x20                            the pinned downloads; changes nothing\n\n\
         Joining a cluster (spec/14-clustering.md §5.2); the token comes from\n\
         `gxctl cluster join-token` on a server, read from a file (mode 0600)\n\
         or standard input, never from the command line:\n\
         \x20     --join SERVER:8842     join the cluster this server belongs to\n\
         \x20     --role ROLE            agent (default: VMs only) or server\n\
         \x20     --token-file FILE      read the token from FILE (default: stdin)\n\
         \x20     --advertise IP:PORT    the address other nodes use for this one\n\
         \x20     --tunnel-ip IP         OVN's tunnel address (default: the advertise IP)\n\
         \x20     --node-name NAME       default: this host's name\n\n\
         A standalone host with VMs brings them along (§5.9; nothing is committed until\n\
         an administrator approves the plan on a server, `gxctl node import`):\n\
         \x20     --import               with --join: import this host's resources\n\n\
         A repaired host, one whose certificate expired, or one with a new address\n\
         comes back as the same node (§5.7) with a token from `gxctl node rejoin-token`:\n\
         \x20     --rejoin SERVER:8842   rejoin as the same node (--token-file, --node-id ID,\n\
         \x20                            --advertise IP:PORT and --tunnel-ip IP for a new address)\n\
         A host whose node a server removed leaves the cluster (§5.5):\n\
         \x20     --leave                go back to a standalone host (once a server\n\
         \x20                            confirms the removal; works offline)\n\
         \x20     --leave --keep-resources --offline   leave with this host's VMs when no\n\
         \x20                            server can be reached (§5.8.3)"
    );
}

fn print_plan(opts: &Options, platform: &Platform) {
    let on = |b: bool| if b { "yes".green() } else { "no".yellow() };
    println!();
    println!("{}", "Installing / updating:".cyan().bold());
    match (opts.packages, opts.prebuilt) {
        (false, _) => println!("  - System packages: checked only, none installed (--no-packages)"),
        (true, true) => println!("  - System packages (disk and cloud-init tools)"),
        (true, false) => println!(
            "  - System packages (build tools, OpenSSL headers, disk and cloud-init tools)"
        ),
    }
    if !opts.prebuilt {
        println!(
            "  - Rust (rustup {} if missing), Bun {} (checksums verified)",
            RUSTUP_VERSION, BUN_VERSION
        );
    }
    println!(
        "  - Cloud-Hypervisor ({}) and its UEFI firmware ({}) (checksums verified){}",
        cloud_hypervisor_release(platform),
        EDK2_FIRMWARE_VERSION,
        opts.assets
            .as_ref()
            .map(|d| format!(", from {}", d.display()))
            .unwrap_or_default()
    );
    println!(
        "  - glidex binaries in {}, web UI in {}",
        BIN_DIR, UI_ASSET_DIR
    );
    println!("  - QEMU + OVMF: {}", on(opts.qemu));
    println!(
        "  - OVN for cluster networks (services off until clustered): {}",
        on(opts.networking && opts.ovn)
    );
    println!(
        "  - VM networking (Open vSwitch {}, glidex-netd): {}",
        opts.ovs_profile.name(),
        on(opts.networking)
    );
    println!(
        "  - systemd units (control plane as '{}', web UI as '{}', glidex-authd), groups {} and {}: {}",
        SERVICE_USER,
        UI_USER,
        USERS_GROUP,
        ADMIN_GROUP,
        on(opts.services)
    );
    match &opts.pylon_from {
        Some(dir) => println!("  - Pylon and pylond from {}", dir.display()),
        None => println!(
            "  - Pylon {} and pylond (checksums verified): {}",
            PYLON_VERSION,
            on(opts.with_pylon == Some(true))
        ),
    }
    if opts.services {
        println!(
            "  - web UI with this node's Tailscale certificate: {}",
            on(opts.tailscale_cert == Some(true))
        );
    }
    println!();
}

/// The opt-in question (spec/21-tailscale-tls.md §4.6), default no.
fn ask_tailscale_cert(domain: &str) -> bool {
    println!();
    println!(
        "This host is on a Tailscale tailnet with HTTPS certificates ({}).",
        domain.cyan()
    );
    println!(
        "The web UI can serve its Tailscale certificate, trusted by browsers at https://{}:5173.",
        domain
    );
    println!(
        "Its name then becomes public in Certificate Transparency logs, and tailscaled is\n\
         restarted once to let glidex-ui fetch the certificate (the tailnet drops for a few seconds)."
    );
    confirm_yn("Use the Tailscale certificate?", false).unwrap_or(false)
}

fn section(title: &str) {
    println!();
    println!("{} {} {}", "===".cyan(), title.cyan().bold(), "===".cyan());
}

// --- Prompting (uninstall only) ---

fn prompt_line(msg: &str) -> Result<String> {
    print!("{}", msg);
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn confirm_yn(msg: &str, default_yes: bool) -> Result<bool> {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    let input = prompt_line(&format!("{} {} ", msg, hint))?;
    if input.is_empty() {
        return Ok(default_yes);
    }
    Ok(matches!(input.to_lowercase().as_str(), "y" | "yes"))
}

// --- Command helpers ---

fn command_exists(cmd: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {}", cmd))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run(cmd: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(cmd)
        .args(args)
        .status()
        .with_context(|| format!("Failed to spawn {}", cmd))?;
    if !status.success() {
        bail!("{} {:?} exited with {}", cmd, args, status);
    }
    Ok(())
}

fn run_in(cmd: &str, args: &[&str], cwd: &Path) -> Result<()> {
    let status = Command::new(cmd)
        .args(args)
        .current_dir(cwd)
        .status()
        .with_context(|| format!("Failed to spawn {}", cmd))?;
    if !status.success() {
        bail!("{} {:?} exited with {}", cmd, args, status);
    }
    Ok(())
}

fn run_capture(cmd: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("Failed to spawn {}", cmd))?;
    if !output.status.success() {
        bail!(
            "{} {:?} failed: {}",
            cmd,
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Exit status only, output discarded.
fn succeeds(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn download(url: &str, dest: &Path) -> Result<()> {
    if !command_exists("curl") {
        bail!("curl is required to download {}", url);
    }
    let status = Command::new("curl")
        .args(["-fSL", "--progress-bar", "-o"])
        .arg(dest)
        .arg(url)
        .status()
        .context("Failed to invoke curl")?;
    if !status.success() {
        bail!("Failed to download {}", url);
    }
    Ok(())
}

/// Download `url` to `dest` and check its sha256; on a mismatch the file
/// is deleted and the install stops (never run or install an unverified
/// download).
fn download_verified(url: &str, dest: &Path, sha256: &str) -> Result<()> {
    println!("Downloading {}", url);
    download(url, dest)?;
    let actual = file_sha256(dest)?;
    if actual != sha256 {
        let _ = fs::remove_file(dest);
        bail!(
            "Checksum mismatch for {}: expected {}, got {}. The download was deleted; \
             check your network (proxy, captive portal) and re-run, or report it if it persists.",
            url,
            sha256,
            actual
        );
    }
    Ok(())
}

/// A pinned release file: its release asset name (the file name `--assets
/// DIR` holds), where it is downloaded from, and its sha256.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PinnedAsset {
    name: &'static str,
    url: String,
    sha256: &'static str,
}

fn cloud_hypervisor_pin(platform: &Platform) -> PinnedAsset {
    let (name, sha256) = cloud_hypervisor_asset(platform);
    if platform.arch != "x86_64" {
        return pylon_pin(name, sha256);
    }
    PinnedAsset {
        name,
        url: format!(
            "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/{CLOUD_HYPERVISOR_VERSION}/{name}"
        ),
        sha256,
    }
}

fn firmware_pin(platform: &Platform) -> PinnedAsset {
    let (name, sha256) = firmware_asset(platform);
    PinnedAsset {
        name,
        url: format!(
            "https://github.com/cloud-hypervisor/edk2/releases/download/{EDK2_FIRMWARE_VERSION}/{name}"
        ),
        sha256,
    }
}

fn pylon_pin(name: &'static str, sha256: &'static str) -> PinnedAsset {
    PinnedAsset {
        name,
        url: format!("https://github.com/CMKL-APEX/pylon/releases/download/{PYLON_VERSION}/{name}"),
        sha256,
    }
}

/// The pinned downloads an install with `opts` needs (D1, D4): Cloud
/// Hypervisor and its firmware, and the Pylon release with `--with-pylon`
/// (not with `--pylon-from`, a local build).
/// `--with-pylon` takes Pylon's `pylon` and `pylond`, which Glidex installs
/// on x86_64 only (30-pylon.md P25): elsewhere
/// both `deps` and an install refuse it up front, so a bundle built from
/// `deps` can't lack files the install then wants.
fn check_pylon_arch(opts: &Options, platform: &Platform) -> Result<()> {
    if opts.with_pylon == Some(true) && opts.pylon_from.is_none() && platform.arch != "x86_64" {
        bail!(
            "--with-pylon: Glidex installs Pylon's pylon and pylond on x86_64 only (aarch64 VMs aren't elastic); on {} leave it out, or build Pylon and use --pylon-from DIR. Cloud Hypervisor VMs there run on Pylon {}'s VMM without it",
            platform.arch,
            PYLON_VERSION
        );
    }
    Ok(())
}

fn pinned_assets(opts: &Options, platform: &Platform) -> Vec<PinnedAsset> {
    let mut pins = vec![cloud_hypervisor_pin(platform), firmware_pin(platform)];
    if opts.with_pylon == Some(true) && opts.pylon_from.is_none() && platform.arch == "x86_64" {
        pins.extend(PYLON_ASSETS.iter().map(|(n, _, _, h)| pylon_pin(n, h)));
    }
    pins
}

/// `DIR/<name>`, checked against its sha256.
fn asset_in(dir: &Path, a: &PinnedAsset) -> Result<PathBuf> {
    let path = dir.join(a.name);
    if !path.is_file() {
        bail!(
            "--assets: {} is missing ({} {})",
            path.display(),
            a.url,
            a.sha256
        );
    }
    let actual = file_sha256(&path)?;
    if actual != a.sha256 {
        bail!(
            "--assets: {} has sha256 {actual}, not {} ({})",
            path.display(),
            a.sha256,
            a.url
        );
    }
    Ok(path)
}

/// With `--assets DIR`, check every pinned file there before anything
/// changes, so a missing one doesn't stop the install half way.
fn check_assets(opts: &Options, platform: &Platform) -> Result<()> {
    let Some(dir) = &opts.assets else {
        return Ok(());
    };
    for a in pinned_assets(opts, platform) {
        asset_in(dir, &a)?;
    }
    Ok(())
}

/// Put pinned file `a` at `dest`: from `assets` (`--assets DIR`) or
/// downloaded, checked against its sha256 either way. No download when a
/// directory is given: the host may have no internet access.
fn fetch_pinned(assets: Option<&Path>, a: &PinnedAsset, dest: &Path) -> Result<()> {
    let Some(dir) = assets else {
        return download_verified(&a.url, dest, a.sha256);
    };
    let src = asset_in(dir, a)?;
    println!("Copying {}", src.display());
    fs::copy(&src, dest).with_context(|| format!("copying {}", src.display()))?;
    Ok(())
}

// --- Privilege ---

static SUDO_READY: AtomicBool = AtomicBool::new(false);

/// Ask for the sudo password the first time something needs root, then keep
/// the credentials fresh so a long build doesn't make sudo ask again (or
/// time out a command waiting for the password).
fn ensure_sudo() -> Result<()> {
    if is_root() || SUDO_READY.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    // Passwordless sudo needs no prompt. `sudo -v` would still ask when
    // sudoers also has a rule that needs a password (verifypw=all), which
    // fails without a terminal.
    if Command::new("sudo")
        .args(["-n", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Ok(());
    }
    println!(
        "{}",
        "Administrator access (sudo) is needed for system changes.".yellow()
    );
    if let Err(e) = run("sudo", &["-v"]) {
        SUDO_READY.store(false, Ordering::SeqCst);
        return Err(e);
    }
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
            let _ = Command::new("sudo")
                .args(["-n", "-v"])
                .stderr(Stdio::null())
                .status();
        }
    });
    Ok(())
}

/// Run a command as root (through sudo when not root).
fn sudo(args: &[String]) -> Result<()> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    if is_root() {
        run(refs[0], &refs[1..])
    } else {
        ensure_sudo()?;
        run("sudo", &refs)
    }
}

/// A command's output, run as root; `None` if it failed.
fn run_capture_sudo(args: &[&str]) -> Option<String> {
    if is_root() {
        run_capture(args[0], &args[1..]).ok()
    } else {
        ensure_sudo().ok()?;
        run_capture("sudo", args).ok()
    }
}

fn argv(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// Write a root-owned 0644 file (through sudo when not root).
fn sudo_write(path: &str, contents: &str) -> Result<()> {
    let tmp = tempfile::NamedTempFile::new()?;
    fs::write(tmp.path(), contents)?;
    sudo(&argv(&[
        "install",
        "-D",
        "-m",
        "0644",
        &tmp.path().to_string_lossy(),
        path,
    ]))
}

/// Whether `dst` already has `src`'s contents.
fn same_file(src: &Path, dst: &Path) -> bool {
    match (fs::read(src), fs::read(dst)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Install `src` as root-owned `dst` with `mode` unless it is already
/// identical. Returns whether it changed.
fn install_if_changed(src: &Path, dst: &str, mode: &str) -> Result<bool> {
    if same_file(src, Path::new(dst)) {
        return Ok(false);
    }
    sudo(&argv(&[
        "install",
        "-D",
        "-m",
        mode,
        "-o",
        "root",
        "-g",
        "root",
        &src.to_string_lossy(),
        dst,
    ]))?;
    Ok(true)
}

/// `install_if_changed` for generated text.
fn write_if_changed(dst: &str, contents: &str) -> Result<bool> {
    if fs::read_to_string(dst).ok().as_deref() == Some(contents) {
        return Ok(false);
    }
    sudo_write(dst, contents)?;
    Ok(true)
}

/// The user who ran the installer (through sudo too), unless that's root.
fn invoking_user() -> Option<String> {
    env::var("SUDO_USER")
        .or_else(|_| env::var("USER"))
        .ok()
        .filter(|u| !u.is_empty() && u != "root")
}

fn invoking_user_home(user: &Option<String>) -> Result<PathBuf> {
    match user {
        Some(u) => run_capture("getent", &["passwd", u])
            .ok()
            .and_then(|l| l.trim().split(':').nth(5).map(PathBuf::from))
            .or_else(dirs::home_dir)
            .context("could not determine your home directory"),
        None => dirs::home_dir().context("could not determine the home directory"),
    }
}

// --- System packages ---

/// How to tell a dependency is already there.
#[derive(Debug, Clone, Copy)]
enum Probe {
    /// On PATH (or in an sbin directory).
    Cmd(&'static str),
    /// `pkg-config --exists`.
    PkgConfig(&'static str),
    /// Any of these files exists.
    AnyFile(&'static [&'static str]),
}

/// A system dependency and its package for apt, dnf/yum and pacman.
#[derive(Debug, Clone, Copy)]
struct Dep {
    probe: Probe,
    packages: [&'static str; 3],
    /// Needed to build glidex, not to run it: not with `--prebuilt`.
    build: bool,
    /// The oldest version glidex works with, for a provisioning tool to
    /// enforce (spec/05-installer.md D7). No dependency has one yet.
    min_version: Option<&'static str>,
}

const fn dep(probe: Probe, packages: [&'static str; 3]) -> Dep {
    Dep {
        probe,
        packages,
        build: false,
        min_version: None,
    }
}

const fn build_dep(probe: Probe, packages: [&'static str; 3]) -> Dep {
    Dep {
        build: true,
        ..dep(probe, packages)
    }
}

/// Build tools: unzip for bun's installer, pkg-config and the OpenSSL
/// headers for `openssl-sys`, clang. Not with `--prebuilt` (D3).
const BUILD_DEPS: &[Dep] = &[
    build_dep(Probe::Cmd("unzip"), ["unzip", "unzip", "unzip"]),
    build_dep(
        Probe::PkgConfig("openssl"),
        ["libssl-dev", "openssl-devel", "openssl"],
    ),
    build_dep(
        Probe::Cmd("pkg-config"),
        ["pkg-config", "pkgconfig", "pkgconf"],
    ),
    build_dep(Probe::Cmd("clang"), ["clang", "clang", "clang"]),
];

/// curl (the installer's downloads), the cloud-init seed tools, and the
/// tools the image and disk module shells out to (spec/10-images.md §9).
const RUNTIME_DEPS: &[Dep] = &[
    dep(Probe::Cmd("curl"), ["curl", "curl", "curl"]),
    dep(
        Probe::Cmd("mkdosfs"),
        ["dosfstools", "dosfstools", "dosfstools"],
    ),
    dep(Probe::Cmd("mcopy"), ["mtools", "mtools", "mtools"]),
    dep(
        Probe::Cmd("qemu-img"),
        ["qemu-utils", "qemu-img", "qemu-img"],
    ),
    dep(
        Probe::Cmd("qemu-io"),
        ["qemu-utils", "qemu-img", "qemu-img"],
    ),
    dep(Probe::Cmd("sgdisk"), ["gdisk", "gdisk", "gptfdisk"]),
    dep(
        Probe::Cmd("growpart"),
        [
            "cloud-guest-utils",
            "cloud-utils-growpart",
            "cloud-guest-utils",
        ],
    ),
];

/// The libraries the Pylon release's `pylond` links (libbpf, for
/// `scx_pylon`); the VMM needs only glibc.
const PYLON_DEPS: &[Dep] = &[
    dep(
        Probe::AnyFile(&[
            "/usr/lib/x86_64-linux-gnu/libelf.so.1",
            "/usr/lib64/libelf.so.1",
            "/usr/lib/libelf.so.1",
        ]),
        ["libelf1t64", "elfutils-libelf", "libelf"],
    ),
    dep(
        Probe::AnyFile(&[
            "/usr/lib/x86_64-linux-gnu/libz.so.1",
            "/usr/lib64/libz.so.1",
            "/usr/lib/libz.so.1",
        ]),
        ["zlib1g", "zlib", "zlib"],
    ),
    dep(
        Probe::AnyFile(&[
            "/usr/lib/x86_64-linux-gnu/libzstd.so.1",
            "/usr/lib64/libzstd.so.1",
            "/usr/lib/libzstd.so.1",
        ]),
        ["libzstd1", "libzstd", "zstd"],
    ),
];

/// Where distributions put OVMF (kept in step with the control plane's
/// `hypervisor::qemu::OVMF_CODE_CANDIDATES`).
const OVMF_CODE_PATHS: &[&str] = &[
    "/usr/share/OVMF/OVMF_CODE_4M.fd",
    "/usr/share/OVMF/OVMF_CODE.fd",
    "/usr/share/edk2/ovmf/OVMF_CODE.fd",
    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
    "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd",
];

/// QEMU and the OVMF UEFI firmware its cloud-image VMs boot from.
/// (`qemu-kvm` is no Debian/Ubuntu package any more.)
const QEMU_DEPS: &[Dep] = &[
    dep(
        Probe::Cmd("qemu-system-x86_64"),
        ["qemu-system-x86", "qemu-kvm", "qemu-base"],
    ),
    dep(
        Probe::AnyFile(OVMF_CODE_PATHS),
        ["ovmf", "edk2-ovmf", "edk2-ovmf"],
    ),
];

/// `setcap`, for cloud-hypervisor's CAP_NET_ADMIN (tap devices).
const NETWORKING_DEPS: &[Dep] = &[dep(
    Probe::Cmd("setcap"),
    ["libcap2-bin", "libcap", "libcap"],
)];

/// OVN (spec/14-clustering.md §10.1): every node runs `ovn-host`
/// (`ovn-controller`); a server also runs `ovn-central` (the databases and
/// northd). 26.03 or newer; Ubuntu 26.04 ships it.
const OVN_HOST_DEPS: &[Dep] = &[dep(
    Probe::Cmd("ovn-controller"),
    ["ovn-host", "ovn", "ovn-host"],
)];
const OVN_CENTRAL_DEPS: &[Dep] = &[dep(
    Probe::Cmd("ovn-northd"),
    ["ovn-central", "ovn-central", "ovn"],
)];
/// The `conntrack` tool: a gateway node meters external traffic from router
/// SNAT zones with it (spec/14-clustering.md §13.3).
const CONNTRACK_DEPS: &[Dep] = &[dep(
    Probe::Cmd("conntrack"),
    ["conntrack", "conntrack-tools", "conntrack-tools"],
)];

/// Open vSwitch and its helpers for the kernel profile, as `glidex-ovs`
/// installs them (`install::packages_for`). A hand install leaves them to
/// `glidex-ovs`; they are listed for `deps` and checked by `--no-packages`
/// (D1, D2).
const OVS_DEPS: &[Dep] = &[
    dep(
        Probe::Cmd("ovs-vswitchd"),
        ["openvswitch-switch", "openvswitch", "openvswitch"],
    ),
    dep(
        Probe::Cmd("dnsmasq"),
        ["dnsmasq-base", "dnsmasq", "dnsmasq"],
    ),
    dep(Probe::Cmd("nft"), ["nftables", "nftables", "nftables"]),
];
/// The DPDK build of ovs-vswitchd, for the dpdk profile.
const OVS_DPDK_DEPS: &[Dep] = &[dep(
    Probe::AnyFile(&["/usr/lib/openvswitch-switch-dpdk/ovs-vswitchd-dpdk"]),
    ["openvswitch-switch-dpdk", "openvswitch", "openvswitch"],
)];

/// What `deps` lists and `--no-packages` checks: `wanted_deps` and, with
/// networking, Open vSwitch for the profile.
fn checked_deps(opts: &Options, platform: &Platform, role: Option<&str>) -> Vec<Dep> {
    let mut deps = wanted_deps(opts, platform, role);
    if opts.networking {
        deps.extend_from_slice(OVS_DEPS);
        if opts.ovs_profile == OvsProfile::Dpdk {
            deps.extend_from_slice(OVS_DPDK_DEPS);
        }
    }
    deps
}

/// The systemd units the OVN packages bring. A Debian/Ubuntu install starts
/// them at once; on a host that isn't in a cluster they would only run empty
/// databases, so they are stopped until netd starts what a cluster needs
/// (`ensure_ovn_chassis`, `ensure_ovn_central`).
const OVN_UNITS: &[&str] = &[
    "ovn-host",
    "ovn-controller",
    "ovn-central",
    "ovn-northd",
    "ovn-ovsdb-server-nb",
    "ovn-ovsdb-server-sb",
];

/// The units to stop after this run installed OVN: only when OVN was just
/// installed (an OVN the admin had before is theirs) and the host is in no
/// cluster yet.
fn ovn_units_to_quiesce(just_installed: &[&str], in_cluster: bool) -> Vec<&'static str> {
    let ovn = just_installed.iter().any(|p| p.starts_with("ovn"));
    if !ovn || in_cluster {
        return Vec::new();
    }
    OVN_UNITS.to_vec()
}

/// `role`: the cluster role this host takes (`--join --role`) or already
/// has (a re-run on a member); `None` on a standalone host.
fn wanted_deps(opts: &Options, platform: &Platform, role: Option<&str>) -> Vec<Dep> {
    let mut deps = RUNTIME_DEPS.to_vec();
    if !opts.prebuilt {
        deps.extend_from_slice(BUILD_DEPS);
    }
    // OVN on every node (servers also run its databases), unless --no-ovn.
    if opts.networking && opts.ovn {
        deps.extend_from_slice(OVN_HOST_DEPS);
        if role.is_none_or(|r| r == "server") {
            deps.extend_from_slice(OVN_CENTRAL_DEPS);
        }
        deps.extend_from_slice(CONNTRACK_DEPS);
    }
    if opts.qemu && platform.arch == "x86_64" {
        deps.extend_from_slice(QEMU_DEPS);
    }
    if opts.networking {
        deps.extend_from_slice(NETWORKING_DEPS);
    }
    if (opts.with_pylon == Some(true) || opts.pylon_from.is_some()) && platform.arch == "x86_64" {
        deps.extend_from_slice(PYLON_DEPS);
    }
    deps
}

fn manager_column(manager: &str) -> usize {
    match manager {
        "apt-get" => 0,
        "pacman" => 2,
        _ => 1,
    }
}

/// Split dependencies into packages to install (dependency missing) and
/// packages to keep up to date (dependency present and installed from this
/// package; something installed another way is left alone).
fn package_plan(
    manager: &str,
    deps: &[Dep],
    present: impl Fn(&Probe) -> bool,
    installed: impl Fn(&str) -> bool,
) -> (Vec<&'static str>, Vec<&'static str>) {
    let col = manager_column(manager);
    let (mut missing, mut update) = (Vec::new(), Vec::new());
    for d in deps {
        let pkg = d.packages[col];
        let list = if !present(&d.probe) {
            &mut missing
        } else if installed(pkg) {
            &mut update
        } else {
            continue;
        };
        if !list.contains(&pkg) {
            list.push(pkg);
        }
    }
    update.retain(|p| !missing.contains(p));
    (missing, update)
}

/// `command -v`, or the sbin dirs that aren't on every user's PATH
/// (where `sgdisk` lives on Debian).
fn tool_present(cmd: &str) -> bool {
    command_exists(cmd)
        || ["/usr/sbin", "/sbin", "/usr/local/sbin"]
            .iter()
            .any(|d| Path::new(d).join(cmd).exists())
}

fn probe_present(p: &Probe) -> bool {
    match p {
        Probe::Cmd(c) => tool_present(c),
        Probe::PkgConfig(m) => {
            command_exists("pkg-config") && succeeds("pkg-config", &["--exists", m])
        }
        Probe::AnyFile(paths) => paths.iter().any(|p| Path::new(p).exists()),
    }
}

/// The first supported package manager on PATH.
fn package_manager() -> Option<&'static str> {
    ["apt-get", "dnf", "yum", "pacman"]
        .into_iter()
        .find(|m| command_exists(m))
}

fn package_installed(manager: &str, pkg: &str) -> bool {
    match manager {
        "apt-get" => run_capture("dpkg-query", &["-W", "-f=${Status}", pkg])
            .is_ok_and(|s| s.contains("install ok installed")),
        "pacman" => succeeds("pacman", &["-Q", pkg]),
        _ => succeeds("rpm", &["-q", "--quiet", pkg]),
    }
}

/// Whether any of `pkgs` has a newer version in the package lists, checked
/// without root (apt's lists are as fresh as the system's apt timers keep
/// them). An unanswerable check counts as "maybe": update.
fn packages_upgradable(manager: &str, pkgs: &[&str]) -> bool {
    if pkgs.is_empty() {
        return false;
    }
    match manager {
        "apt-get" => {
            let mut args = vec!["-s", "-q", "install"];
            args.extend(pkgs);
            run_capture("apt-get", &args)
                .map_or(true, |out| out.lines().any(|l| l.starts_with("Inst ")))
        }
        "pacman" => {
            let mut args = vec!["-Qu"];
            args.extend(pkgs);
            run_capture("pacman", &args).is_ok_and(|out| !out.trim().is_empty())
        }
        // dnf/yum check-update: 100 = updates available, 0 = none.
        m => {
            let mut args = vec!["-q", "check-update"];
            args.extend(pkgs);
            Command::new(m)
                .args(&args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_or(true, |s| s.code() != Some(0))
        }
    }
}

/// Root commands that install `missing` and upgrade `update`.
fn package_commands(manager: &str, missing: &[&str], update: &[&str]) -> Vec<Vec<String>> {
    let with = |base: &[&str], pkgs: &[&str]| {
        let mut v = argv(base);
        v.extend(pkgs.iter().map(|p| p.to_string()));
        v
    };
    let all: Vec<&str> = missing.iter().chain(update).copied().collect();
    if all.is_empty() {
        return vec![];
    }
    match manager {
        // needrestart, from its apt hook, would otherwise restart every
        // service using an upgraded library: Open vSwitch, OVN's databases
        // and the units of running VMs (a QEMU VM was stopped this way).
        "apt-get" => vec![
            argv(&["apt-get", "update"]),
            with(
                &[
                    "env",
                    "DEBIAN_FRONTEND=noninteractive",
                    "NEEDRESTART_MODE=l",
                    "apt-get",
                    "install",
                    "-y",
                ],
                &all,
            ),
        ],
        "pacman" => vec![with(&["pacman", "-S", "--needed", "--noconfirm"], &all)],
        m => {
            let mut cmds = Vec::new();
            if !missing.is_empty() {
                cmds.push(with(&[m, "install", "-y"], missing));
            }
            if !update.is_empty() {
                cmds.push(with(&[m, "upgrade", "-y"], update));
            }
            cmds
        }
    }
}

/// `glidex-install deps [--json] [--role server|agent|standalone] [options]`
/// (spec/05-installer.md D1): what an install with these options (and
/// `install.conf`) needs. Changes nothing and never asks for sudo.
fn deps_main(args: &[String]) -> Result<()> {
    let mut json = false;
    let mut role: Option<String> = None;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => json = true,
            "--role" => {
                let r = it.next().context("--role needs a value")?;
                if !["server", "agent", "standalone"].contains(&r.as_str()) {
                    bail!("--role is server, agent or standalone");
                }
                role = Some(r.clone());
            }
            _ => rest.push(a.clone()),
        }
    }
    let saved = fs::read_to_string(INSTALL_CONF).ok();
    let opts = Options::parse(saved.as_deref(), &rest)?;
    let platform = detect_platform()?;
    check_pylon_arch(&opts, &platform)?;
    // A member's identity, when readable without root.
    let role = role
        .or_else(|| opts.join.as_ref().map(|j| j.role.clone()))
        .or_else(|| {
            let path = format!("{}/identity.json", ovn_match::CLUSTER_DIR);
            let v: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
            v["role"].as_str().map(str::to_string)
        })
        .filter(|r| r != "standalone");
    let report = deps_report(&opts, &platform, role.as_deref(), package_manager());
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    for d in report["dependencies"].as_array().into_iter().flatten() {
        println!(
            "{:<24} {:<8} {}",
            d["package"]
                .as_str()
                .or(d["packages"]["apt"].as_str())
                .unwrap_or_default(),
            d["purpose"].as_str().unwrap_or_default(),
            d["check"].as_str().unwrap_or_default()
        );
    }
    println!("\nPinned downloads (sha256):");
    for a in report["downloads"].as_array().into_iter().flatten() {
        println!(
            "  {}  {}",
            a["sha256"].as_str().unwrap_or_default(),
            a["url"].as_str().unwrap_or_default()
        );
    }
    Ok(())
}

/// `deps --json`'s document. Fields are added, never renamed (`version`).
fn deps_report(
    opts: &Options,
    platform: &Platform,
    role: Option<&str>,
    manager: Option<&str>,
) -> serde_json::Value {
    use serde_json::json;
    let dependencies: Vec<_> = checked_deps(opts, platform, role)
        .iter()
        .map(|d| {
            let probe = match d.probe {
                Probe::Cmd(c) => json!({ "command": c }),
                Probe::PkgConfig(m) => json!({ "pkg_config": m }),
                Probe::AnyFile(f) => json!({ "any_file": f }),
            };
            json!({
                "package": manager.map(|m| d.packages[manager_column(m)]),
                "packages": {
                    "apt": d.packages[0],
                    "dnf": d.packages[1],
                    "pacman": d.packages[2],
                },
                "probe": probe,
                "check": probe_text(&d.probe),
                "purpose": if d.build { "build" } else { "runtime" },
                "min_version": d.min_version,
            })
        })
        .collect();
    let downloads: Vec<_> = pinned_assets(opts, platform)
        .into_iter()
        .map(|a| json!({ "name": a.name, "url": a.url, "sha256": a.sha256 }))
        .collect();
    json!({
        "version": 1,
        "platform": { "os": platform.os, "arch": platform.arch },
        "role": role.unwrap_or("standalone"),
        "package_manager": manager,
        "options": {
            "prebuilt": opts.prebuilt,
            "qemu": opts.qemu,
            "networking": opts.networking,
            "ovn": opts.networking && opts.ovn,
            "ovs_profile": opts.ovs_profile.name(),
            "with_pylon": opts.with_pylon == Some(true) && opts.pylon_from.is_none(),
        },
        "dependencies": dependencies,
        "downloads": downloads,
    })
}

/// How `p` is checked, for people and for `deps`.
fn probe_text(p: &Probe) -> String {
    match p {
        Probe::Cmd(c) => format!("command {c}"),
        Probe::PkgConfig(m) => format!("pkg-config module {m}"),
        Probe::AnyFile(files) => format!("one of {}", files.join(", ")),
    }
}

/// One line per missing dependency: its package for `manager` (apt's
/// without one) and how it was checked (D2).
fn missing_report(
    deps: &[Dep],
    manager: Option<&str>,
    present: impl Fn(&Probe) -> bool,
) -> Vec<String> {
    let col = manager.map_or(0, manager_column);
    let mut lines: Vec<String> = Vec::new();
    for d in deps.iter().filter(|d| !present(&d.probe)) {
        let line = format!("  {} ({})", d.packages[col], probe_text(&d.probe));
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines
}

fn install_system_packages(opts: &Options, platform: &Platform) -> Result<()> {
    section("System packages");
    let member = cluster_identity();
    let role = opts.join.as_ref().map(|j| j.role.clone()).or_else(|| {
        member
            .as_ref()
            .and_then(|m| m["role"].as_str().map(str::to_string))
    });
    if !opts.packages {
        let deps = checked_deps(opts, platform, role.as_deref());
        let missing = missing_report(&deps, package_manager(), probe_present);
        if missing.is_empty() {
            println!(
                "{}",
                "Every dependency is present (--no-packages: none installed or upgraded).".green()
            );
            return Ok(());
        }
        bail!(
            "--no-packages: these are missing; install them, then re-run (nothing was changed):\n{}",
            missing.join("\n")
        );
    }
    let deps = wanted_deps(opts, platform, role.as_deref());
    let Some(manager) = package_manager() else {
        let missing: Vec<String> = deps
            .iter()
            .filter(|d| !probe_present(&d.probe))
            .map(|d| d.packages[0].to_string())
            .collect();
        if missing.is_empty() {
            println!(
                "{}",
                "All dependencies are present (no supported package manager to update them)."
                    .green()
            );
            return Ok(());
        }
        bail!(
            "Could not detect a package manager; please install: {}",
            missing.join(", ")
        );
    };
    if opts.qemu && platform.arch != "x86_64" {
        println!(
            "{} QEMU support is x86_64 only; skipping QEMU.",
            "Note:".yellow()
        );
    }
    let (missing, installed) = package_plan(manager, &deps, probe_present, |p| {
        package_installed(manager, p)
    });
    let update: Vec<&str> = if packages_upgradable(manager, &installed) {
        installed
    } else {
        vec![]
    };
    if missing.is_empty() && update.is_empty() {
        println!(
            "{}",
            "System packages are installed and up to date.".green()
        );
        return Ok(());
    }
    if !missing.is_empty() {
        println!("{} {}", "Installing:".yellow(), missing.join(" "));
    }
    if !update.is_empty() {
        println!("{} {}", "Updating:".yellow(), update.join(" "));
    }
    for cmd in package_commands(manager, &missing, &update) {
        sudo(&cmd)?;
    }
    // Read as root: the cluster directory is the service user's.
    let in_cluster = member.is_some();
    let quiet = ovn_units_to_quiesce(&missing, in_cluster);
    if !quiet.is_empty() {
        // Units a distribution doesn't have are skipped: disable each on its own.
        for unit in &quiet {
            let _ = sudo(&argv(&["systemctl", "disable", "--now", unit]));
        }
        // ovn-controller made br-int when the package started it. Empty, it is
        // only in the way (the OVS setup below won't restart OVS while a bridge
        // exists); a cluster makes it again (ensure_ovn_chassis). Without
        // waiting for ovs-vswitchd: it may not be running yet, and the
        // database row is what's in the way.
        let ports = run_capture_sudo(&["ovs-vsctl", "--timeout=10", "list-ports", "br-int"]);
        if ports.as_deref().is_some_and(|p| p.trim().is_empty()) {
            let _ = sudo(&argv(&[
                "ovs-vsctl",
                "--timeout=10",
                "--no-wait",
                "--if-exists",
                "del-br",
                "br-int",
            ]));
        }
        println!(
            "{} OVN is installed with its services off; a cluster turns on what it needs.",
            "Note:".yellow()
        );
    }
    Ok(())
}

// --- Toolchains ---

/// rustup-init's target triple and its sha256 for `RUSTUP_VERSION`.
fn rustup_asset(platform: &Platform) -> (&'static str, &'static str) {
    if platform.arch == "x86_64" {
        (
            "x86_64-unknown-linux-gnu",
            "dda7234360b7f578ca8b0ddcb80145646fa61a67c1720a5abc7051b35c9fcb71",
        )
    } else {
        (
            "aarch64-unknown-linux-gnu",
            "15f6e4ce9f583b929c996c91562bad6d4454f3281de858b02cdfdef615fac433",
        )
    }
}

fn rustup_url(platform: &Platform) -> String {
    format!(
        "https://static.rust-lang.org/rustup/archive/{}/{}/rustup-init",
        RUSTUP_VERSION,
        rustup_asset(platform).0
    )
}

/// The static VMM for Cloud Hypervisor VMs and its sha256: Cloud
/// Hypervisor's `CLOUD_HYPERVISOR_VERSION` on x86_64, Pylon's
/// `PYLON_VMM_AARCH64` elsewhere.
fn cloud_hypervisor_asset(platform: &Platform) -> (&'static str, &'static str) {
    if platform.arch == "x86_64" {
        (
            "cloud-hypervisor-static",
            "ce7133bf535ed5a4e2a63ea1f26025445a5b1241f73ddfb81ff2fbcb2e803a59",
        )
    } else {
        PYLON_VMM_AARCH64
    }
}

/// Where `cloud_hypervisor_pin` comes from, for the node's record
/// (32-live-migration.md decision 28).
fn cloud_hypervisor_vmm(platform: &Platform) -> glidex_hv_client::vmm::Vmm {
    let (source, release) = if platform.arch == "x86_64" {
        ("cloud-hypervisor", CLOUD_HYPERVISOR_VERSION)
    } else {
        ("pylon", PYLON_VERSION)
    };
    glidex_hv_client::vmm::Vmm {
        source: source.into(),
        release: release.into(),
    }
}

/// The record of the installed VMM: what `vmm` is and the binary's
/// sha256 as installed, which the control plane checks it against.
fn vmm_record(target: &str, vmm: glidex_hv_client::vmm::Vmm, sha256: String) -> String {
    let r = glidex_hv_client::vmm::VmmRecord {
        path: target.into(),
        vmm,
        sha256,
    };
    let mut s = serde_json::to_string_pretty(&r).expect("a record serializes");
    s.push('\n');
    s
}

/// What `cloud_hypervisor_pin` installs, for messages.
fn cloud_hypervisor_release(platform: &Platform) -> String {
    if platform.arch == "x86_64" {
        CLOUD_HYPERVISOR_VERSION.to_string()
    } else {
        format!("Pylon {PYLON_VERSION}")
    }
}

fn bun_asset(platform: &Platform) -> (&'static str, &'static str) {
    if platform.arch == "x86_64" {
        (
            "bun-linux-x64",
            "36368faef7527875d5ffa52e53cd48021741f2a83eb6208a8dd64068d422a913",
        )
    } else {
        (
            "bun-linux-aarch64",
            "54328bbc2d9c8e0c9f892c544d66c57a83b84139e34909e5ee81758f1ac8fda7",
        )
    }
}

fn bun_url(platform: &Platform) -> String {
    format!(
        "https://github.com/oven-sh/bun/releases/download/bun-v{}/{}.zip",
        BUN_VERSION,
        bun_asset(platform).0
    )
}

/// `1.4.2` → (1, 4, 2); anything after the numbers (`-canary…`) is ignored.
fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut parts = v.trim().trim_start_matches('v').split('.').map(|p| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u64>()
            .ok()
    });
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

/// Rust via rustup, kept on the latest stable. Returns the cargo to build with.
fn install_rust(platform: &Platform) -> Result<String> {
    section("Rust");
    let home_cargo = dirs::home_dir()
        .map(|h| h.join(".cargo/bin"))
        .unwrap_or_default();
    if !command_exists("rustc") && !home_cargo.join("rustc").exists() {
        println!(
            "{} {}",
            "Rust not found; installing rustup".yellow(),
            RUSTUP_VERSION
        );
        // A pinned, checksummed rustup-init instead of `curl … | sh`.
        let tmp = TempDir::new()?;
        let init = tmp.path().join("rustup-init");
        download_verified(&rustup_url(platform), &init, rustup_asset(platform).1)?;
        run("chmod", &["0755", &init.to_string_lossy()])?;
        run(
            &init.to_string_lossy(),
            &["-y", "--default-toolchain", "stable"],
        )?;
    }
    let rustup = if command_exists("rustup") {
        "rustup".to_string()
    } else {
        home_cargo.join("rustup").to_string_lossy().into_owned()
    };
    if Path::new(&rustup).exists() || command_exists(&rustup) {
        // Also updates rustup itself, unless it came from a distro package.
        if let Err(e) = run(&rustup, &["update", "stable"]) {
            println!("{} could not update Rust: {:#}", "Note:".yellow(), e);
        }
    } else {
        println!(
            "{} Rust is not managed by rustup here; update it with your package manager.",
            "Note:".yellow()
        );
    }
    let cargo = if command_exists("cargo") {
        "cargo".to_string()
    } else {
        home_cargo.join("cargo").to_string_lossy().into_owned()
    };
    let version = run_capture(&cargo, &["--version"]).unwrap_or_default();
    println!("{} {}", "Rust:".green(), version.trim());
    Ok(cargo)
}

/// What to do about Bun, given the version in ~/.bun (if any) and whether
/// another bun is on PATH.
#[derive(Debug, PartialEq, Eq)]
enum BunAction {
    /// Install (or upgrade to) the pinned release in ~/.bun.
    Install,
    /// ~/.bun has the pinned version or a newer one.
    Keep,
    /// A bun from elsewhere (distro, npm, …): left to whoever installed it.
    Foreign,
}

fn bun_action(home_version: Option<&str>, on_path: bool) -> BunAction {
    match home_version {
        Some(v) => match (parse_version(v), parse_version(BUN_VERSION)) {
            (Some(have), Some(want)) if have >= want => BunAction::Keep,
            _ => BunAction::Install,
        },
        None if on_path => BunAction::Foreign,
        None => BunAction::Install,
    }
}

/// Put the pinned, verified Bun release in `~/.bun/bin` (where bun.sh's
/// installer puts it, so earlier installs are upgraded in place).
fn install_bun_release(platform: &Platform, home_bun: &Path) -> Result<()> {
    let (asset, sha256) = bun_asset(platform);
    let tmp = TempDir::new()?;
    let zip = tmp.path().join(format!("{}.zip", asset));
    download_verified(&bun_url(platform), &zip, sha256)?;
    run(
        "unzip",
        &[
            "-q",
            "-o",
            &zip.to_string_lossy(),
            "-d",
            &tmp.path().to_string_lossy(),
        ],
    )?;
    let bin_dir = home_bun.parent().context("bun path has no parent")?;
    fs::create_dir_all(bin_dir)?;
    // Replace by rename, so a running bun keeps its file.
    let staged = bin_dir.join(".bun.new");
    fs::copy(tmp.path().join(asset).join("bun"), &staged)?;
    run("chmod", &["0755", &staged.to_string_lossy()])?;
    fs::rename(&staged, home_bun)?;
    let bunx = bin_dir.join("bunx");
    if fs::symlink_metadata(&bunx).is_err() {
        std::os::unix::fs::symlink("bun", &bunx)?;
    }
    Ok(())
}

/// Bun (builds the UI): the pinned release (or newer) in ~/.bun. Returns
/// the bun to run.
fn install_bun(platform: &Platform) -> Result<String> {
    section("Bun");
    let home_bun = dirs::home_dir()
        .map(|h| h.join(".bun/bin/bun"))
        .unwrap_or_default();
    let home_version = home_bun
        .exists()
        .then(|| run_capture(&home_bun.to_string_lossy(), &["--version"]).unwrap_or_default());
    match bun_action(home_version.as_deref(), command_exists("bun")) {
        BunAction::Install => {
            println!("{} {}", "Installing Bun".yellow(), BUN_VERSION);
            install_bun_release(platform, &home_bun)?;
        }
        BunAction::Keep => {}
        BunAction::Foreign => {
            println!(
                "{} Bun was not installed in ~/.bun; update it the way you installed it.",
                "Note:".yellow()
            )
        }
    }
    let bun = if command_exists("bun") {
        "bun".to_string()
    } else {
        home_bun.to_string_lossy().into_owned()
    };
    let version = run_capture(&bun, &["--version"]).unwrap_or_default();
    println!("{} {}", "Bun:".green(), version.trim());
    Ok(bun)
}

// --- Hypervisor ---

/// What changed in this run, to decide which services need a restart.
#[derive(Debug, Default)]
struct Changes {
    control_plane: bool,
    ui: bool,
    netd: bool,
    authd: bool,
    stord: bool,
    /// stord.json changed: stord reads it at start.
    stord_config: bool,
    metad: bool,
    pylond: bool,
}

/// `cloud-hypervisor v53.0` (possibly with a suffix) → `v53.0`.
fn cloud_hypervisor_version(output: &str) -> Option<&str> {
    output
        .split_whitespace()
        .nth(1)
        .map(|v| v.split('-').next().unwrap_or(v))
}

/// The pinned static Cloud-Hypervisor in /usr/local/bin. Running VMs keep
/// their binary, so no service needs a restart for it.
fn install_cloud_hypervisor(platform: &Platform, assets: Option<&Path>) -> Result<()> {
    section("Cloud-Hypervisor");
    let target = format!("{}/cloud-hypervisor", BIN_DIR);
    let current = run_capture(&target, &["--version"]).ok();
    let pin = cloud_hypervisor_pin(platform);
    let release = cloud_hypervisor_release(platform);
    // Pylon's VMM reports Cloud Hypervisor's version, not Pylon's, so on
    // aarch64 only the sha256 says which build is installed.
    let up_to_date = if platform.arch == "x86_64" {
        current.as_deref().and_then(cloud_hypervisor_version) == Some(CLOUD_HYPERVISOR_VERSION)
    } else {
        file_sha256(Path::new(&target)).ok().as_deref() == Some(pin.sha256)
    };
    if up_to_date {
        println!(
            "{} {} ({})",
            "Cloud-Hypervisor is up to date:".green(),
            release,
            target
        );
        write_vmm_record(platform, &target)?;
        warn_shadowed("cloud-hypervisor", &target);
        return Ok(());
    }

    let tmp = TempDir::new()?;
    let download_path = tmp.path().join("cloud-hypervisor");
    fetch_pinned(assets, &pin, &download_path)?;
    install_if_changed(&download_path, &target, "0755")?;
    println!(
        "{} {} → {}",
        "Installed:".green(),
        current
            .as_deref()
            .and_then(cloud_hypervisor_version)
            .unwrap_or("none"),
        release
    );
    write_vmm_record(platform, &target)?;
    warn_shadowed("cloud-hypervisor", &target);
    Ok(())
}

/// Say which VMM is at `target` (decision 28), with the sha256 of what is
/// there now: on x86_64 an installed binary of the pinned version is kept
/// even when it isn't the release's own file.
fn write_vmm_record(platform: &Platform, target: &str) -> Result<()> {
    let sha256 = file_sha256(Path::new(target))?;
    write_if_changed(
        glidex_hv_client::vmm::VMM_RECORD_FILE,
        &vmm_record(target, cloud_hypervisor_vmm(platform), sha256),
    )?;
    Ok(())
}

/// Note when another copy of `name` comes first on the user's PATH.
fn warn_shadowed(name: &str, ours: &str) {
    if let Ok(found) = run_capture("sh", &["-c", &format!("command -v {}", name)]) {
        let found = found.trim();
        if !found.is_empty() && found != ours {
            println!(
                "{} {} comes before {} on your PATH; the services use {}.",
                "Note:".yellow(),
                found,
                ours,
                ours
            );
        }
    }
}

/// The pinned Pylon release with `--with-pylon`, or a local build with
/// `--pylon-from` (spec/30-pylon.md P10–P12). Each binary is replaced only
/// when its sha256 differs; a new `pylond` restarts glidex-pylond, and a
/// new `pylon` applies to VMs launched afterwards.
fn install_pylon(opts: &Options, platform: &Platform, changed: &mut Changes) -> Result<()> {
    if let Some(dir) = &opts.pylon_from {
        section("Pylon & pylond (local build)");
        return install_pylon_from(dir, changed);
    }
    if opts.with_pylon != Some(true) {
        // Installed before P11 by picking up a local build, which no longer
        // happens by itself.
        if opts.with_pylon.is_none() && Path::new(&format!("{}/pylon", BIN_DIR)).exists() {
            println!(
                "{} {}/pylon is left as it is; --with-pylon keeps it at Pylon {}.",
                "Note:".yellow(),
                BIN_DIR,
                PYLON_VERSION
            );
        }
        return Ok(());
    }
    section("Pylon & pylond");
    check_pylon_arch(opts, platform)?;
    let tmp = TempDir::new()?;
    for (asset, dst, mode, sha256) in PYLON_ASSETS {
        if file_sha256(Path::new(dst)).ok().as_deref() == Some(sha256) {
            println!("{} {} ({})", "Up to date:".green(), dst, PYLON_VERSION);
            continue;
        }
        let download_path = tmp.path().join(asset);
        fetch_pinned(
            opts.assets.as_deref(),
            &pylon_pin(asset, sha256),
            &download_path,
        )?;
        install_if_changed(&download_path, dst, mode)?;
        println!("{} {} ({})", "Installed:".green(), dst, PYLON_VERSION);
        if dst.ends_with("/pylond") {
            changed.pylond = true;
        }
    }
    grant_pylon_net_admin()
}

/// `--pylon-from DIR`: a local build, this run only. Its version is printed
/// so the run's output says what went on the host.
fn install_pylon_from(dir: &Path, changed: &mut Changes) -> Result<()> {
    let vmm = ["pylon", "cloud-hypervisor"]
        .iter()
        .map(|n| dir.join(n))
        .find(|p| p.is_file())
        .with_context(|| {
            format!(
                "--pylon-from: neither pylon nor cloud-hypervisor in {}",
                dir.display()
            )
        })?;
    let pylond = dir.join("pylond");
    if !pylond.is_file() {
        bail!("--pylon-from: no pylond in {}", dir.display());
    }
    for (src, name) in [(&vmm, "pylon"), (&pylond, "pylond")] {
        let version = run_capture(&src.to_string_lossy(), &["--version"])
            .with_context(|| format!("{} --version failed", src.display()))?;
        let version = version.trim();
        println!("{} {} ({})", "Local build:".cyan(), version, src.display());
        if pylon_build_is_dirty(version) {
            println!(
                "{} {} was built with uncommitted changes.",
                "Warning:".yellow(),
                src.display()
            );
        }
        let dst = format!("{}/{}", BIN_DIR, name);
        if install_if_changed(src, &dst, "0755")? {
            println!("{} {}", "Installed:".green(), dst);
            if name == "pylond" {
                changed.pylond = true;
            }
        } else {
            println!("{} {}", "Up to date:".green(), dst);
        }
    }
    println!(
        "{} the next run without --pylon-from installs Pylon {} again (with --with-pylon).",
        "Note:".yellow(),
        PYLON_VERSION
    );
    grant_pylon_net_admin()
}

/// `cloud-hypervisor v55.0.0-123-gabcdef-dirty` (`git describe --dirty`).
fn pylon_build_is_dirty(version: &str) -> bool {
    version.ends_with("-dirty")
}

/// Tap devices inside non-root glidex-vm@ units, as for cloud-hypervisor.
/// Replacing the file drops the capability, so it is checked every run.
fn grant_pylon_net_admin() -> Result<()> {
    let dst = format!("{}/pylon", BIN_DIR);
    let has_cap = run_capture("getcap", &[&dst]).is_ok_and(|o| o.contains("cap_net_admin"));
    if !has_cap {
        sudo(&argv(&["setcap", "cap_net_admin+ep", &dst]))?;
        println!("{} cap_net_admin on {}", "Granted:".green(), dst);
    }
    Ok(())
}

/// UEFI firmware asset name and its sha256 for `EDK2_FIRMWARE_VERSION`.
/// The control plane / gxctl look for the same file name in `~/.glidex`.
fn firmware_asset(platform: &Platform) -> (&'static str, &'static str) {
    if platform.arch == "x86_64" {
        (
            "CLOUDHV.fd",
            "db5c16e374efab916910a87e0d800fd94b4a55c32bc87e01481a300e5196136b",
        )
    } else {
        (
            "CLOUDHV_EFI.fd",
            "43570f9d7f8f8b87e0218956daa8f652260273d811ff791727215569f5812220",
        )
    }
}

fn file_sha256(path: &Path) -> Result<String> {
    let out = run_capture("sha256sum", &[path.to_str().unwrap()])?;
    out.split_whitespace()
        .next()
        .map(str::to_string)
        .context("sha256sum produced no output")
}

/// Download the EDK2 firmware Cloud-Hypervisor uses to boot UEFI disk
/// images (distro cloud images) into `home`'s `.glidex` (for gxctl and
/// interactive runs) and, with the services, the service user's.
fn install_uefi_firmware(
    platform: &Platform,
    home: &Path,
    services: bool,
    assets: Option<&Path>,
) -> Result<()> {
    section("Cloud-Hypervisor UEFI Firmware");
    let (asset, sha256) = firmware_asset(platform);
    let glidex_dir = home.join(".glidex");
    fs::create_dir_all(&glidex_dir)?;
    let dest = glidex_dir.join(asset);

    if dest.exists() && file_sha256(&dest)? == sha256 {
        println!("{} {}", "Firmware is up to date:".green(), dest.display());
    } else {
        // Download next to the destination so the final rename is atomic.
        let partial = glidex_dir.join(format!("{}.part", asset));
        fetch_pinned(assets, &firmware_pin(platform), &partial)?;
        fs::rename(&partial, &dest)?;
        println!("{} {}", "Installed:".green(), dest.display());
    }

    if services {
        let service_dest = format!("{}/.glidex/{}", SERVICE_HOME, asset);
        // Readable once the group membership applies; until then ask root.
        let current = file_sha256(Path::new(&service_dest)).ok().or_else(|| {
            if is_root() || ensure_sudo().is_err() {
                return None;
            }
            run_capture("sudo", &["sha256sum", &service_dest])
                .ok()
                .and_then(|o| o.split_whitespace().next().map(str::to_string))
        });
        if current.as_deref() != Some(sha256) {
            sudo(&argv(&[
                "install",
                "-m",
                "0644",
                "-o",
                SERVICE_USER,
                "-g",
                SERVICE_USER,
                &dest.to_string_lossy(),
                &service_dest,
            ]))?;
            println!("{} {}", "Installed:".green(), service_dest);
        }
    }
    Ok(())
}

fn check_kvm() {
    section("KVM Access");
    if !Path::new("/dev/kvm").exists() {
        println!("{}", "/dev/kvm not found — KVM may not be enabled.".red());
        if std::env::consts::ARCH == "aarch64" {
            // KVM is built in on arm64: no module to load, but the kernel
            // must have been entered at EL2.
            println!("  - Boot a kernel built with KVM, entered at EL2 (not under a hypervisor)");
            println!("  - Check `dmesg | grep -i kvm` for why KVM did not start");
        } else {
            println!("  - Verify your CPU supports Intel VT-x or AMD-V");
            println!("  - Enable virtualization in BIOS/UEFI");
            println!("  - Load the module: sudo modprobe kvm_intel  (or kvm_amd)");
        }
        return;
    }
    println!(
        "{} the services get /dev/kvm through the kvm group.",
        "KVM: OK;".green()
    );
    let accessible = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok();
    if !accessible {
        let user = invoking_user().unwrap_or_default();
        println!(
            "{} running VMs as yourself (cargo run, tests) needs: sudo usermod -aG kvm {}",
            "Note:".yellow(),
            user
        );
    }
}

// --- Build and install ---

fn workspace_root() -> PathBuf {
    // crates/glidex-install -> crates -> workspace root
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn target_dir() -> PathBuf {
    env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| workspace_root().join("target"))
}

/// `cargo build` arguments: the packages whose binaries `binaries` installs.
fn build_args(opts: &Options) -> Vec<&'static str> {
    let mut args = vec![
        "build",
        "--release",
        "-p",
        "glidex-control-plane",
        "-p",
        "gxctl",
        "-p",
        "glidex-netd",
        "-p",
        "glidex-ui",
        "-p",
        "glidex-vm-shim",
    ];
    if opts.networking {
        args.extend(["-p", "glidex-metad"]);
    }
    if opts.services {
        args.extend(["-p", "glidex-authd", "-p", "glidex-stord"]);
    }
    args
}

fn build_project(cargo: &str, opts: &Options) -> Result<()> {
    section("Building glidex");
    run_in(cargo, &build_args(opts), &workspace_root())?;
    println!("{}", "Build successful".green());
    Ok(())
}

/// The guest helper serves metad's vsock channel, so it goes with metad.
fn guest_helper_wanted(opts: &Options) -> bool {
    opts.networking && opts.services
}

/// The static (musl) target the guest helper is built for: guests run on
/// the host's architecture.
fn guest_helper_target(platform: &Platform) -> String {
    format!("{}-unknown-linux-musl", platform.arch)
}

/// Where cargo puts guest program `name` for `platform`.
fn guest_helper_built(platform: &Platform, name: &str) -> PathBuf {
    target_dir()
        .join(guest_helper_target(platform))
        .join("release")
        .join(name)
}

/// Build `glidex-meta` and `glidex-agent` static, linked by Rust's own
/// `rust-lld` so no musl toolchain is needed. Without them guests' metadata
/// still goes over the network and forks need `nic-up`, so a failure is a
/// note, not the end of the install.
fn build_guest_helper(cargo: &str, platform: &Platform) {
    section("Building the guest programs");
    let target = guest_helper_target(platform);
    // Beside the cargo `install_rust` found, as that may not be on PATH.
    let rustup = match Path::new(cargo).parent() {
        Some(dir) if !dir.as_os_str().is_empty() => {
            dir.join("rustup").to_string_lossy().into_owned()
        }
        _ => "rustup".to_string(),
    };
    if (Path::new(&rustup).exists() || command_exists(&rustup))
        && let Err(e) = run(&rustup, &["target", "add", &target])
    {
        println!("{} could not add {}: {:#}", "Note:".yellow(), target, e);
    }
    let linker_var = format!(
        "CARGO_TARGET_{}_LINKER",
        target.to_uppercase().replace('-', "_")
    );
    let status = Command::new(cargo)
        .args([
            "build",
            "--release",
            "-p",
            "glidex-meta",
            "-p",
            "glidex-agent",
            "--target",
            &target,
        ])
        .env(linker_var, "rust-lld")
        .current_dir(workspace_root())
        .status();
    match status {
        Ok(s) if s.success() => println!("{}", "Guest programs built".green()),
        other => println!(
            "{} the guest programs did not build ({:?}); guests will reach metadata over the network only, with no agent",
            "Note:".yellow(),
            other
        ),
    }
}

fn install_guest_helper(platform: &Platform) -> Result<()> {
    for (name, dest) in GUEST_PROGRAMS {
        let built = guest_helper_built(platform, name);
        if !built.exists() {
            println!(
                "{} no {}; guests' seeds go without {name}",
                "Note:".yellow(),
                built.display()
            );
            continue;
        }
        // Read by the control plane, never run on the host.
        if install_if_changed(&built, dest, "0644")? {
            println!("{} {}", "Updated:".green(), dest);
        } else {
            println!("{} {}", "Up to date:".green(), dest);
        }
    }
    Ok(())
}

/// `--prebuilt`: everything `install_binaries` and `install_ui_assets` take
/// must already be there.
fn check_prebuilt(opts: &Options) -> Result<()> {
    section("Prebuilt glidex");
    let release = target_dir().join("release");
    let missing: Vec<String> = binaries(opts)
        .into_iter()
        .filter(|b| !release.join(b).exists())
        .map(String::from)
        .collect();
    if !missing.is_empty() {
        bail!(
            "--prebuilt: {} not found in {}; build them first (cargo build --release)",
            missing.join(", "),
            release.display()
        );
    }
    if !workspace_root()
        .join("crates/glidex-ui/ui/dist/index.html")
        .exists()
    {
        bail!("--prebuilt: the web UI is not built (crates/glidex-ui/ui/dist)");
    }
    println!("{} binaries from {}", "Using:".green(), release.display());
    Ok(())
}

/// UI dependencies exactly as locked, then the production build.
fn build_ui(bun: &str) -> Result<()> {
    section("Building the web UI");
    let ui_dir = workspace_root().join("crates/glidex-ui/ui");
    run_in(bun, &["install", "--frozen-lockfile"], &ui_dir)?;
    run_in(bun, &["run", "build"], &ui_dir)?;
    println!("{}", "UI built".green());
    Ok(())
}

/// Binaries the install puts in `BIN_DIR`.
fn binaries(opts: &Options) -> Vec<&'static str> {
    let mut v = vec![
        "glidex-control-plane",
        "glidex-image-check",
        "gxctl",
        "glidex-ui",
        "glidex-vm-shim",
    ];
    if opts.networking {
        v.push("glidex-netd");
    }
    // The root PAM and storage helpers only serve the control plane's unit.
    if opts.services {
        v.push("glidex-authd");
        v.push("glidex-stord");
    }
    // The metadata endpoint needs netd's rules and runs as a unit.
    if opts.networking && opts.services {
        v.push("glidex-metad");
    }
    v
}

fn install_binaries(opts: &Options, user_home: &Path, changed: &mut Changes) -> Result<()> {
    section("Installing binaries");
    let release = target_dir().join("release");
    for name in binaries(opts) {
        let dst = format!("{}/{}", BIN_DIR, name);
        if install_if_changed(&release.join(name), &dst, "0755")? {
            println!("{} {}", "Updated:".green(), dst);
            match name {
                "glidex-control-plane" => changed.control_plane = true,
                "glidex-ui" => changed.ui = true,
                "glidex-netd" => changed.netd = true,
                "glidex-authd" => changed.authd = true,
                "glidex-stord" => changed.stord = true,
                "glidex-metad" => changed.metad = true,
                _ => {}
            }
        } else {
            println!("{} {}", "Up to date:".green(), dst);
        }
    }
    // Earlier installers put these in ~/.local/bin, where they'd shadow
    // the current ones.
    for name in ["glidex-control-plane", "gxctl"] {
        let stale = user_home.join(".local/bin").join(name);
        if stale.exists() {
            fs::remove_file(&stale).with_context(|| stale.display().to_string())?;
            println!("{} old copy {}", "Removed:".green(), stale.display());
        }
    }
    Ok(())
}

/// Whether `path` is readable and traversable by everyone (glidex-ui is
/// neither the owner nor in the group).
fn world_readable_dir(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_dir() && m.permissions().mode() & 0o005 == 0o005)
}

/// The list, in the installed UI, of the files in its `assets/` that are
/// its own build's, one name a line. The others were kept from the build
/// before it.
const UI_OWN_ASSETS: &str = ".build-assets";

/// The names of the files in `dir`; none if it can't be read.
fn file_names(dir: &Path) -> std::collections::BTreeSet<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

/// Whether `installed` holds the build in `dist`: each of its files, with
/// the same contents, and the list of its own assets. The previous build's
/// assets beside them don't count.
fn holds_build(dist: &Path, installed: &Path) -> bool {
    fn same_tree(src: &Path, dst: &Path) -> bool {
        let Ok(entries) = fs::read_dir(src) else {
            return false;
        };
        entries.flatten().all(|e| {
            let (s, d) = (e.path(), dst.join(e.file_name()));
            match e.file_type() {
                Ok(t) if t.is_dir() => same_tree(&s, &d),
                Ok(_) => same_file(&s, &d),
                Err(_) => false,
            }
        })
    }
    let own = fs::read_to_string(installed.join(UI_OWN_ASSETS)).unwrap_or_default();
    same_tree(dist, installed) && own == own_assets_list(&file_names(&dist.join("assets")))
}

fn own_assets_list(names: &std::collections::BTreeSet<String>) -> String {
    names.iter().map(|n| format!("{n}\n")).collect()
}

/// Which files of the installed `assets/` (`present`) to keep for pages
/// loaded before the upgrade: the installed build's own (as its list says;
/// every file, when it has none: installed before lists were kept), less
/// those the new build has. So the build before is kept, not older ones.
fn assets_to_keep(
    own_list: Option<&str>,
    present: &std::collections::BTreeSet<String>,
    new: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let own: Option<std::collections::BTreeSet<&str>> =
        own_list.map(|l| l.lines().filter(|n| !n.is_empty()).collect());
    present
        .iter()
        .filter(|n| !new.contains(*n))
        .filter(|n| own.as_ref().is_none_or(|o| o.contains(n.as_str())))
        .cloned()
        .collect()
}

/// Swap the built UI into `UI_ASSET_DIR` when it changed. The files are
/// root-owned and world-readable, so the `glidex-ui` user can serve them.
/// The installed build's own assets are kept beside the new ones: a page
/// loaded before the upgrade still names them, and loads its lazy pages
/// and the console's terminal from them. The next upgrade drops them.
fn install_ui_assets() -> Result<()> {
    let dist = workspace_root().join("crates/glidex-ui/ui/dist");
    let installed = Path::new(UI_ASSET_DIR);
    let parent = installed.parent().unwrap().to_string_lossy().into_owned();
    let readable = world_readable_dir(Path::new(&parent)) && world_readable_dir(installed);
    if readable && holds_build(&dist, installed) {
        println!("{} {}", "Up to date:".green(), UI_ASSET_DIR);
        return Ok(());
    }
    let new = file_names(&dist.join("assets"));
    let keep = if readable {
        let own = fs::read_to_string(installed.join(UI_OWN_ASSETS)).ok();
        assets_to_keep(own.as_deref(), &file_names(&installed.join("assets")), &new)
    } else {
        Vec::new()
    };
    let staging = format!("{}.new", UI_ASSET_DIR);
    let mut cmds = vec![
        argv(&["rm", "-rf", &staging]),
        argv(&[
            "install", "-d", "-m", "0755", "-o", "root", "-g", "root", &parent,
        ]),
        argv(&["cp", "-r", &dist.to_string_lossy(), &staging]),
    ];
    if !keep.is_empty() {
        let mut cp = argv(&["cp", "-p", "--"]);
        cp.extend(keep.iter().map(|n| format!("{UI_ASSET_DIR}/assets/{n}")));
        cp.push(format!("{staging}/assets/"));
        cmds.push(cp);
    }
    for cmd in cmds {
        sudo(&cmd)?;
    }
    sudo_write(
        &format!("{staging}/{UI_OWN_ASSETS}"),
        &own_assets_list(&new),
    )?;
    for cmd in [
        argv(&["chown", "-R", "root:root", &staging]),
        argv(&["chmod", "-R", "u=rwX,go=rX", &staging]),
        argv(&["rm", "-rf", UI_ASSET_DIR]),
        argv(&["mv", &staging, UI_ASSET_DIR]),
    ] {
        sudo(&cmd)?;
    }
    if !keep.is_empty() {
        println!(
            "{} {} files of the previous web UI, for pages loaded before this upgrade",
            "Kept:".green(),
            keep.len()
        );
    }
    println!("{} {}", "Updated:".green(), UI_ASSET_DIR);
    Ok(())
}

// --- Service user ---

fn group_exists(name: &str) -> bool {
    succeeds("getent", &["group", name])
}

fn user_in_group(user: &str, group: &str) -> bool {
    run_capture("id", &["-nG", user]).is_ok_and(|g| g.split_whitespace().any(|x| x == group))
}

fn nologin_shell() -> &'static str {
    ["/usr/sbin/nologin", "/sbin/nologin", "/usr/bin/nologin"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap_or("/bin/false")
}

/// The invoking user's current memberships, for `service_user_commands`.
#[derive(Debug, Clone, Copy)]
struct Member<'a> {
    name: &'a str,
    /// In `glidex` (an earlier installer added humans there).
    in_netd_group: bool,
    in_users: bool,
    in_admin: bool,
}

/// What the host already has, for `service_user_commands`.
#[derive(Debug, Clone, Copy)]
struct UserState<'a> {
    group: bool,
    user: bool,
    /// The home directory exists and belongs to the service user.
    home_owned: bool,
    home_exists: bool,
    data_dir: bool,
    users_group: bool,
    admin_group: bool,
    ui_group: bool,
    ui_user: bool,
    metad_group: bool,
    metad_user: bool,
    check_group: bool,
    check_user: bool,
    /// The invoking user (not root).
    member: Option<Member<'a>>,
}

/// Root commands that create the identities of spec/11-security.md §4: the
/// `glidex` service user (only the control plane), its home and data dir,
/// the `glidex-users` and `glidex-admin` groups with the invoking user in
/// both, and the `glidex-ui` user (own group, no login, no home). The
/// invoking user is taken out of `glidex`, where earlier installs put it.
fn service_user_commands(s: &UserState, shell: &str) -> Vec<Vec<String>> {
    let data_dir = format!("{}/.glidex", SERVICE_HOME);
    let mut cmds = Vec::new();
    if !s.group {
        cmds.push(argv(&["groupadd", "--system", NETD_GROUP]));
    }
    if !s.user {
        cmds.push(argv(&[
            "useradd",
            "--system",
            "--gid",
            NETD_GROUP,
            "--home-dir",
            SERVICE_HOME,
            "--no-create-home",
            "--shell",
            shell,
            "--comment",
            "glidex services",
            SERVICE_USER,
        ]));
    }
    if !s.home_exists {
        cmds.push(argv(&[
            "install",
            "-d",
            "-m",
            "0750",
            "-o",
            SERVICE_USER,
            "-g",
            NETD_GROUP,
            SERVICE_HOME,
        ]));
    } else if !s.home_owned {
        // Kept from an earlier install whose user had another uid.
        cmds.push(argv(&[
            "chown",
            "-R",
            &format!("{}:{}", SERVICE_USER, NETD_GROUP),
            SERVICE_HOME,
        ]));
    }
    if !s.data_dir {
        cmds.push(argv(&[
            "install",
            "-d",
            "-m",
            "0750",
            "-o",
            SERVICE_USER,
            "-g",
            NETD_GROUP,
            &data_dir,
        ]));
    }
    if !s.users_group {
        cmds.push(argv(&["groupadd", "--system", USERS_GROUP]));
    }
    if !s.admin_group {
        cmds.push(argv(&["groupadd", "--system", ADMIN_GROUP]));
    }
    if !s.ui_user {
        // Its own group: --user-group, or the group kept from an earlier one.
        let group: &[&str] = if s.ui_group {
            &["--gid", UI_USER]
        } else {
            &["--user-group"]
        };
        let mut cmd = argv(&["useradd", "--system"]);
        cmd.extend(argv(group));
        cmd.extend(argv(&[
            "--home-dir",
            "/nonexistent",
            "--no-create-home",
            "--shell",
            shell,
            "--comment",
            "glidex web UI",
            UI_USER,
        ]));
        cmds.push(cmd);
    }
    if !s.metad_user {
        let group: &[&str] = if s.metad_group {
            &["--gid", METAD_USER]
        } else {
            &["--user-group"]
        };
        let mut cmd = argv(&["useradd", "--system"]);
        cmd.extend(argv(group));
        cmd.extend(argv(&[
            "--home-dir",
            "/nonexistent",
            "--no-create-home",
            "--shell",
            shell,
            "--comment",
            "glidex metadata endpoint",
            METAD_USER,
        ]));
        cmds.push(cmd);
    }
    if !s.check_user {
        let group: &[&str] = if s.check_group {
            &["--gid", CHECK_USER]
        } else {
            &["--user-group"]
        };
        let mut cmd = argv(&["useradd", "--system"]);
        cmd.extend(argv(group));
        cmd.extend(argv(&[
            "--home-dir",
            "/nonexistent",
            "--no-create-home",
            "--shell",
            shell,
            "--comment",
            "glidex image check",
            CHECK_USER,
        ]));
        cmds.push(cmd);
    }
    if let Some(m) = s.member {
        let missing: Vec<&str> = [(m.in_users, USERS_GROUP), (m.in_admin, ADMIN_GROUP)]
            .into_iter()
            .filter(|(member, _)| !member)
            .map(|(_, g)| g)
            .collect();
        if !missing.is_empty() {
            cmds.push(argv(&["usermod", "-aG", &missing.join(","), m.name]));
        }
        if m.in_netd_group {
            cmds.push(argv(&["gpasswd", "-d", m.name, NETD_GROUP]));
        }
    }
    cmds
}

fn ensure_service_user(invoking: Option<&str>) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    section("Users and groups");
    let uid = run_capture("id", &["-u", SERVICE_USER])
        .ok()
        .and_then(|u| u.trim().parse::<u32>().ok());
    let home = fs::metadata(SERVICE_HOME).ok();
    let data_dir = Path::new(SERVICE_HOME).join(".glidex");
    let state = UserState {
        group: group_exists(NETD_GROUP),
        user: uid.is_some(),
        home_exists: home.is_some(),
        home_owned: home.as_ref().is_some_and(|m| Some(m.uid()) == uid),
        // Unreadable without the glidex group: ask root.
        data_dir: match fs::metadata(&data_dir) {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                ensure_sudo().is_ok()
                    && succeeds("sudo", &["test", "-d", &data_dir.to_string_lossy()])
            }
            Err(_) => false,
        },
        users_group: group_exists(USERS_GROUP),
        admin_group: group_exists(ADMIN_GROUP),
        ui_group: group_exists(UI_USER),
        ui_user: succeeds("getent", &["passwd", UI_USER]),
        metad_group: group_exists(METAD_USER),
        metad_user: succeeds("getent", &["passwd", METAD_USER]),
        check_group: group_exists(CHECK_USER),
        check_user: succeeds("getent", &["passwd", CHECK_USER]),
        member: invoking.map(|u| Member {
            name: u,
            in_netd_group: user_in_group(u, NETD_GROUP),
            in_users: user_in_group(u, USERS_GROUP),
            in_admin: user_in_group(u, ADMIN_GROUP),
        }),
    };
    let cmds = service_user_commands(&state, nologin_shell());
    if cmds.is_empty() {
        println!(
            "{} {} (home {}), {}, {}, {}",
            "Up to date:".green(),
            SERVICE_USER,
            SERVICE_HOME,
            UI_USER,
            USERS_GROUP,
            ADMIN_GROUP
        );
        return Ok(());
    }
    for cmd in cmds {
        sudo(&cmd)?;
    }
    println!(
        "{} {} (home {}), {}, {}, {}",
        "Ready:".green(),
        SERVICE_USER,
        SERVICE_HOME,
        UI_USER,
        USERS_GROUP,
        ADMIN_GROUP
    );
    if let Some(m) = state.member {
        if !(m.in_users && m.in_admin) {
            println!(
                "{} added {} to {} and {} (gxctl on {}, administrator); log out and back in for it to apply.",
                "Note:".yellow(),
                m.name,
                USERS_GROUP,
                ADMIN_GROUP,
                API_SOCKET
            );
        }
        if m.in_netd_group {
            println!(
                "{} removed {} from the {} group: it opens glidex-netd's full socket, which is root-level control \
                 of host networking, so only the control plane is in it now. gxctl talks to {} instead.",
                "Note:".yellow(),
                m.name,
                NETD_GROUP,
                API_SOCKET
            );
        }
    }
    Ok(())
}

// --- Boot devices (spec/27-gpu-vms.md §10) ---

/// The boot settings for `--vfio-devices` and `--sriov`: addresses as they
/// are, pools as their `match` (spec/22-host-topology.md §9.1b). A pool is
/// looked up in the cluster's setting (`cluster`, from the running control
/// plane), else in this host's file, else read as a discovered pool's name
/// (`amd-7551`, or `15b3-1021-vf` for the VFs of a card). The host's `pci.overrides` set its `bar_mib` and
/// `power_save`, and its
/// `pci.exclude` is never bound. `None`: nothing set.
fn boot_devices_config(
    devices: &[String],
    sriov: &[(String, u32)],
    cp_config: Option<&str>,
    cluster: Option<&serde_json::Value>,
) -> Result<Option<glidex_ovs::boot_devices::BootDevices>> {
    use glidex_ovs::boot_devices::{BootDevices, Selector, SriovSetting};
    if devices.is_empty() && sriov.is_empty() {
        return Ok(None);
    }
    let cp: serde_json::Value = match cp_config {
        Some(t) => serde_json::from_str(t).with_context(|| format!("{CP_CONFIG}: not JSON"))?,
        None => serde_json::Value::Null,
    };
    let named = |pools: &serde_json::Value, d: &str| {
        pools
            .as_array()
            .and_then(|ps| ps.iter().find(|p| p["name"] == d))
            .cloned()
    };
    let mut addresses = Vec::new();
    let mut select = Vec::new();
    for d in devices {
        if glidex_ovs::nic::validate_bdf(d).is_ok() {
            addresses.push(d.to_ascii_lowercase());
            continue;
        }
        let pool = cluster
            .and_then(|c| named(&c["settings"]["pools"], d))
            .or_else(|| named(&cp["pci"]["pools"], d))
            .or_else(|| {
                glidex_topology::pci::pool_slug_ids(d).map(|(v, dev)| {
                    serde_json::json!({ "name": d, "match": { "vendor_id": v, "device_id": dev } })
                })
            })
            .or_else(|| {
                glidex_topology::pci::pool_vf_slug_ids(d).map(|(v, dev)| {
                    serde_json::json!({ "name": d, "match": { "vf_of": { "vendor_id": v, "device_id": dev } } })
                })
            })
            .with_context(|| {
                format!(
                    "--vfio-devices {d}: not a PCI address, a pool of the cluster or {CP_CONFIG}, or a discovered pool's name"
                )
            })?;
        let mut m: Selector = serde_json::from_value(pool["match"].clone())
            .with_context(|| format!("pool {d}: its match isn't one glidex-netd can apply"))?;
        m.bar_mib = cp["pci"]["overrides"][d.as_str()]["bar_mib"]
            .as_u64()
            .or(pool["bar_mib"].as_u64());
        // Only `false` changes anything (spec/22-host-topology.md H28).
        m.power_save = cp["pci"]["overrides"][d.as_str()]["power_save"]
            .as_bool()
            .or(pool["power_save"].as_bool())
            .filter(|on| !on);
        select.push(m);
    }
    if !addresses.is_empty() {
        select.push(Selector {
            addresses,
            ..Default::default()
        });
    }
    let exclude: Vec<Selector> = match &cp["pci"]["exclude"] {
        serde_json::Value::Null => Vec::new(),
        e => serde_json::from_value(e.clone())
            .with_context(|| format!("{CP_CONFIG}: pci.exclude isn't a list of matches"))?,
    };
    Ok(Some(BootDevices {
        sriov: sriov
            .iter()
            .map(|(pf, vfs)| SriovSetting {
                pf: pf.clone(),
                vfs: *vfs,
            })
            .collect(),
        select,
        exclude,
    }))
}

/// The cluster's device pools as the running control plane has them
/// (`gxctl pci settings`), or `None` when it can't say (not running yet).
fn cluster_pci_settings() -> Option<serde_json::Value> {
    let out = Command::new(format!("{}/gxctl", BIN_DIR))
        .args(["pci", "settings"])
        .output()
        .ok()?;
    serde_json::from_slice(&out.stdout).ok()
}

/// Write the boot settings and enable the unit that applies them, or take
/// them away. Nothing is changed on the host now unless `--now`: the
/// settings apply at the next boot, before any VM starts.
fn setup_boot_devices(opts: &Options) -> Result<()> {
    use glidex_ovs::boot_devices::{
        Action, BOOT_DEVICES_FILE, CLAIM_MODPROBE_FILE, CLAIM_UDEV_FILE, plan_devices,
    };
    let cp = fs::read_to_string(CP_CONFIG).ok();
    let cluster = if opts.vfio_devices.is_empty() {
        None
    } else {
        cluster_pci_settings()
    };
    let Some(cfg) = boot_devices_config(
        &opts.vfio_devices,
        &opts.sriov,
        cp.as_deref(),
        cluster.as_ref(),
    )?
    else {
        if Path::new(BOOT_DEVICES_FILE).exists() || Path::new(VFIO_BOOT_UNIT).exists() {
            if unit_enabled("glidex-vfio-boot.service") {
                sudo(&argv(&["systemctl", "disable", "glidex-vfio-boot.service"]))?;
            }
            sudo(&argv(&[
                "rm",
                "-f",
                BOOT_DEVICES_FILE,
                VFIO_BOOT_UNIT,
                VFIO_MODULES,
                CLAIM_MODPROBE_FILE,
                CLAIM_UDEV_FILE,
            ]))?;
            sudo(&argv(&["systemctl", "daemon-reload"]))?;
            println!(
                "{} boot devices (what is bound now stays so until the next boot)",
                "Removed:".green()
            );
        }
        return Ok(());
    };
    section("Boot devices (vfio-pci, SR-IOV)");
    let text = serde_json::to_string_pretty(&cfg)? + "\n";
    if fs::read_to_string(BOOT_DEVICES_FILE).ok().as_deref() != Some(text.as_str()) {
        sudo_write(BOOT_DEVICES_FILE, &text)?;
        println!("{} {}", "Updated:".green(), BOOT_DEVICES_FILE);
    }
    if fs::read_to_string(VFIO_MODULES).ok().as_deref() != Some("vfio-pci\n") {
        sudo_write(VFIO_MODULES, "vfio-pci\n")?;
    }
    if install_if_changed(
        &workspace_root().join("packaging/glidex-vfio-boot.service"),
        VFIO_BOOT_UNIT,
        "0644",
    )? {
        sudo(&argv(&["systemctl", "daemon-reload"]))?;
    }
    // Enabled, not started: it runs at boot, before netd and any VM.
    enable_unit("glidex-vfio-boot.service")?;
    for (pf, n) in &opts.sriov {
        println!("  SR-IOV: {pf} gets {n} VFs");
    }
    let exec = glidex_ovs::SystemExec::new();
    // Claimed before their host drivers load, so the boot unit never races
    // one (G20).
    let claim = claim_files(&exec, &cfg);
    for (path, text) in [
        (CLAIM_MODPROBE_FILE, claim.modprobe.as_deref()),
        (CLAIM_UDEV_FILE, Some(claim.udev.as_str())),
    ] {
        match text {
            Some(t) if fs::read_to_string(path).ok().as_deref() != Some(t) => {
                sudo_write(path, t)?;
                println!("{} {}", "Updated:".green(), path);
            }
            None if Path::new(path).exists() => sudo(&argv(&["rm", "-f", path]))?,
            _ => {}
        }
    }
    for d in &claim.drivers {
        println!("  claimed before {d} loads");
        if driver_in_initramfs(d) {
            println!(
                "  {} {d} is in the initramfs, where the claim doesn't run: \
                 a device it binds there is unbound by the boot unit instead",
                "Note:".yellow()
            );
        }
    }
    for (address, action) in plan_devices(&exec, &cfg) {
        match action {
            Action::AlreadyVfio => {
                println!("  {address}: on vfio-pci already (left as it is until the next boot)")
            }
            Action::Bind { from, bar_mib } => println!(
                "  {address}: goes to vfio-pci (now on {}){}",
                from.as_deref().unwrap_or("no driver"),
                bar_mib
                    .map(|m| format!(", GPU windows at most {m} MiB"))
                    .unwrap_or_default()
            ),
        }
    }
    if cfg.select.iter().any(|s| s.power_save == Some(false)) {
        println!("  a pool with power_save: false: its devices are kept at D0 once bound");
    }
    if opts.vfio_now {
        // netd is up: it applies through its own ops, sparing any device on
        // vfio-pci and any VF count with a VF on vfio-pci.
        sudo(&argv(&[
            &format!("{BIN_DIR}/glidex-netd"),
            "--boot-devices",
        ]))?;
    } else {
        println!(
            "{} at the next boot, before netd and any VM starts (or re-run with --now)",
            "Applies:".green()
        );
    }
    Ok(())
}

/// Refuse a `--vm-hugepages` this host can't reserve, before any change.
fn check_vm_hugepages(opts: &Options) -> Result<()> {
    use glidex_ovs::vm_hugepages::{MIN_KERNEL, check, kernel_supports, node_memory_kib};
    let Some(counts) = opts.vm_hugepages.as_ref().filter(|c| !c.is_empty()) else {
        return Ok(());
    };
    if !tool_present("update-grub") {
        bail!(
            "--vm-hugepages needs update-grub, which this host lacks: add `hugepagesz=1G \
             hugepages=NODE:COUNT,...` to its kernel command line yourself"
        );
    }
    let release = read_sysctl("kernel.osrelease").unwrap_or_default();
    if !kernel_supports(&release) {
        bail!(
            "--vm-hugepages: pages per NUMA node need Linux {}.{} or later (this is {release})",
            MIN_KERNEL.0,
            MIN_KERNEL.1
        );
    }
    if !Path::new("/sys/kernel/mm/hugepages/hugepages-1048576kB").exists() {
        bail!("--vm-hugepages: this host's CPU or kernel has no 1 GiB pages");
    }
    let memory = counts
        .keys()
        .filter_map(|k| {
            let path = format!("/sys/devices/system/node/node{k}/meminfo");
            Some((*k, node_memory_kib(&fs::read_to_string(path).ok()?)?))
        })
        .collect();
    check(counts, &memory).map_err(|e| anyhow::anyhow!("--vm-hugepages: {e}"))
}

/// Write or remove the GRUB drop-in that reserves 1 GiB pages for VMs
/// (spec/22-host-topology.md H37). Only the next boot changes the pool.
fn setup_vm_hugepages(opts: &Options) -> Result<()> {
    use glidex_ovs::vm_hugepages::{GRUB_DROPIN, render_dropin};
    let Some(counts) = &opts.vm_hugepages else {
        return Ok(());
    };
    section("Hugepages for VMs");
    if counts.is_empty() {
        if !Path::new(GRUB_DROPIN).exists() {
            println!("{} glidex reserves no 1G pages", "Note:".yellow());
            return Ok(());
        }
        sudo(&argv(&["rm", "-f", GRUB_DROPIN]))?;
        println!("{} {}", "Removed:".green(), GRUB_DROPIN);
    } else {
        // The kernel takes the first count for a size and ignores the next.
        let elsewhere = !Path::new(GRUB_DROPIN).exists()
            && fs::read_to_string("/proc/cmdline").is_ok_and(|c| c.contains("hugepagesz=1G"));
        if write_if_changed(GRUB_DROPIN, &render_dropin(counts))? {
            println!("{} {}", "Updated:".green(), GRUB_DROPIN);
        }
        for (node, n) in counts {
            println!("  NUMA node {node}: {n} pages of 1 GiB");
        }
        if elsewhere {
            println!(
                "{} the kernel command line reserves 1G pages already; remove that \
                 setting, or the kernel ignores this one",
                "Warning:".yellow()
            );
        }
    }
    // Also with the drop-in unchanged: an earlier run may have failed here.
    sudo(&argv(&["update-grub"]))?;
    println!(
        "{} at the next reboot; the installer doesn't reboot",
        "Applies:".green()
    );
    Ok(())
}

/// What claims the boot devices before their host drivers load (G20).
struct ClaimFiles {
    /// The host drivers they are claimed from.
    drivers: Vec<String>,
    /// `/etc/modprobe.d/glidex-vfio.conf`; `None` with no driver to hook.
    modprobe: Option<String>,
    /// The udev rule for devices added later.
    udev: String,
}

fn claim_files(
    exec: &dyn glidex_ovs::Exec,
    cfg: &glidex_ovs::boot_devices::BootDevices,
) -> ClaimFiles {
    use glidex_ovs::boot_devices::{claim_drivers, claim_modprobe_conf, claim_udev_rules};
    let drivers = claim_drivers(exec, cfg);
    let modprobe = (!drivers.is_empty())
        .then(|| claim_modprobe_conf(&drivers, &format!("{BIN_DIR}/glidex-netd")));
    ClaimFiles {
        drivers,
        modprobe,
        udev: claim_udev_rules(cfg),
    }
}

/// Whether the running kernel's initramfs carries `driver`'s module, which
/// loads before the claim's hook exists. Unknown counts as no.
fn driver_in_initramfs(driver: &str) -> bool {
    let Ok(release) = fs::read_to_string("/proc/sys/kernel/osrelease") else {
        return false;
    };
    let image = format!("/boot/initrd.img-{}", release.trim());
    let Ok(out) = Command::new("lsinitramfs").arg(&image).output() else {
        return false;
    };
    let module = driver.replace('-', "_");
    String::from_utf8_lossy(&out.stdout).lines().any(|l| {
        let name = l.rsplit('/').next().unwrap_or("");
        name.split(".ko")
            .next()
            .is_some_and(|n| n != name && n.replace('-', "_") == module)
    })
}

// --- Networking ---

/// VM networking (spec §13): OVS, host settings, the glidex-netd service,
/// and CAP_NET_ADMIN for cloud-hypervisor's tap devices.
fn setup_networking(opts: &Options, changed: &Changes) -> Result<()> {
    use glidex_ovs::host::ProbeOptions;
    use glidex_ovs::install::{InstallRequest, Profile, install};
    use glidex_ovs::{OvsError, SystemExec};

    section("VM Networking (Open vSwitch + glidex-netd)");
    // OVS probes run as root too.
    ensure_sudo()?;

    // 1. Open vSwitch from distro packages.
    let profile = match opts.ovs_profile {
        OvsProfile::Kernel => Profile::Kernel,
        OvsProfile::Dpdk => Profile::Dpdk,
    };
    let exec = if is_root() {
        SystemExec::new()
    } else {
        SystemExec::sudo()
    };
    let ch_binary = PathBuf::from(format!("{}/cloud-hypervisor", BIN_DIR));
    let probe = ProbeOptions {
        ch_binary: Some(ch_binary.clone()),
    };
    let req = InstallRequest {
        profile,
        source_build: false,
        confirm: opts.allow_ovs_restart,
        no_packages: !opts.packages,
    };
    // An OVS already set to dpdk-init=true (earlier run, or the host
    // rebooted without the sysctl applied) aborts at start without
    // hugepages, so they must be there before the install restarts it.
    if profile == Profile::Dpdk {
        reserve_hugepages()?;
    }
    let mut ovs_ok = true;
    match install(&exec, &probe, &req) {
        Ok(report) => {
            let what = if report.changed {
                "Installed:"
            } else {
                "Up to date:"
            };
            println!(
                "{} Open vSwitch {}",
                what.green(),
                report.ovs_version.unwrap_or_default()
            );
            for w in report.warnings {
                println!("{} {}", "Note:".yellow(), w);
            }
        }
        Err(OvsError::ConfirmationRequired { impact }) => {
            ovs_ok = false;
            println!(
                "{} not changing Open vSwitch: {}",
                "Skipped:".yellow(),
                impact
            );
            println!("      Re-run with --allow-ovs-restart to go ahead.");
        }
        Err(e) => bail!("Open vSwitch installation failed: {}", e),
    }

    // 2. Host settings: forwarding for NAT; hugepages, vfio-pci and DPDK
    //    init for the dpdk profile.
    configure_host(profile, opts, ovs_ok, &exec, &probe)?;

    // 3. glidex-netd (root: it is the privileged helper the rest use).
    // Its routing protocol's name, so `ip rule` shows `glidex` (spec §8.6.3).
    let protos = glidex_ovs::srcroute::RT_PROTOS_FILE;
    sudo(&argv(&["mkdir", "-p", "/etc/iproute2/rt_protos.d"]))?;
    if write_if_changed(protos, &glidex_ovs::srcroute::rt_protos_conf())? {
        println!("{} {}", "Updated:".green(), protos);
    }
    // And for the addresses of RoCE uplinks, whose names iproute2 keeps
    // apart (spec §8.7.2).
    let addr_protos = glidex_ovs::roce::RT_ADDRPROTOS_FILE;
    sudo(&argv(&["mkdir", "-p", "/etc/iproute2/rt_addrprotos.d"]))?;
    if write_if_changed(addr_protos, &glidex_ovs::srcroute::rt_protos_conf())? {
        println!("{} {}", "Updated:".green(), addr_protos);
    }
    let netd_unit = workspace_root().join("packaging/glidex-netd.service");
    let unit_changed = install_if_changed(&netd_unit, NETD_UNIT, "0644")?;
    if unit_changed {
        sudo(&argv(&["systemctl", "daemon-reload"]))?;
    }
    enable_unit("glidex-netd.service")?;
    // Restarting netd is safe (RuntimeDirectoryPreserve keeps vhost-user
    // sockets); do it only when something changed.
    if changed.netd || unit_changed || !unit_active("glidex-netd.service") {
        sudo(&argv(&["systemctl", "restart", "glidex-netd.service"]))?;
        println!(
            "{} glidex-netd (systemctl status glidex-netd)",
            "Started:".green()
        );
    } else {
        println!("{} glidex-netd", "Running:".green());
    }

    // Devices for VMs from boot: VF counts and vfio-pci bindings.
    setup_boot_devices(opts)?;

    // 4. Tap devices: cloud-hypervisor brings them up itself. Replacing the
    //    binary drops the capability, so check every run.
    let has_cap = run_capture("getcap", &[&ch_binary.to_string_lossy()])
        .is_ok_and(|o| o.contains("cap_net_admin"));
    if !has_cap {
        sudo(&argv(&[
            "setcap",
            "cap_net_admin+ep",
            &ch_binary.to_string_lossy(),
        ]))?;
        println!(
            "{} cap_net_admin on {}",
            "Granted:".green(),
            ch_binary.display()
        );
    }
    let pylon_binary = PathBuf::from(format!("{}/pylon", BIN_DIR));
    if pylon_binary.exists() {
        let has_cap = run_capture("getcap", &[&pylon_binary.to_string_lossy()])
            .is_ok_and(|o| o.contains("cap_net_admin"));
        if !has_cap {
            sudo(&argv(&[
                "setcap",
                "cap_net_admin+ep",
                &pylon_binary.to_string_lossy(),
            ]))?;
            println!(
                "{} cap_net_admin on {}",
                "Granted:".green(),
                pylon_binary.display()
            );
        }
    }
    Ok(())
}

fn read_sysctl(key: &str) -> Option<String> {
    fs::read_to_string(sysconfig::proc_path(key))
        .ok()
        .map(|v| v.trim().to_string())
}

/// `2M`, `512M`, `1G`: a page size in KiB, by its largest whole unit.
fn size_name(kib: u64) -> String {
    match kib {
        k if k % 1_048_576 == 0 => format!("{}G", k / 1_048_576),
        k if k % 1024 == 0 => format!("{}M", k / 1024),
        k => format!("{k}K"),
    }
}

/// The host's default hugepage size in KiB (`vm.nr_hugepages` counts
/// pages of it); 2 MiB when `/proc/meminfo` doesn't say.
fn default_hugepage_kib() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| glidex_ovs::tuning::default_hugepage_kib(&m))
        .filter(|k| *k > 0)
        .unwrap_or(2048)
}

/// Persist and apply the kernel settings VM networking needs (see
/// sysconfig.rs), then initialize OVS-DPDK for the dpdk profile.
/// Reserve the dpdk profile's hugepages (persisted in the sysctl drop-in);
/// a no-op when the host is too small. `configure_host` reports the result.
fn reserve_hugepages() -> Result<()> {
    use sysconfig::NR_HUGEPAGES;
    let mem = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| sysconfig::mem_total_kb(&m))
        .unwrap_or(0);
    let reserved = read_sysctl(NR_HUGEPAGES)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let page_kib = default_hugepage_kib();
    let pages = sysconfig::hugepages_for(mem, reserved, page_kib);
    if sysconfig::pool_mib(pages, page_kib) >= sysconfig::MIN_HUGEPAGE_MIB {
        write_sysctls(&[(NR_HUGEPAGES, pages.to_string())])?;
    }
    Ok(())
}

/// The kernel profile: turn off the DPDK an earlier dpdk profile left on
/// in ovs-vswitchd, so `br-int` goes back to the kernel datapath
/// (spec/09-networking.md §6.2). That restarts ovs-vswitchd, so with bridges
/// it waits for `--allow-ovs-restart`. Returns whether DPDK is off.
fn turn_off_dpdk(
    opts: &Options,
    exec: &glidex_ovs::SystemExec,
    probe: &glidex_ovs::host::ProbeOptions,
) -> bool {
    use glidex_ovs::OvsError;
    match glidex_ovs::install::deinit_dpdk(exec, probe, opts.allow_ovs_restart) {
        Ok(true) => {
            println!(
                "{} OVS-DPDK off (kernel profile); glidex moves br-int to the kernel datapath within a minute",
                "Ready:".green()
            );
            true
        }
        Ok(false) => true,
        Err(OvsError::ConfirmationRequired { impact }) => {
            println!(
                "{} OVS still runs DPDK from an earlier dpdk profile. Turning it off: {}. Re-run with --allow-ovs-restart.",
                "Note:".yellow(),
                impact
            );
            false
        }
        Err(e) => {
            println!("{} OVS-DPDK stays on: {}", "Warning:".yellow(), e);
            false
        }
    }
}

/// `--release-hugepages`: put `vm.nr_hugepages` back to its value before
/// glidex reserved hugepages (else 0) and drop it from the sysctl drop-in.
/// Pages in use (by a running guest) are only given back once freed.
fn release_hugepages() -> Result<()> {
    use sysconfig::NR_HUGEPAGES;
    let Ok(text) = fs::read_to_string(sysconfig::SYSCTL_DROPIN) else {
        println!("{} no hugepages reserved by glidex", "Note:".yellow());
        return Ok(());
    };
    let (value, rest) = sysconfig::release_hugepages(&sysconfig::parse(&text));
    let Some(value) = value else {
        println!("{} no hugepages reserved by glidex", "Note:".yellow());
        return Ok(());
    };
    if rest.is_empty() {
        sudo(&argv(&["rm", "-f", sysconfig::SYSCTL_DROPIN]))?;
    } else {
        sudo_write(sysconfig::SYSCTL_DROPIN, &sysconfig::render(&rest))?;
    }
    sudo(&argv(&[
        "sysctl",
        "-q",
        "-w",
        &format!("{NR_HUGEPAGES}={value}"),
    ]))?;
    let now = read_sysctl(NR_HUGEPAGES).unwrap_or_default();
    println!("{} {} = {}", "Released:".green(), NR_HUGEPAGES, now);
    if now != value {
        println!(
            "{} {} hugepages are still in use; they go back once freed (or after a reboot)",
            "Note:".yellow(),
            now
        );
    }
    Ok(())
}

fn configure_host(
    profile: glidex_ovs::install::Profile,
    opts: &Options,
    ovs_ok: bool,
    exec: &glidex_ovs::SystemExec,
    probe: &glidex_ovs::host::ProbeOptions,
) -> Result<()> {
    use glidex_ovs::OvsError;
    use glidex_ovs::install::{DpdkSettings, Profile, init_dpdk};
    use sysconfig::{IP_FORWARD, NR_HUGEPAGES};

    // NAT networks route VM traffic through this host.
    let mut wanted: Vec<(&str, String)> = vec![(IP_FORWARD, "1".into())];

    let dpdk = profile == Profile::Dpdk;
    let page_kib = default_hugepage_kib();
    if dpdk {
        let mem = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|m| sysconfig::mem_total_kb(&m))
            .unwrap_or(0);
        let reserved = read_sysctl(NR_HUGEPAGES)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let pages = sysconfig::hugepages_for(mem, reserved, page_kib);
        if sysconfig::pool_mib(pages, page_kib) < sysconfig::MIN_HUGEPAGE_MIB {
            println!(
                "{} only {} MiB of RAM; OVS-DPDK needs at least {} MiB of hugepages. Skipping DPDK setup (or use --ovs-profile kernel).",
                "Warning:".yellow(),
                mem / 1024,
                sysconfig::MIN_HUGEPAGE_MIB
            );
            return write_sysctls(&wanted);
        }
        wanted.push((NR_HUGEPAGES, pages.to_string()));
    }
    write_sysctls(&wanted)?;
    if !dpdk {
        // The kernel profile runs no DPDK, also on a host an earlier dpdk
        // profile set up; its hugepages stay unless asked for.
        let dpdk_off = !ovs_ok || turn_off_dpdk(opts, exec, probe);
        if opts.release_hugepages {
            if dpdk_off {
                release_hugepages()?;
            } else {
                println!(
                    "{} hugepages kept: OVS-DPDK is still on, and needs them",
                    "Note:".yellow()
                );
            }
        }
        return Ok(());
    }

    // The kernel reserves what it can find contiguous memory for.
    let got: u64 = read_sysctl(NR_HUGEPAGES)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let got_mib = sysconfig::pool_mib(got, page_kib);
    println!(
        "{} {} hugepages of {} ({} MiB)",
        "Reserved:".green(),
        got,
        size_name(page_kib),
        got_mib
    );
    if got_mib < sysconfig::JUMBO_HUGEPAGE_MIB {
        println!(
            "{} {} MiB of hugepages is too few for jumbo-frame (MTU 9000) vhost-user networks: OVS-DPDK then needs ~3.3 GiB of mempools on top of the guests. Raise vm.nr_hugepages to at least {} MiB of pages.",
            "Note:".yellow(),
            got_mib,
            sysconfig::JUMBO_HUGEPAGE_MIB
        );
    }
    if got_mib < sysconfig::MIN_HUGEPAGE_MIB {
        println!(
            "{} only {} hugepages could be reserved (memory is fragmented). Reboot to apply {}, then re-run the installer.",
            "Warning:".yellow(),
            got,
            sysconfig::SYSCTL_DROPIN
        );
        return Ok(());
    }

    // vfio-pci binds physical NICs for DPDK uplinks.
    let modules = "# Managed by glidex-install\nvfio-pci\n";
    write_if_changed(sysconfig::MODULES_DROPIN, modules)?;
    if !Path::new("/sys/bus/pci/drivers/vfio-pci").exists()
        && let Err(e) = sudo(&argv(&["modprobe", "vfio-pci"]))
    {
        println!("{} could not load vfio-pci: {}", "Note:".yellow(), e);
    }
    let iommu = fs::read_dir("/sys/kernel/iommu_groups")
        .map(|mut d| d.next().is_some())
        .unwrap_or(false);
    if !iommu {
        println!(
            "{} no IOMMU groups: DPDK NIC uplinks need intel_iommu=on / amd_iommu=on (and VT-d/AMD-Vi in firmware; on aarch64, the SMMU).",
            "Note:".yellow()
        );
        println!("      vhost-user and AF_XDP don't need it.");
    }
    if !ovs_ok {
        return Ok(());
    }

    let total_mem = sysconfig::socket_mem_mb(got_mib, page_kib);
    // Without an explicit mask, spread PMDs and socket memory over the
    // NUMA nodes that have hugepages (glidex_ovs::tuning).
    let plan = glidex_ovs::tuning::plan(&glidex_ovs::tuning::read_topology(exec));
    let (socket_mem, auto_plan) = match (&opts.pmd_cpu_mask, plan) {
        (None, Some(p)) => (p.socket_mem(total_mem), Some(p)),
        _ => (total_mem.to_string(), None),
    };
    if let Some(p) = &auto_plan {
        println!(
            "{} PMD threads on CPUs {:?} (mask {}), NUMA nodes {:?}; CPUs {:?} left for the OS and OVS's other threads",
            "Plan:".green(),
            p.pmd_cpus,
            p.pmd_mask(),
            p.nodes,
            p.lcore_cpus
        );
    }
    let settings = DpdkSettings {
        socket_mem: socket_mem.clone(),
        pmd_cpu_mask: opts.pmd_cpu_mask.clone(),
        confirm: opts.allow_ovs_restart,
    };
    match init_dpdk(exec, probe, &settings) {
        Ok(()) => println!(
            "{} OVS-DPDK ({} MiB socket memory)",
            "Ready:".green(),
            socket_mem
        ),
        Err(OvsError::ConfirmationRequired { impact }) => {
            println!("{} DPDK init: {}", "Skipped:".yellow(), impact);
            println!("      Re-run with --allow-ovs-restart (or run `gxctl ovs dpdk-init`).");
        }
        Err(e) => bail!("OVS-DPDK init failed: {}", e),
    }
    Ok(())
}

/// Merge `wanted` into the sysctl drop-in (keeping previously recorded
/// original values) and apply it, unless it is already in place.
fn write_sysctls(wanted: &[(&str, String)]) -> Result<()> {
    if wanted.is_empty() {
        return Ok(());
    }
    let existing = fs::read_to_string(sysconfig::SYSCTL_DROPIN).ok();
    let settings = sysconfig::merge(existing.as_deref(), wanted, read_sysctl);
    let rendered = sysconfig::render(&settings);
    let live = wanted
        .iter()
        .all(|(k, v)| read_sysctl(k).as_deref() == Some(v.as_str()));
    if existing.as_deref() == Some(rendered.as_str()) && live {
        return Ok(());
    }
    sudo_write(sysconfig::SYSCTL_DROPIN, &rendered)?;
    sudo(&argv(&["sysctl", "-q", "-p", sysconfig::SYSCTL_DROPIN]))?;
    for (key, value) in wanted {
        println!("{} {} = {}", "Set:".green(), key, value);
    }
    Ok(())
}

// --- systemd ---

fn unit_enabled(unit: &str) -> bool {
    succeeds("systemctl", &["is-enabled", "--quiet", unit])
}

fn unit_active(unit: &str) -> bool {
    succeeds("systemctl", &["is-active", "--quiet", unit])
}

fn enable_unit(unit: &str) -> Result<()> {
    if !succeeds("systemctl", &["is-enabled", "--quiet", unit]) {
        sudo(&argv(&["systemctl", "enable", unit]))?;
    }
    Ok(())
}

/// Fill in the control-plane unit template (packaging/*.service.in).
fn render_control_plane_unit(
    template: &str,
    user: &str,
    home: &Path,
    bin: &Path,
    groups: &[&str],
) -> String {
    template
        .replace("@USER@", user)
        .replace("@HOME@", &home.to_string_lossy())
        .replace("@BIN@", &bin.to_string_lossy())
        .replace("@GROUPS@", &groups.join(" "))
}

/// Supplementary groups for the control plane: only ones that exist, since
/// systemd refuses to start a unit naming a missing group.
fn control_plane_groups(exists: impl Fn(&str) -> bool) -> Vec<&'static str> {
    ["kvm"].into_iter().filter(|g| exists(g)).collect()
}

/// The control plane's own unit adds `glidex-check`, so it can hand the
/// image check its work directory (spec/36-image-service.md I5); VM units
/// don't get it.
fn control_plane_unit_groups(exists: impl Fn(&str) -> bool) -> Vec<&'static str> {
    let mut groups = control_plane_groups(&exists);
    if exists(CHECK_USER) {
        groups.push(CHECK_USER);
    }
    groups
}

/// Something answers on `addr` (e.g. a control plane started by hand).
fn port_in_use(addr: &str) -> bool {
    addr.parse().ok().is_some_and(|a| {
        std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_millis(500)).is_ok()
    })
}

/// Running or paused VMs per the local control plane; `None` if it can't
/// be asked.
fn active_vms() -> Option<usize> {
    // As root on api.sock (break-glass: sees every project); the loopback
    // API answers only for a control plane from before authentication.
    let unix = [
        "curl",
        "-fsS",
        "--max-time",
        "5",
        "--unix-socket",
        API_SOCKET,
        "http://localhost/vms",
    ];
    let body = if is_root() {
        run_capture(unix[0], &unix[1..]).ok()
    } else {
        let mut args = vec!["-n"];
        args.extend(unix);
        run_capture("sudo", &args).ok()
    }
    .or_else(|| {
        run_capture(
            "curl",
            &[
                "-fsS",
                "--max-time",
                "5",
                &format!("http://{}/vms", API_ADDR),
            ],
        )
        .ok()
    })?;
    count_active_vms(&body)
}

fn count_active_vms(body: &str) -> Option<usize> {
    let vms: Vec<serde_json::Value> = serde_json::from_str(body).ok()?;
    Some(
        vms.iter()
            .filter(|v| matches!(v["state"].as_str(), Some("running" | "paused")))
            .count(),
    )
}

/// The `User=` of an existing unit file.
fn unit_user(unit_text: &str) -> Option<&str> {
    unit_text
        .lines()
        .find_map(|l| l.strip_prefix("User="))
        .map(str::trim)
}

#[derive(Debug, PartialEq, Eq)]
enum PamAction {
    Write,
    UpToDate,
    /// The file exists without our marker: an administrator's.
    KeepLocal,
}

fn pam_action(existing: Option<&str>, ours: &str) -> PamAction {
    match existing {
        None => PamAction::Write,
        Some(t) if t == ours => PamAction::UpToDate,
        Some(t) if t.contains(PAM_MARKER) => PamAction::Write,
        Some(_) => PamAction::KeepLocal,
    }
}

/// packaging/glidex.pam is written for Debian/Ubuntu (`@include common-*`);
/// distributions without those files (Fedora/RHEL, Arch) include
/// `system-auth` instead.
fn render_pam(template: &str, debian_style: bool) -> String {
    if debian_style {
        return template.to_string();
    }
    template
        .replace("@include common-auth", "auth     include  system-auth")
        .replace("@include common-account", "account  include  system-auth")
}

/// `stat -c '%a %U:%G'` output of the policy directory, if it is right.
fn policy_dir_ok(stat: Option<&str>) -> bool {
    stat.map(str::trim) == Some(&format!("750 root:{}", NETD_GROUP))
}

/// /etc/glidex/gxctl.json for a default server `url`.
fn gxctl_system_config(url: &str) -> String {
    format!("{}\n", serde_json::json!({ "default_url": url }))
}

/// Configuration for the services (spec/11-security.md §5.3, §13):
/// /etc/pam.d/glidex (unless an administrator took it over), a default
/// /etc/glidex/authd.json (once), control-plane.json.example (never
/// control-plane.json itself: defaults apply), and the site policy
/// directory.
fn install_service_config(opts: &Options, changed: &mut Changes) -> Result<()> {
    section("Configuration");
    let root = workspace_root();
    let template =
        fs::read_to_string(root.join("packaging/glidex.pam")).context("packaging/glidex.pam")?;
    let debian_style = Path::new("/etc/pam.d/common-auth").exists()
        || !Path::new("/etc/pam.d/system-auth").exists();
    let pam = render_pam(&template, debian_style);
    match pam_action(fs::read_to_string(PAM_FILE).ok().as_deref(), &pam) {
        PamAction::Write => {
            sudo_write(PAM_FILE, &pam)?;
            println!("{} {}", "Updated:".green(), PAM_FILE);
        }
        PamAction::UpToDate => println!("{} {}", "Up to date:".green(), PAM_FILE),
        PamAction::KeepLocal => println!(
            "{} {} has local changes (no \"{}\" line); leaving it alone.",
            "Kept:".yellow(),
            PAM_FILE,
            PAM_MARKER
        ),
    }
    if let Some(u) = &opts.gxctl_default_url {
        let text = gxctl_system_config(u);
        if fs::read_to_string(GXCTL_SYSTEM_CONFIG).ok().as_deref() == Some(text.as_str()) {
            println!("{} {}", "Up to date:".green(), GXCTL_SYSTEM_CONFIG);
        } else {
            sudo_write(GXCTL_SYSTEM_CONFIG, &text)?;
            println!("{} {}", "Updated:".green(), GXCTL_SYSTEM_CONFIG);
        }
    }
    if Path::new(AUTHD_CONFIG).exists() {
        println!("{} {} (not overwritten)", "Kept:".green(), AUTHD_CONFIG);
    } else {
        sudo_write(AUTHD_CONFIG, AUTHD_CONFIG_DEFAULT)?;
        println!("{} {}", "Created:".green(), AUTHD_CONFIG);
    }
    let current = fs::read_to_string(STORD_CONFIG).ok();
    if let Some(text) = stord_config(current.as_deref(), &opts.stord_allow_vgs)? {
        sudo_write(STORD_CONFIG, &text)?;
        changed.stord_config = true;
        println!("{} {}", "Updated:".green(), STORD_CONFIG);
    }
    if install_if_changed(
        &root.join("packaging/control-plane.json.example"),
        CP_CONFIG_EXAMPLE,
        "0644",
    )? {
        println!("{} {}", "Updated:".green(), CP_CONFIG_EXAMPLE);
    }
    let stat = run_capture("stat", &["-c", "%a %U:%G", POLICY_DIR]).ok();
    if !policy_dir_ok(stat.as_deref()) {
        sudo(&argv(&[
            "install", "-d", "-m", "0750", "-o", "root", "-g", NETD_GROUP, POLICY_DIR,
        ]))?;
        println!(
            "{} {} (root:{} 0750)",
            "Ready:".green(),
            POLICY_DIR,
            NETD_GROUP
        );
    }
    // Datastores are mounted here, each owned by glidex; the root itself is
    // root's, so only an operator adds one.
    if !Path::new(DATASTORE_ROOT).is_dir() {
        sudo(&argv(&[
            "install",
            "-d",
            "-m",
            "0755",
            "-o",
            "root",
            "-g",
            "root",
            DATASTORE_ROOT,
        ]))?;
        println!(
            "{} {} (mount datastores under it)",
            "Ready:".green(),
            DATASTORE_ROOT
        );
    }
    Ok(())
}

/// stord.json with `add` in its `allowed_vgs`: `None` when nothing changes.
/// Without the file it is written only when there is something to allow,
/// so a host without LVM never gets one (no volume group is the default).
fn stord_config(current: Option<&str>, add: &[String]) -> Result<Option<String>> {
    let mut v: serde_json::Value = match current {
        Some(t) => serde_json::from_str(t).with_context(|| format!("{STORD_CONFIG}: not JSON"))?,
        None if add.is_empty() => return Ok(None),
        None => serde_json::json!({}),
    };
    let obj = v
        .as_object_mut()
        .with_context(|| format!("{STORD_CONFIG}: not a JSON object"))?;
    let list = obj
        .entry("allowed_vgs")
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .with_context(|| format!("{STORD_CONFIG}: allowed_vgs is not a list"))?;
    let before = list.len();
    for vg in add {
        if !list.iter().any(|x| x == vg.as_str()) {
            list.push(serde_json::json!(vg));
        }
    }
    if current.is_some() && list.len() == before {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string_pretty(&v)? + "\n"))
}

/// What to do with glidex-authd's units: (start or restart the socket,
/// try-restart the service).
fn authd_actions(
    socket_active: bool,
    socket_changed: bool,
    service_changed: bool,
) -> Vec<Vec<String>> {
    let mut cmds = Vec::new();
    if !socket_active {
        cmds.push(argv(&["systemctl", "start", "glidex-authd.socket"]));
    } else if socket_changed {
        cmds.push(argv(&["systemctl", "restart", "glidex-authd.socket"]));
    }
    if service_changed {
        // Only if it is running; otherwise the next connection starts it.
        cmds.push(argv(&["systemctl", "try-restart", "glidex-authd.service"]));
    }
    cmds
}

/// Whether this run wants Pylon on: a local build (`--pylon-from`) is on
/// for this run, otherwise the saved `with_pylon`. `None` is a host from
/// before P11, which keeps glidex-pylond running as it was.
fn pylon_choice(opts: &Options) -> Option<bool> {
    if opts.pylon_from.is_some() {
        Some(true)
    } else {
        opts.with_pylon
    }
}

/// The systemctl commands for glidex-pylond on a host with its binary
/// (#689). With Pylon off it is stopped and disabled, binaries kept, so an
/// operator's "off for now" survives upgrades; otherwise it is enabled, and
/// restarted when it isn't running or its binary or unit changed (`stale`).
fn pylond_actions(
    pylon: Option<bool>,
    enabled: bool,
    active: bool,
    stale: bool,
) -> Vec<Vec<String>> {
    let unit = "glidex-pylond.service";
    let mut cmds = Vec::new();
    if pylon == Some(false) {
        if enabled || active {
            cmds.push(argv(&["systemctl", "disable", "--now", unit]));
        }
        return cmds;
    }
    if !enabled {
        cmds.push(argv(&["systemctl", "enable", unit]));
    }
    if stale || !active {
        cmds.push(argv(&["systemctl", "restart", unit]));
    }
    cmds
}

/// systemd units so glidex comes up at boot: Open vSwitch → glidex-netd
/// (reconciles bridges, DPDK binding, IP migrations, NAT) → control plane
/// (as `glidex`) → web UI (as `glidex-ui`), plus the socket-activated
/// glidex-authd (root).
/// Returns what the Tailscale certificate step did (`None` without systemd).
fn install_services(
    changed: &Changes,
    pylon: Option<bool>,
    invoking: Option<&str>,
    user_home: &Path,
    tailscale_cert: bool,
    ts_node: Option<&tailscale::Node>,
) -> Result<Option<tailscale::Applied>> {
    section("Services (systemd)");
    if !Path::new("/run/systemd/system").exists() {
        println!("{}", "systemd is not running here; skipping".yellow());
        return Ok(None);
    }
    let root = workspace_root();
    let previous_user = fs::read_to_string(CONTROL_PLANE_UNIT)
        .ok()
        .and_then(|t| unit_user(&t).map(str::to_string));

    let template = fs::read_to_string(root.join("packaging/glidex-control-plane.service.in"))
        .context("packaging/glidex-control-plane.service.in")?;
    let unit = render_control_plane_unit(
        &template,
        SERVICE_USER,
        Path::new(SERVICE_HOME),
        &Path::new(BIN_DIR).join("glidex-control-plane"),
        &control_plane_unit_groups(group_exists),
    );
    let previous_unit = fs::read_to_string(CONTROL_PLANE_UNIT).ok();
    let cp_unit_changed = write_if_changed(CONTROL_PLANE_UNIT, &unit)?;
    let vm_units_changed = install_vm_units(&root)?;
    let ui_unit_changed =
        install_if_changed(&root.join("packaging/glidex-ui.service"), UI_UNIT, "0644")?;
    // With networking only (its binary is there then).
    let metad = Path::new(BIN_DIR).join("glidex-metad").exists();
    let metad_unit_changed = metad
        && install_if_changed(
            &root.join("packaging/glidex-metad.service"),
            METAD_UNIT,
            "0644",
        )?;
    let authd_socket_changed = install_if_changed(
        &root.join("packaging/glidex-authd.socket"),
        AUTHD_SOCKET_UNIT,
        "0644",
    )?;
    let authd_service_changed = install_if_changed(
        &root.join("packaging/glidex-authd.service"),
        AUTHD_SERVICE_UNIT,
        "0644",
    )?;
    let stord_unit_changed = install_if_changed(
        &root.join("packaging/glidex-stord.service"),
        STORD_UNIT,
        "0644",
    )?;
    let kvm_cpuid_unit_changed = install_if_changed(
        &root.join("packaging/glidex-kvm-cpuid.service"),
        KVM_CPUID_UNIT,
        "0644",
    )?;
    let pylond_unit = root.join("packaging/glidex-pylond.service");
    let pylond_installed =
        pylond_unit.exists() && Path::new(&format!("{}/pylond", BIN_DIR)).exists();
    let pylond_unit_changed =
        pylond_installed && install_if_changed(&pylond_unit, PYLOND_UNIT, "0644")?;
    let ts = tailscale::apply(tailscale_cert, ts_node)?;
    if cp_unit_changed
        || stord_unit_changed
        || kvm_cpuid_unit_changed
        || ui_unit_changed
        || metad_unit_changed
        || authd_socket_changed
        || authd_service_changed
        || vm_units_changed
        || pylond_unit_changed
        || ts.reload
    {
        sudo(&argv(&["systemctl", "daemon-reload"]))?;
    }
    // Before the UI (re)starts, so its first fetch finds the permission.
    if ts.restart_tailscaled {
        tailscale::restart_tailscaled()?;
    }
    if vm_units_changed {
        apply_vm_accounting();
    }
    enable_unit("glidex-authd.socket")?;
    enable_unit("glidex-stord.service")?;
    enable_unit("glidex-kvm-cpuid.service")?;
    // Again now, not only at boot: a new shim may read more, and the control
    // plane (re)started below reports the file (spec/32 decision 11). On
    // aarch64 it says whether KVM offers EL2 (decision 23).
    sudo(&argv(&["systemctl", "restart", "glidex-kvm-cpuid.service"]))?;
    enable_unit("glidex-control-plane.service")?;
    enable_unit("glidex-ui.service")?;
    if metad {
        enable_unit("glidex-metad.service")?;
    }

    // glidex-authd first, so the control plane finds its socket.
    for cmd in authd_actions(
        unit_active("glidex-authd.socket"),
        authd_socket_changed,
        authd_service_changed || changed.authd,
    ) {
        sudo(&cmd)?;
    }
    println!(
        "{} glidex-authd.socket (/run/glidex-authd/auth.sock)",
        "Running:".green()
    );
    // glidex-stord before the control plane too. Restarting it is safe: it
    // keeps no state, and running VMs hold their devices open.
    let stord = "glidex-stord.service";
    if changed.stord || changed.stord_config || stord_unit_changed || !unit_active(stord) {
        sudo(&argv(&["systemctl", "restart", stord]))?;
    }
    println!(
        "{} glidex-stord (/run/glidex-stord/stord.sock)",
        "Running:".green()
    );

    if pylond_installed {
        let pylond = "glidex-pylond.service";
        for cmd in pylond_actions(
            pylon,
            unit_enabled(pylond),
            unit_active(pylond),
            changed.pylond || pylond_unit_changed,
        ) {
            sudo(&cmd)?;
        }
        if pylon == Some(false) {
            println!(
                "{} {} stopped and disabled; binaries kept (--with-pylon turns it back on)",
                "Pylon off:".yellow(),
                pylond
            );
        } else {
            println!("{} {} (/run/pylon/pylond.sock)", "Running:".green(), pylond);
        }
    }

    // Control plane: VMs run in their own units and survive a restart. A
    // control plane from before that still stops every VM when it stops,
    // so that one upgrade waits while VMs run.
    let cp = "glidex-control-plane.service";
    let cp_stale = changed.control_plane || cp_unit_changed;
    let legacy_running = previous_unit
        .as_deref()
        .is_some_and(|u| u.contains(LEGACY_CP_MARKER));
    if !unit_active(cp) {
        if port_in_use(API_ADDR) {
            println!(
                "{} something else listens on {} (a control plane started by hand?). Stop it, then: sudo systemctl start {}",
                "Not started:".yellow(),
                API_ADDR,
                cp
            );
        } else {
            sudo(&argv(&["systemctl", "start", cp]))?;
            println!("{} {} (as {})", "Started:".green(), cp, SERVICE_USER);
        }
    } else if cp_stale {
        match (legacy_running, active_vms()) {
            (false, _) | (true, Some(0)) => {
                sudo(&argv(&["systemctl", "restart", cp]))?;
                println!(
                    "{} {} (as {}); running VMs keep running",
                    "Restarted:".green(),
                    cp,
                    SERVICE_USER
                );
            }
            (true, n) => println!(
                "{} {} has {} running VM(s), and the running release stops VMs when it stops. \
                 This upgrade stops them once; later ones leave VMs running. Restart it when convenient: sudo systemctl restart {}",
                "Not restarted:".yellow(),
                cp,
                n.map_or("possibly".to_string(), |n| n.to_string()),
                cp
            ),
        }
    } else {
        println!("{} {}", "Running:".green(), cp);
    }

    // Web UI: stateless, restart freely.
    let ui = "glidex-ui.service";
    if !unit_active(ui) && port_in_use(UI_ADDR) {
        println!(
            "{} something else listens on {} (a dev server?). Stop it, then: sudo systemctl start {}",
            "Not started:".yellow(),
            UI_ADDR,
            ui
        );
    } else if !unit_active(ui) || changed.ui || ui_unit_changed || ts.ui_dropin_changed {
        sudo(&argv(&["systemctl", "restart", ui]))?;
        println!(
            "{} {} on https://{}:5173",
            "Started:".green(),
            ui,
            host_name()
        );
    } else {
        println!("{} {}", "Running:".green(), ui);
    }

    // The metadata endpoint: stateless, after the control plane (its
    // metad.sock) and netd (its rules).
    let md = "glidex-metad.service";
    if metad {
        if !unit_active(md) || changed.metad || metad_unit_changed || changed.control_plane {
            sudo(&argv(&["systemctl", "restart", md]))?;
            println!("{} {}", "Started:".green(), md);
        } else {
            println!("{} {}", "Running:".green(), md);
        }
    }

    // The control plane used to run as the installing user, on its ~/.glidex.
    if let (Some(prev), Some(me)) = (previous_user.as_deref(), invoking)
        && prev == me
        && user_home.join(".glidex/glidex.db").exists()
    {
        println!(
            "{} the control plane now runs as '{}' with its data in {}/.glidex. Your earlier VMs, images and credentials in {} were not moved.",
            "Note:".yellow(),
            SERVICE_USER,
            SERVICE_HOME,
            user_home.join(".glidex").display()
        );
    }
    Ok(Some(ts))
}

/// The VM unit template, its slice, the polkit rule and the shim's
/// allowlist (spec/12-reconciliation.md §13). Returns whether a unit changed.
fn install_vm_units(root: &Path) -> Result<bool> {
    let template = fs::read_to_string(root.join("packaging/glidex-vm@.service.in"))
        .context("packaging/glidex-vm@.service.in")?;
    let unit = render_control_plane_unit(
        &template,
        SERVICE_USER,
        Path::new(SERVICE_HOME),
        &Path::new(BIN_DIR).join("glidex-vm-shim"),
        &control_plane_groups(group_exists),
    );
    let mut changed = write_if_changed(VM_UNIT, &unit)?;
    changed |= install_if_changed(&root.join("packaging/glidex-vms.slice"), VMS_SLICE, "0644")?;
    let check = fs::read_to_string(root.join("packaging/glidex-image-check@.service.in"))
        .context("packaging/glidex-image-check@.service.in")?;
    let check = render_control_plane_unit(
        &check,
        SERVICE_USER,
        Path::new(SERVICE_HOME),
        &Path::new(BIN_DIR).join("glidex-image-check"),
        &[],
    );
    if write_if_changed(IMAGE_CHECK_UNIT, &check)? {
        println!("{} {}", "Updated:".green(), IMAGE_CHECK_UNIT);
        changed = true;
    }
    let rule = fs::read_to_string(root.join("packaging/50-glidex-vm.rules.in"))
        .context("packaging/50-glidex-vm.rules.in")?;
    if write_if_changed(POLKIT_RULE, &render_polkit_rule(&rule, SERVICE_USER))? {
        println!("{} {}", "Updated:".green(), POLKIT_RULE);
    }
    if write_if_changed(SHIM_ALLOWLIST, &shim_allowlist(|p| Path::new(p).exists()))? {
        println!("{} {}", "Updated:".green(), SHIM_ALLOWLIST);
    }
    if changed {
        println!("{} {} and {}", "Updated:".green(), VM_UNIT, VMS_SLICE);
    }
    // A unit systemd would refuse surfaces now, not at the first VM start.
    // Not fatal: the check also complains about things it can't know yet.
    if let Err(e) = run_capture(
        "systemd-analyze",
        &[
            "verify",
            VM_UNIT,
            VMS_SLICE,
            IMAGE_CHECK_UNIT,
            CONTROL_PLANE_UNIT,
        ],
    ) {
        println!("{} systemd-analyze verify: {}", "Warning:".yellow(), e);
    }
    Ok(changed)
}

/// Running VMs keep the unit settings they started with: give them the
/// template's accounting now, so metering sees their I/O without a
/// restart (`--runtime`: gone at reboot, when the template applies).
fn apply_vm_accounting() {
    let Ok(out) = run_capture(
        "systemctl",
        &[
            "list-units",
            "glidex-vm@*",
            "--state=active",
            "--no-legend",
            "--plain",
        ],
    ) else {
        return;
    };
    for unit in running_vm_units(&out) {
        let r = sudo(&argv(&[
            "systemctl",
            "set-property",
            "--runtime",
            &unit,
            "IOAccounting=yes",
            "MemoryAccounting=yes",
        ]));
        if let Err(e) = r {
            println!("{} accounting for {}: {}", "Warning:".yellow(), unit, e);
        }
    }
}

/// Unit names from `systemctl list-units --no-legend --plain`.
fn running_vm_units(list: &str) -> Vec<String> {
    list.lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|u| u.starts_with("glidex-vm@") && u.ends_with(".service"))
        .map(String::from)
        .collect()
}

fn render_polkit_rule(template: &str, user: &str) -> String {
    template.replace("@USER@", user)
}

/// `/etc/glidex/vm-shim.json`: the installed hypervisors.
fn shim_allowlist(exists: impl Fn(&str) -> bool) -> String {
    let qemu = format!("qemu-system-{}", std::env::consts::ARCH);
    let candidates = [
        "/usr/local/bin/cloud-hypervisor".to_string(),
        "/usr/bin/cloud-hypervisor".to_string(),
        format!("/usr/bin/{}", qemu),
        format!("/usr/local/bin/{}", qemu),
        "/usr/local/bin/pylon".to_string(),
        "/usr/bin/pylon".to_string(),
    ];
    let list: Vec<&String> = candidates.iter().filter(|p| exists(p)).collect();
    serde_json::to_string_pretty(&serde_json::json!({ "hypervisors": list })).unwrap_or_default()
        + "\n"
}

/// The name the services' certificates are made for first (the FQDN when
/// the resolver knows it).
fn host_name() -> String {
    glidex_tls::LocalNames::discover()
        .dns
        .into_iter()
        .next()
        .unwrap_or_else(|| "localhost".into())
}

/// SHA-256 fingerprint of a service's certificate, waiting a few seconds
/// for a service that is still generating it. The certificate isn't
/// secret, but the UI's state directory is private: read it as root.
fn cert_fingerprint(path: &str) -> Option<String> {
    for _ in 0..10 {
        let pem = std::fs::read(path).ok().or_else(|| {
            if is_root() {
                None
            } else {
                run_capture("sudo", &["-n", "cat", path])
                    .ok()
                    .map(String::into_bytes)
            }
        });
        if let Some(fp) = pem.as_deref().and_then(glidex_tls::fingerprint_pem) {
            return Some(fp);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    None
}

/// `tailscale`: the feature is on, with the node's ts.net name if known.
fn print_usage(opts: &Options, tailscale: Option<&Option<String>>) {
    section("Quick Start");
    println!();
    if opts.services {
        println!(
            "glidex runs as systemd services (control plane as '{}', web UI as '{}'):",
            SERVICE_USER, UI_USER
        );
        match tailscale {
            Some(Some(domain)) => {
                let url = format!("https://{}:5173", domain);
                // The first certificate can take a minute to be issued.
                if tailscale::served_trusted(UI_ADDR, domain, std::time::Duration::from_secs(60)) {
                    println!("     web UI:  {} (Tailscale certificate)", url.green());
                } else {
                    println!(
                        "     web UI:  {} (Tailscale certificate not served yet; see journalctl -u glidex-ui)",
                        url.yellow()
                    );
                }
            }
            Some(None) => println!(
                "     web UI:  Tailscale certificate on, but tailscaled reports no certificate domains \
                 (enable HTTPS certificates for the tailnet); see journalctl -u glidex-ui"
            ),
            None => {}
        }
        let host = host_name();
        println!("     web UI:  {}", format!("https://{}:5173", host).green());
        println!(
            "     API:     {} (members of {}), {} (tokens)",
            API_SOCKET.green(),
            USERS_GROUP,
            format!("https://{}:8841", host).green()
        );
        // Self-signed by default: what the browser's warning should show.
        for (what, path) in [("web UI", UI_CERT), ("API", CP_CERT)] {
            if let Some(fp) = cert_fingerprint(path) {
                println!("     {} certificate SHA-256: {}", what, fp);
            }
        }
        println!(
            "     Both listen on every address over HTTPS; the installer does not change the firewall."
        );
        println!(
            "     status:  {}",
            "systemctl status glidex-control-plane glidex-ui glidex-authd.socket".green()
        );
        println!(
            "     config:  {} (copy to control-plane.json to change defaults)",
            CP_CONFIG_EXAMPLE
        );
    } else {
        println!("1. Start the control plane server:");
        println!("     {}", "glidex-control-plane".green());
        println!();
        println!("2. (Optional) Start the web UI in another terminal:");
        println!("     {}", "glidex-ui".green());
        println!(
            "     Then open https://localhost:5173 (a self-signed certificate; glidex-ui logs its fingerprint)"
        );
    }
    println!();
    println!("Use the interactive CLI:");
    println!("     {}", "gxctl".green());
    println!();
    println!("Re-run the installer any time to update glidex and its dependencies.");
    println!("{}", "Installation complete!".green().bold());
}

#[cfg(test)]
mod tests {
    fn names(v: &[&str]) -> std::collections::BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// The installed build's own assets are kept, less what the new build
    /// has; those it kept from the build before are not (one build back).
    #[test]
    fn the_installed_build_s_own_assets_are_kept_one_build_back() {
        let present = names(&[
            "app-1.js",
            "app-1.js.br",
            "term-1.js",
            "app-0.js",
            "same.wasm",
        ]);
        let new = names(&["app-2.js", "app-2.js.br", "same.wasm"]);
        let own = "app-1.js\napp-1.js.br\nterm-1.js\nsame.wasm\n";
        assert_eq!(
            super::assets_to_keep(Some(own), &present, &new),
            ["app-1.js", "app-1.js.br", "term-1.js"]
        );
        // Installed before the list was kept: all of it, once.
        assert_eq!(
            super::assets_to_keep(None, &present, &new),
            ["app-0.js", "app-1.js", "app-1.js.br", "term-1.js"]
        );
        // A name the list has but the directory doesn't: not copied.
        assert_eq!(
            super::assets_to_keep(Some("gone.js\n"), &names(&[]), &new),
            Vec::<String>::new()
        );
    }

    /// The build counts as installed with the previous build's assets
    /// beside it, not when a file differs or its list is missing.
    #[test]
    fn a_build_is_installed_with_the_previous_one_s_assets_beside_it() {
        let dist = tempfile::tempdir().unwrap();
        let inst = tempfile::tempdir().unwrap();
        for d in [dist.path(), inst.path()] {
            std::fs::create_dir(d.join("assets")).unwrap();
            std::fs::write(d.join("index.html"), "<html>2</html>").unwrap();
            std::fs::write(d.join("assets/app-2.js"), "two").unwrap();
        }
        assert!(!super::holds_build(dist.path(), inst.path()), "no list");
        std::fs::write(inst.path().join(super::UI_OWN_ASSETS), "app-2.js\n").unwrap();
        assert!(super::holds_build(dist.path(), inst.path()));
        std::fs::write(inst.path().join("assets/app-1.js"), "one").unwrap();
        assert!(super::holds_build(dist.path(), inst.path()), "kept assets");
        std::fs::write(inst.path().join("index.html"), "<html>1</html>").unwrap();
        assert!(!super::holds_build(dist.path(), inst.path()), "changed");
    }

    #[test]
    fn the_join_waits_for_the_socket_to_accept_not_to_exist() {
        use std::os::unix::net::UnixListener;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api.sock");
        // A socket file nobody listens on: what a restart leaves behind.
        // Made with mknod rather than by dropping a listener: a process
        // another test spawns holds a copy of every open descriptor until
        // it execs, and a connect to the dropped listener then succeeds.
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c` is a NUL-terminated path that outlives the call.
        let made = unsafe { libc::mknod(c.as_ptr(), libc::S_IFSOCK | 0o600, 0) };
        assert_eq!(made, 0, "mknod: {}", std::io::Error::last_os_error());
        assert!(path.exists());
        assert!(!super::wait_until_listening(
            &path,
            Duration::from_millis(300)
        ));
        let bind = path.clone();
        let late = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            std::fs::remove_file(&bind).unwrap();
            UnixListener::bind(&bind).unwrap()
        });
        assert!(super::wait_until_listening(&path, Duration::from_secs(10)));
        drop(late.join().unwrap());
    }

    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// `--datastore` and `--local-datastore` are registered once, never
    /// saved; a malformed one is refused (spec/24-storage.md S13).
    #[test]
    fn datastores_to_register_are_one_time() {
        let o = Options::parse(
            None,
            &args(&[
                "--datastore",
                "nfs=/srv/glidex/nfs",
                "--local-datastore",
                "ssd=/srv/glidex/ssd",
                "--datastore-default",
            ]),
        )
        .unwrap();
        assert_eq!(
            o.datastores,
            [
                DatastoreReg {
                    name: "nfs".into(),
                    path: "/srv/glidex/nfs".into(),
                    shared: true
                },
                DatastoreReg {
                    name: "ssd".into(),
                    path: "/srv/glidex/ssd".into(),
                    shared: false
                },
            ]
        );
        assert!(o.datastore_default);
        assert!(!o.render().contains("datastore"), "{}", o.render());
        for bad in ["nfs", "=/srv/glidex/x", "nfs=relative"] {
            assert!(
                Options::parse(None, &args(&["--datastore", bad])).is_err(),
                "{bad}"
            );
        }
    }

    /// A node at a new address rejoins with it (spec/14-clustering.md D37):
    /// `--advertise` and `--tunnel-ip` go with `--rejoin`, and neither is saved.
    #[test]
    fn a_rejoin_takes_a_new_address() {
        let o = Options::parse(
            None,
            &args(&[
                "--rejoin",
                "192.0.2.11:8842",
                "--advertise",
                "198.51.100.7:8842",
                "--tunnel-ip",
                "198.51.100.7",
            ]),
        )
        .unwrap();
        let j = o.join.as_ref().unwrap();
        assert!(j.rejoin);
        assert_eq!(j.server, "192.0.2.11:8842");
        assert_eq!(j.advertise.as_deref(), Some("198.51.100.7:8842"));
        assert_eq!(j.tunnel_ip.as_deref(), Some("198.51.100.7"));
        assert!(!o.render().contains("198.51.100.7"), "{}", o.render());
        // An agent rejoins offline with them; the token is never an argument.
        assert_eq!(
            rejoin_offline_args(j),
            [
                "--rejoin-offline",
                "--server",
                "192.0.2.11:8842",
                "--advertise",
                "198.51.100.7:8842",
                "--tunnel-ip",
                "198.51.100.7"
            ]
        );
        assert!(Options::parse(None, &args(&["--tunnel-ip", "198.51.100.7"])).is_err());
    }

    /// The mounts offered: directly under the root, not yet a datastore.
    #[test]
    fn unregistered_mounts_are_those_under_the_root() {
        let mountinfo = "\
22 1 8:1 / / rw - ext4 /dev/sda1 rw
40 22 0:50 / /srv/glidex/nfs rw - nfs4 fs:/export rw
41 22 0:51 / /srv/glidex/done rw - nfs4 fs:/other rw
42 22 0:52 / /srv/glidex/deep/er rw - nfs4 fs:/deep rw
43 22 0:53 / /srv/glidex/with\\040space rw - cephfs x rw
44 22 0:54 / /mnt/elsewhere rw - nfs4 fs:/e rw
";
        let found = unregistered_mounts(mountinfo, "/srv/glidex", |p| p.ends_with("/done"));
        assert_eq!(found, ["/srv/glidex/nfs", "/srv/glidex/with space"]);
    }

    #[test]
    fn vfio_devices_and_sriov_are_saved_and_cleared() {
        let o = Options::parse(
            None,
            &args(&[
                "--vfio-devices",
                "a100, 0000:87:00.0",
                "--sriov",
                "0000:61:00.0=8",
                "--sriov",
                "0000:61:00.0=4,0000:62:00.0=2",
                "--now",
            ]),
        )
        .unwrap();
        assert_eq!(o.vfio_devices, ["a100", "0000:87:00.0"]);
        assert_eq!(
            o.sriov,
            [
                ("0000:61:00.0".to_string(), 4),
                ("0000:62:00.0".to_string(), 2)
            ],
            "the last count for a PF wins"
        );
        assert!(o.vfio_now);
        // Saved for re-runs, except --now.
        let again = Options::parse(Some(&o.render()), &[]).unwrap();
        assert_eq!(
            (again.vfio_devices.clone(), again.sriov.clone()),
            (o.vfio_devices.clone(), o.sriov.clone())
        );
        assert!(!again.vfio_now);
        let off = Options::parse(Some(&o.render()), &args(&["--no-vfio-devices"])).unwrap();
        assert!(off.vfio_devices.is_empty() && off.sriov.is_empty());
        assert!(!off.render().contains("vfio_devices") && !off.render().contains("sriov"));
        for bad in [
            &["--sriov", "0000:61:00.0"][..],
            &["--sriov", "nope=2"],
            &["--sriov", "0000:61:00.0=x"],
            &["--vfio-devices", " , "],
        ] {
            assert!(Options::parse(None, &args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn boot_devices_take_pools_as_their_match_and_addresses_as_they_are() {
        let cp = r#"{"pci":{"pools":[
            {"name":"a100","match":{"vendor_id":"0x10de","device_id":"0x20b0"},"bar_mib":16384,"power_save":false},
            {"name":"cx7-vfs","match":{"vf_of":{"vendor_id":"0x15b3","device_id":"0xa2dc"}},"prepare":true}
        ]}}"#;
        assert_eq!(
            boot_devices_config(&[], &[], Some(cp), None).unwrap(),
            None,
            "nothing set"
        );
        let c = boot_devices_config(
            &[
                "a100".into(),
                "cx7-vfs".into(),
                "0000:87:00.0".into(),
                "0000:90:00.0".into(),
            ],
            &[("0000:61:00.0".into(), 8)],
            Some(cp),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(c.select.len(), 3, "{c:?}");
        assert_eq!(c.select[0].device_id.as_deref(), Some("0x20b0"));
        assert_eq!(
            c.select[0].bar_mib,
            Some(16384),
            "the pool's window size beside its match"
        );
        assert_eq!(c.select[0].power_save, Some(false), "kept at D0");
        assert!(c.select[1].vf_of.is_some());
        assert_eq!((c.select[1].bar_mib, c.select[1].power_save), (None, None));
        assert_eq!(c.select[2].addresses, ["0000:87:00.0", "0000:90:00.0"]);
        assert_eq!(
            (c.sriov[0].pf.as_str(), c.sriov[0].vfs),
            ("0000:61:00.0", 8)
        );
        let e = boot_devices_config(&["h100".into()], &[], Some(cp), None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("a pool of the cluster"), "{e}");
        let e = boot_devices_config(&["a100".into()], &[], None, None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a PCI address"), "{e}");
        // Addresses need no control-plane.json.
        assert!(
            boot_devices_config(&["0000:87:00.0".into()], &[], None, None)
                .unwrap()
                .is_some()
        );
    }

    /// spec/22-host-topology.md §9.1b, H23: a pool comes from the cluster's
    /// setting before this host's file, or from a discovered pool's name;
    /// the host's overrides size it and its excludes are never bound.
    #[test]
    fn boot_pools_come_from_the_cluster_then_the_file_then_discovery() {
        let cp = r#"{"pci":{
            "pools":[{"name":"r9700","match":{"vendor_id":"0x1002","device_id":"0x7550"}}],
            "exclude":[{"addresses":["0000:43:00.0"]}],
            "overrides":{"r9700":{"bar_mib":8192,"power_save":false}}
        }}"#;
        let cluster = serde_json::json!({ "source": "PCI_SETTINGS_SOURCE_CLUSTER",
            "settings": { "pools": [{ "name": "r9700", "bar_mib": 16384,
                "match": { "vendor_id": "0x1002", "device_id": "0x7551" } }] } });
        let c = boot_devices_config(&["r9700".into()], &[], Some(cp), Some(&cluster))
            .unwrap()
            .unwrap();
        assert_eq!(
            c.select[0].device_id.as_deref(),
            Some("0x7551"),
            "the cluster's"
        );
        assert_eq!(c.select[0].bar_mib, Some(8192), "the host's override");
        assert_eq!(c.select[0].power_save, Some(false), "the host's override");
        assert_eq!(c.exclude[0].addresses, ["0000:43:00.0"]);
        // Without the cluster (a fresh install): the file's.
        let c = boot_devices_config(&["r9700".into()], &[], Some(cp), None)
            .unwrap()
            .unwrap();
        assert_eq!(c.select[0].device_id.as_deref(), Some("0x7550"));
        // A discovered pool's name stands for its model.
        let c = boot_devices_config(&["amd-7551".into()], &[], None, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                c.select[0].vendor_id.as_deref(),
                c.select[0].device_id.as_deref()
            ),
            (Some("0x1002"), Some("0x7551"))
        );
        // A discovered VF pool's, for the VFs of its PF's model.
        let c = boot_devices_config(&["15b3-1021-vf".into()], &[], None, None)
            .unwrap()
            .unwrap();
        assert!(c.select[0].vendor_id.is_none());
        let of = c.select[0].vf_of.as_deref().unwrap();
        assert_eq!(
            (of.vendor_id.as_deref(), of.device_id.as_deref()),
            (Some("0x15b3"), Some("0x1021"))
        );
    }

    #[test]
    fn the_claim_hooks_the_host_drivers_of_what_is_selected() {
        use glidex_ovs::exec::{Output, RecordingExec};
        // gpu-dev2: one R9700 on amdgpu, one already on vfio-pci (its
        // modalias says amdgpu), and a ConnectX VF a pool takes by vf_of.
        let exec = RecordingExec::new();
        for (bdf, vendor, device, driver) in [
            ("0000:03:00.0", "0x1002", "0x7551", "amdgpu"),
            ("0000:43:00.0", "0x1002", "0x7551", "vfio-pci"),
            ("0000:61:00.2", "0x15b3", "0x101e", "mlx5_core"),
        ] {
            let d = format!("/sys/bus/pci/devices/{bdf}");
            exec.file(&d, "");
            exec.file(&format!("{d}/vendor"), vendor);
            exec.file(&format!("{d}/device"), device);
            exec.file(&format!("{d}/modalias"), &format!("pci:{bdf}\n"));
            exec.link(&format!("{d}/driver"), driver);
        }
        exec.link("/sys/bus/pci/devices/0000:61:00.2/physfn", "0000:61:00.0");
        exec.on(
            "modprobe -R pci:0000:43:00.0",
            Output::ok("vfio_pci\namdgpu\n"),
        );
        let cp = r#"{"pci":{"pools":[
            {"name":"r9700","match":{"vendor_id":"0x1002","device_id":"0x7551"},"bar_mib":16384},
            {"name":"cx7-vfs","match":{"vf_of":{"vendor_id":"0x15b3"}}}
        ]}}"#;
        let cfg = boot_devices_config(
            &["r9700".into(), "cx7-vfs".into(), "0000:09:00.0".into()],
            &[],
            Some(cp),
            None,
        )
        .unwrap()
        .unwrap();
        let f = claim_files(&exec, &cfg);
        assert_eq!(f.drivers, ["amdgpu"], "once, and no hook for the VFs");
        let modprobe = f.modprobe.unwrap();
        assert!(
            modprobe.contains(
                "install amdgpu /usr/local/bin/glidex-netd --claim-boot-devices; \
                 /sbin/modprobe --ignore-install amdgpu $CMDLINE_OPTS\n"
            ),
            "{modprobe}"
        );
        assert!(!modprobe.contains("install vfio"), "{modprobe}");
        assert_eq!(
            f.udev
                .lines()
                .filter(|l| !l.starts_with('#'))
                .collect::<Vec<_>>(),
            [
                r#"ACTION=="add", SUBSYSTEM=="pci", ATTR{vendor}=="0x1002", ATTR{device}=="0x7551", ATTR{driver_override}="vfio-pci""#,
                r#"ACTION=="add", SUBSYSTEM=="pci", KERNEL=="0000:09:00.0", ATTR{driver_override}="vfio-pci""#,
            ]
        );
        // Only VFs: nothing to hook before.
        let vfs = boot_devices_config(&["cx7-vfs".into()], &[], Some(cp), None)
            .unwrap()
            .unwrap();
        assert_eq!(claim_files(&exec, &vfs).modprobe, None);
    }

    /// `--gxctl-default-url` writes gxctl's site default, is never saved,
    /// and takes only an https URL.
    #[test]
    fn gxctl_default_url_is_written_not_saved() {
        let o = Options::parse(
            None,
            &args(&["--gxctl-default-url", "https://glidex.example.com/api"]),
        )
        .unwrap();
        assert_eq!(
            o.gxctl_default_url.as_deref(),
            Some("https://glidex.example.com/api")
        );
        assert!(!o.render().contains("gxctl"), "{}", o.render());
        assert_eq!(
            gxctl_system_config("https://glidex.example.com/api"),
            "{\"default_url\":\"https://glidex.example.com/api\"}\n"
        );
        assert!(
            Options::parse(None, &args(&["--gxctl-default-url", "glidex.example.com"])).is_err()
        );
    }

    /// `--release-hugepages` is a one-time kernel-profile action: refused
    /// with dpdk (which needs them) and never saved for re-runs.
    #[test]
    fn release_hugepages_is_kernel_only_and_not_saved() {
        let o = Options::parse(None, &args(&["--release-hugepages"])).unwrap();
        assert!(o.release_hugepages);
        assert!(!o.render().contains("hugepages"), "{}", o.render());
        assert!(
            !Options::parse(Some(&o.render()), &[])
                .unwrap()
                .release_hugepages
        );
        let err = Options::parse(
            None,
            &args(&["--ovs-profile", "dpdk", "--release-hugepages"]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("kernel profile"), "{err}");
        // A host saved as dpdk, switched back with a flag: allowed.
        let dpdk = Options::parse(None, &args(&["--ovs-profile", "dpdk"])).unwrap();
        let back = Options::parse(
            Some(&dpdk.render()),
            &args(&["--ovs-profile", "kernel", "--release-hugepages"]),
        )
        .unwrap();
        assert_eq!(back.ovs_profile, OvsProfile::Kernel);
        assert!(back.release_hugepages);
    }

    /// `--vm-hugepages` is kept by its drop-in, not by install.conf.
    #[test]
    fn vm_hugepages_are_counts_or_none_and_not_saved() {
        let parse = |v: &str| Options::parse(None, &args(&["--vm-hugepages", v]));
        let o = parse("1G=5:32,7:16").unwrap();
        assert_eq!(o.vm_hugepages, Some([(5, 32), (7, 16)].into()));
        assert_eq!(o.render(), Options::default().render());
        assert_eq!(
            parse("none").unwrap().vm_hugepages,
            Some(Default::default())
        );
        assert_eq!(Options::default().vm_hugepages, None, "left alone");
        let e = parse("1G=32").unwrap_err().to_string();
        assert!(e.contains("--vm-hugepages 1G=32:"), "{e}");
        assert!(Options::parse(None, &args(&["--vm-hugepages"])).is_err());
    }

    #[test]
    fn options_defaults_saved_choices_and_flags() {
        let o = Options::parse(None, &[]).unwrap();
        assert_eq!(o, Options::default());
        assert!(o.qemu && o.networking && o.services);
        assert_eq!(o.ovs_profile, OvsProfile::Kernel, "kernel by default");
        // A host installed with DPDK keeps it on re-runs.
        let dpdk = Options::parse(None, &args(&["--ovs-profile", "dpdk"])).unwrap();
        assert_eq!(
            Options::parse(Some(&dpdk.render()), &[])
                .unwrap()
                .ovs_profile,
            OvsProfile::Dpdk
        );

        let o = Options::parse(
            None,
            &args(&[
                "--no-qemu",
                "--ovs-profile",
                "kernel",
                "--pmd-cpu-mask",
                "0x6",
            ]),
        )
        .unwrap();
        let saved = o.render();
        // A re-run without flags keeps them; flags still override.
        let again = Options::parse(Some(&saved), &[]).unwrap();
        assert!(!again.qemu);
        assert_eq!(again.ovs_profile, OvsProfile::Kernel);
        assert_eq!(again.pmd_cpu_mask.as_deref(), Some("0x6"));
        assert_eq!(again.render(), saved);
        let flipped =
            Options::parse(Some(&saved), &args(&["--qemu", "--pmd-cpu-mask", "auto"])).unwrap();
        assert!(flipped.qemu);
        assert_eq!(flipped.pmd_cpu_mask, None);

        let restart = Options::parse(None, &args(&["--allow-ovs-restart"])).unwrap();
        assert!(restart.allow_ovs_restart);
        assert_eq!(restart.render(), Options::default().render(), "never saved");

        // The Tailscale certificate: not saved until chosen (so an
        // interactive run still asks), then kept; flags override.
        assert_eq!(Options::default().tailscale_cert, None);
        assert!(!Options::default().render().contains("tailscale_cert"));
        let on = Options::parse(None, &args(&["--tailscale-cert"])).unwrap();
        assert!(
            on.render().ends_with("tailscale_cert=true\n"),
            "{}",
            on.render()
        );
        let kept = Options::parse(Some(&on.render()), &[]).unwrap();
        assert_eq!(kept.tailscale_cert, Some(true));
        let off = Options::parse(Some(&on.render()), &args(&["--no-tailscale-cert"])).unwrap();
        assert_eq!(off.tailscale_cert, Some(false));
        assert_eq!(
            Options::parse(Some(&off.render()), &[])
                .unwrap()
                .tailscale_cert,
            Some(false),
            "a 'no' is remembered too: not asked again"
        );

        // The Pylon hypervisor: not saved until chosen, then kept; flags override.
        assert_eq!(Options::default().with_pylon, None);
        assert!(!Options::default().render().contains("with_pylon"));
        let pylon_on = Options::parse(None, &args(&["--with-pylon"])).unwrap();
        assert!(
            pylon_on.render().ends_with("with_pylon=true\n"),
            "{}",
            pylon_on.render()
        );
        let kept_pylon = Options::parse(Some(&pylon_on.render()), &[]).unwrap();
        assert_eq!(kept_pylon.with_pylon, Some(true));
        let pylon_off = Options::parse(Some(&pylon_on.render()), &args(&["--no-pylon"])).unwrap();
        assert_eq!(pylon_off.with_pylon, Some(false));
        assert_eq!(
            Options::parse(Some(&pylon_off.render()), &[])
                .unwrap()
                .with_pylon,
            Some(false),
            "a 'no' is remembered too"
        );

        // A local Pylon build is for this run only.
        let from = Options::parse(
            Some(&pylon_on.render()),
            &args(&["--pylon-from", "/src/pylon/target/release"]),
        )
        .unwrap();
        assert_eq!(
            from.pylon_from.as_deref(),
            Some(Path::new("/src/pylon/target/release"))
        );
        assert!(!from.render().contains("pylon_from"));
        assert!(Options::parse(None, &args(&["--pylon-from"])).is_err());

        assert!(Options::parse(None, &args(&["--bogus"])).is_err());
        assert!(Options::parse(None, &args(&["--ovs-profile", "fast"])).is_err());
        assert!(Options::parse(None, &args(&["--ovs-profile"])).is_err());
    }

    #[test]
    fn pylon_libraries_only_with_pylon_on_x86_64() {
        let x86 = Platform {
            os: "linux",
            arch: "x86_64",
        };
        let has_libelf = |deps: &[Dep]| deps.iter().any(|d| d.packages[0] == "libelf1t64");
        let none = Options::default();
        assert!(!has_libelf(&wanted_deps(&none, &x86, None)));
        let on = Options::parse(None, &args(&["--with-pylon"])).unwrap();
        let apt: Vec<_> = wanted_deps(&on, &x86, None)
            .iter()
            .filter(|d| PYLON_DEPS.iter().any(|p| p.packages == d.packages))
            .map(|d| d.packages[0])
            .collect();
        assert_eq!(apt, ["libelf1t64", "zlib1g", "libzstd1"]);
        let from = Options::parse(None, &args(&["--pylon-from", "/tmp/p"])).unwrap();
        assert!(has_libelf(&wanted_deps(&from, &x86, None)));
        let arm = Platform {
            os: "linux",
            arch: "aarch64",
        };
        assert!(!has_libelf(&wanted_deps(&on, &arm, None)));
    }

    #[test]
    fn pylon_assets_are_pinned() {
        assert!(PYLON_VERSION.starts_with('v'));
        let dests: Vec<_> = PYLON_ASSETS.iter().map(|(_, d, _, _)| *d).collect();
        assert_eq!(
            dests,
            [
                "/usr/local/bin/pylon",
                "/usr/local/bin/pylond",
                "/usr/local/share/glidex/pylon-guest-agent"
            ]
        );
        for (asset, dst, mode, sha256) in PYLON_ASSETS {
            // The x86_64 host binaries, and the static (musl) x86_64 agent.
            assert!(
                asset.ends_with("-x86_64") || asset == "pylon-guest-agent-static",
                "{asset}"
            );
            // The agent is read, not run, on the host.
            assert_eq!(mode == "0644", dst == PYLON_GUEST_AGENT, "{dst}");
            assert!(
                sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()),
                "{asset}: {sha256}"
            );
        }
        assert!(pylon_build_is_dirty(
            "cloud-hypervisor v55.0.0-12-gabc1234-dirty"
        ));
        assert!(!pylon_build_is_dirty("cloud-hypervisor v55.0.0"));
        assert!(!pylon_build_is_dirty("pylond 0.0.8-dev"));
    }

    fn pkgs(
        manager: &str,
        deps: &[Dep],
        absent: &[&str],
        not_packaged: &[&str],
    ) -> (Vec<&'static str>, Vec<&'static str>) {
        let col = manager_column(manager);
        let present = |p: &Probe| {
            let name = match p {
                Probe::Cmd(c) => *c,
                Probe::PkgConfig(m) => m,
                Probe::AnyFile(_) => "ovmf",
            };
            !absent.contains(&name)
        };
        package_plan(manager, deps, present, |pkg| {
            !deps.iter().any(|d| {
                d.packages[col] == pkg
                    && not_packaged
                        .iter()
                        .any(|n| matches!(d.probe, Probe::Cmd(c) if c == *n))
            })
        })
    }

    #[test]
    fn package_plan_installs_missing_and_updates_the_rest() {
        let base = [RUNTIME_DEPS, BUILD_DEPS].concat();
        let (missing, update) = pkgs("apt-get", &base, &["clang", "sgdisk", "openssl"], &[]);
        assert_eq!(missing, ["gdisk", "libssl-dev", "clang"]);
        assert_eq!(
            update,
            [
                "curl",
                "dosfstools",
                "mtools",
                "qemu-utils",
                "cloud-guest-utils",
                "unzip",
                "pkg-config",
            ],
            "deduplicated (qemu-img and qemu-io share qemu-utils)"
        );
        // A tool installed some other way (no package) isn't touched.
        let (missing, update) = pkgs("dnf", &base, &[], &["clang"]);
        assert!(missing.is_empty());
        assert!(!update.contains(&"clang"));
        assert!(update.contains(&"cloud-utils-growpart"));
        // One missing tool of a shared package installs it, not updates it.
        let (missing, update) = pkgs("pacman", &base, &["qemu-io"], &[]);
        assert_eq!(missing, ["qemu-img"]);
        assert!(!update.contains(&"qemu-img"));
        assert!(update.contains(&"gptfdisk"));
    }

    #[test]
    fn qemu_and_networking_deps_per_manager() {
        let x86 = Platform {
            os: "linux",
            arch: "x86_64",
        };
        let arm = Platform {
            os: "linux",
            arch: "aarch64",
        };
        let names = |m: &str, o: &Options, p: &Platform| {
            let deps = wanted_deps(o, p, None);
            pkgs(m, &deps, &["qemu-system-x86_64", "ovmf", "setcap"], &[]).0
        };
        let all = Options::default();
        assert_eq!(
            names("apt-get", &all, &x86),
            ["qemu-system-x86", "ovmf", "libcap2-bin"]
        );
        assert_eq!(
            names("dnf", &all, &x86),
            ["qemu-kvm", "edk2-ovmf", "libcap"]
        );
        assert_eq!(
            names("pacman", &all, &x86),
            ["qemu-base", "edk2-ovmf", "libcap"]
        );
        assert_eq!(
            names("apt-get", &all, &arm),
            ["libcap2-bin"],
            "QEMU support is x86_64 only"
        );
        let minimal = Options {
            qemu: false,
            networking: false,
            ..Options::default()
        };
        assert!(names("apt-get", &minimal, &x86).is_empty());
    }

    #[test]
    fn ovn_comes_with_networking_unless_skipped_and_agents_get_no_databases() {
        let x86 = Platform {
            os: "linux",
            arch: "x86_64",
        };
        let names_as = |o: &Options, role: Option<&str>| {
            pkgs(
                "apt-get",
                &wanted_deps(o, &x86, role),
                &["ovn-controller", "ovn-northd", "conntrack"],
                &[],
            )
            .0
        };
        let names = |o: &Options| names_as(o, o.join.as_ref().map(|j| j.role.as_str()));
        let all = Options::default();
        for p in ["ovn-host", "ovn-central", "conntrack"] {
            assert!(names(&all).contains(&p), "{p} in {:?}", names(&all));
        }
        let agent = Options {
            join: Some(JoinOptions {
                server: "s:8842".into(),
                role: "agent".into(),
                ..Default::default()
            }),
            ..Options::default()
        };
        assert!(names(&agent).contains(&"ovn-host") && !names(&agent).contains(&"ovn-central"));
        // A re-run on a member that joined as an agent: no --join, still an agent.
        assert!(
            !names_as(&all, Some("agent")).contains(&"ovn-central"),
            "an agent runs no OVN databases"
        );
        assert!(names_as(&all, Some("server")).contains(&"ovn-central"));
        let skipped = Options {
            ovn: false,
            ..Options::default()
        };
        assert!(
            !names(&skipped)
                .iter()
                .any(|p| p.starts_with("ovn") || *p == "conntrack")
        );
        let no_net = Options {
            networking: false,
            ..Options::default()
        };
        assert!(!names(&no_net).iter().any(|p| p.starts_with("ovn")));
        // The choice is remembered.
        let o = Options::parse(None, &["--no-ovn".to_string()]).unwrap();
        assert!(!o.ovn);
        assert!(!Options::parse(Some(&o.render()), &[]).unwrap().ovn);
        assert!(
            Options::parse(Some("qemu=true\n"), &[]).unwrap().ovn,
            "a file from before OVN was a choice installs it"
        );
    }

    #[test]
    fn freshly_installed_ovn_is_stopped_until_the_host_is_clustered() {
        assert_eq!(
            ovn_units_to_quiesce(&["ovn-host", "ovn-central"], false),
            OVN_UNITS.to_vec()
        );
        assert!(
            ovn_units_to_quiesce(&["ovn-host"], true).is_empty(),
            "a cluster member keeps them"
        );
        assert!(
            ovn_units_to_quiesce(&["clang"], false).is_empty(),
            "an OVN the admin had is theirs"
        );
    }

    #[test]
    fn package_commands_per_manager() {
        let lines = |m: &str, missing: &[&str], update: &[&str]| -> Vec<String> {
            package_commands(m, missing, update)
                .iter()
                .map(|c| c.join(" "))
                .collect()
        };
        assert!(lines("apt-get", &[], &[]).is_empty());
        assert_eq!(
            lines("apt-get", &["clang"], &["curl"]),
            [
                "apt-get update",
                "env DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=l apt-get install -y clang curl"
            ]
        );
        assert_eq!(
            lines("dnf", &["clang"], &["curl"]),
            ["dnf install -y clang", "dnf upgrade -y curl"]
        );
        assert_eq!(lines("yum", &[], &["curl"]), ["yum upgrade -y curl"]);
        assert_eq!(
            lines("pacman", &["clang"], &["curl"]),
            ["pacman -S --needed --noconfirm clang curl"]
        );
    }

    #[test]
    fn cloud_hypervisor_version_parsing() {
        assert_eq!(
            cloud_hypervisor_version("cloud-hypervisor v53.0\n"),
            Some("v53.0")
        );
        assert_eq!(
            cloud_hypervisor_version("cloud-hypervisor v53.0-dirty"),
            Some("v53.0")
        );
        assert_eq!(cloud_hypervisor_version(""), None);
    }

    fn cmd_lines(s: &UserState, shell: &str) -> Vec<String> {
        service_user_commands(s, shell)
            .iter()
            .map(|c| c.join(" "))
            .collect()
    }

    const ALICE_NEW: Member = Member {
        name: "alice",
        in_netd_group: false,
        in_users: false,
        in_admin: false,
    };
    const ALICE_DONE: Member = Member {
        name: "alice",
        in_netd_group: false,
        in_users: true,
        in_admin: true,
    };
    const DONE: UserState = UserState {
        group: true,
        user: true,
        home_exists: true,
        home_owned: true,
        data_dir: true,
        users_group: true,
        admin_group: true,
        ui_group: true,
        ui_user: true,
        metad_group: true,
        metad_user: true,
        check_group: true,
        check_user: true,
        member: Some(ALICE_DONE),
    };

    #[test]
    fn identities_created_once() {
        let fresh = UserState {
            group: false,
            user: false,
            home_exists: false,
            home_owned: false,
            data_dir: false,
            users_group: false,
            admin_group: false,
            ui_group: false,
            ui_user: false,
            metad_group: false,
            metad_user: false,
            check_group: false,
            check_user: false,
            member: Some(ALICE_NEW),
        };
        assert_eq!(
            cmd_lines(&fresh, "/usr/sbin/nologin"),
            [
                "groupadd --system glidex",
                "useradd --system --gid glidex --home-dir /var/lib/glidex-control-plane --no-create-home --shell /usr/sbin/nologin --comment glidex services glidex",
                "install -d -m 0750 -o glidex -g glidex /var/lib/glidex-control-plane",
                "install -d -m 0750 -o glidex -g glidex /var/lib/glidex-control-plane/.glidex",
                "groupadd --system glidex-users",
                "groupadd --system glidex-admin",
                "useradd --system --user-group --home-dir /nonexistent --no-create-home --shell /usr/sbin/nologin --comment glidex web UI glidex-ui",
                "useradd --system --user-group --home-dir /nonexistent --no-create-home --shell /usr/sbin/nologin --comment glidex metadata endpoint glidex-metad",
                "useradd --system --user-group --home-dir /nonexistent --no-create-home --shell /usr/sbin/nologin --comment glidex image check glidex-check",
                "usermod -aG glidex-users,glidex-admin alice",
            ]
        );
        let all = cmd_lines(&fresh, "/usr/sbin/nologin").join("\n");
        assert!(
            !all.contains("-aG glidex alice"),
            "humans are no longer added to glidex"
        );
        assert!(
            !all.contains("glidex-ui glidex\n") && !all.contains("-G glidex "),
            "glidex-ui is not in glidex"
        );
        assert!(
            cmd_lines(&DONE, "/usr/sbin/nologin").is_empty(),
            "a re-run needs no root"
        );
        // A home kept from an earlier install (user recreated with a new uid).
        let kept = UserState {
            home_owned: false,
            user: false,
            member: None,
            ..DONE
        };
        let lines = cmd_lines(&kept, "/bin/false");
        assert!(lines[0].starts_with("useradd"));
        assert_eq!(
            lines[1],
            "chown -R glidex:glidex /var/lib/glidex-control-plane"
        );
        assert_eq!(lines.len(), 2);
        // glidex-ui's group left behind by an earlier user: reuse it.
        let group_kept = UserState {
            ui_user: false,
            ..DONE
        };
        assert_eq!(
            cmd_lines(&group_kept, "/bin/false"),
            [
                "useradd --system --gid glidex-ui --home-dir /nonexistent --no-create-home --shell /bin/false --comment glidex web UI glidex-ui"
            ]
        );
        // Only the missing group is added.
        let half = UserState {
            member: Some(Member {
                in_admin: false,
                ..ALICE_DONE
            }),
            ..DONE
        };
        assert_eq!(
            cmd_lines(&half, "/bin/false"),
            ["usermod -aG glidex-admin alice"]
        );
    }

    #[test]
    fn earlier_install_member_of_glidex_is_moved_out() {
        let upgraded = UserState {
            users_group: false,
            admin_group: false,
            ui_group: false,
            ui_user: false,
            member: Some(Member {
                in_netd_group: true,
                ..ALICE_NEW
            }),
            ..DONE
        };
        let lines = cmd_lines(&upgraded, "/usr/sbin/nologin");
        let pos = |needle: &str| {
            lines
                .iter()
                .position(|l| l == needle)
                .unwrap_or_else(|| panic!("missing {needle}: {lines:#?}"))
        };
        // Added to the new groups before losing glidex, so access never lapses.
        assert!(
            pos("usermod -aG glidex-users,glidex-admin alice") < pos("gpasswd -d alice glidex")
        );
        assert!(
            pos("groupadd --system glidex-users")
                < pos("usermod -aG glidex-users,glidex-admin alice")
        );
        // Root runs (no invoking user) touch no human's groups.
        let root = UserState {
            member: None,
            ..upgraded
        };
        assert!(
            !cmd_lines(&root, "/bin/false")
                .iter()
                .any(|l| l.starts_with("usermod") || l.starts_with("gpasswd"))
        );
    }

    #[test]
    fn running_vm_units_from_systemctl() {
        let out = "glidex-vm@93c3868e-726e-436b-afcd-95b9c90f6c38.service loaded active running glidex VM 93c3868e\n\
                   glidex-vms.slice loaded active active glidex VMs\n";
        assert_eq!(
            running_vm_units(out),
            vec!["glidex-vm@93c3868e-726e-436b-afcd-95b9c90f6c38.service".to_string()]
        );
        assert!(running_vm_units("").is_empty());
    }

    #[test]
    fn vm_unit_template_has_accounting() {
        let t = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../packaging/glidex-vm@.service.in"
        ))
        .unwrap();
        assert!(t.lines().any(|l| l == "IOAccounting=yes"));
        assert!(t.lines().any(|l| l == "MemoryAccounting=yes"));
        assert!(!t.contains("CPUAccounting"), "deprecated on systemd 259");
    }

    fn rendered_cp_unit() -> String {
        let template = std::fs::read_to_string(
            workspace_root().join("packaging/glidex-control-plane.service.in"),
        )
        .unwrap();
        let groups = control_plane_groups(|g| g == "kvm");
        render_control_plane_unit(
            &template,
            SERVICE_USER,
            Path::new(SERVICE_HOME),
            Path::new("/usr/local/bin/glidex-control-plane"),
            &groups,
        )
    }

    /// Setting lines (`Key=value`) of a unit, comments dropped.
    fn settings(unit: &str) -> Vec<&str> {
        unit.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('['))
            .collect()
    }

    #[test]
    fn control_plane_unit_runs_as_the_service_user() {
        assert_eq!(control_plane_groups(|g| g == "kvm"), vec!["kvm"]);
        assert!(
            control_plane_groups(|_| false).is_empty(),
            "missing kvm group is left out"
        );
        let unit = rendered_cp_unit();
        for line in [
            "User=glidex",
            "Group=glidex",
            "SupplementaryGroups=kvm",
            "Environment=HOME=/var/lib/glidex-control-plane",
            "WorkingDirectory=/var/lib/glidex-control-plane",
            "ExecStart=/usr/local/bin/glidex-control-plane",
            "After=network-online.target glidex-netd.service glidex-authd.socket",
            "Wants=glidex-netd.service glidex-authd.socket",
        ] {
            assert!(unit.lines().any(|l| l == line), "missing {line:?}");
        }
        for p in ["@USER@", "@HOME@", "@BIN@", "@GROUPS@"] {
            assert!(!unit.contains(p), "{p} filled");
        }
        assert_eq!(unit_user(&unit), Some("glidex"));
    }

    #[test]
    fn vm_unit_template_runs_the_shim_as_the_service_user() {
        let template =
            std::fs::read_to_string(workspace_root().join("packaging/glidex-vm@.service.in"))
                .unwrap();
        let unit = render_control_plane_unit(
            &template,
            "glidex",
            Path::new("/var/lib/glidex-control-plane"),
            Path::new("/usr/local/bin/glidex-vm-shim"),
            &["kvm"],
        );
        let s = settings(&unit);
        for line in [
            "Type=notify",
            "NotifyAccess=main",
            "User=glidex",
            "Group=glidex",
            "SupplementaryGroups=kvm",
            "ExecStart=/usr/local/bin/glidex-vm-shim --vm %i --dir /run/glidex-cp/vms/%i",
            "KillMode=mixed",
            "TimeoutStopSec=330",
            "Restart=no",
            "Slice=glidex-vms.slice",
            "PrivateTmp=yes",
            "ReadWritePaths=/var/lib/glidex-control-plane /run/glidex-cp/vms/%i -/run/glidex/vhost -/run/pylon -/srv/glidex",
            "DeviceAllow=/dev/kvm rw",
            "DeviceAllow=/dev/vhost-vsock rw",
            // VFIO pins guest RAM (spec/27-gpu-vms.md G12).
            "LimitMEMLOCK=infinity",
        ] {
            assert!(s.contains(&line), "missing {line:?}");
        }
        assert!(
            !unit.contains("@USER@") && !unit.contains("@BIN@"),
            "all placeholders filled"
        );
        // Never enabled: only the control plane starts VMs (D10).
        assert!(!unit.contains("[Install]"));
        assert!(
            !s.iter().any(|l| l.starts_with("NoNewPrivileges=")),
            "would drop cloud-hypervisor's cap_net_admin"
        );
    }

    #[test]
    fn the_image_check_unit_is_confined_to_its_work_directory() {
        let unit = render_control_plane_unit(
            &std::fs::read_to_string(
                workspace_root().join("packaging/glidex-image-check@.service.in"),
            )
            .unwrap(),
            SERVICE_USER,
            Path::new(SERVICE_HOME),
            &Path::new(BIN_DIR).join("glidex-image-check"),
            &[],
        );
        assert!(!unit.contains("@HOME@") && !unit.contains("@BIN@"));
        for line in [
            "User=glidex-check",
            "BindPaths=/var/lib/glidex-control-plane/.glidex/images/check/%i:/work",
            "ExecStart=/usr/local/bin/glidex-image-check /work",
            "PrivateNetwork=yes",
            "InaccessiblePaths=-/var/lib/glidex-control-plane",
            "NoNewPrivileges=yes",
            "CapabilityBoundingSet=",
        ] {
            assert!(unit.lines().any(|l| l == line), "missing {line}");
        }
        assert_eq!(
            control_plane_unit_groups(|g| g == "kvm" || g == CHECK_USER),
            ["kvm", CHECK_USER]
        );
        assert_eq!(control_plane_groups(|_| true), ["kvm"]);
    }

    #[test]
    fn polkit_rule_and_shim_allowlist() {
        let rule = render_polkit_rule(
            &std::fs::read_to_string(workspace_root().join("packaging/50-glidex-vm.rules.in"))
                .unwrap(),
            "glidex",
        );
        assert!(rule.contains(r#"subject.user == "glidex""#) && !rule.contains("@USER@"));
        assert!(rule.contains(r#"["start", "stop", "kill"]"#));
        // VM units, kernel extraction jobs (spec/23-kernel-boot.md §10.2)
        // and image checks (spec/36-image-service.md I5).
        assert!(rule.contains(r"/^(glidex-vm@(extract-)?|glidex-image-check@)[0-9a-f]{8}-"));
        let list: serde_json::Value =
            serde_json::from_str(&shim_allowlist(|p| p == "/usr/local/bin/cloud-hypervisor"))
                .unwrap();
        assert_eq!(
            list,
            serde_json::json!({ "hypervisors": ["/usr/local/bin/cloud-hypervisor"] })
        );
        let list_pylon: serde_json::Value =
            serde_json::from_str(&shim_allowlist(|p| p == "/usr/local/bin/pylon")).unwrap();
        assert_eq!(
            list_pylon,
            serde_json::json!({ "hypervisors": ["/usr/local/bin/pylon"] })
        );
    }

    #[test]
    fn pylond_unit_is_sandboxed_with_glidex_group() {
        let unit =
            std::fs::read_to_string(workspace_root().join("packaging/glidex-pylond.service"))
                .unwrap();
        let s = settings(&unit);
        for line in [
            "Type=simple",
            "User=root",
            "Group=glidex",
            "UMask=0007",
            "RuntimeDirectory=pylon",
            "RuntimeDirectoryMode=0750",
            "Before=glidex-control-plane.service",
            "Slice=pylon.slice",
        ] {
            assert!(s.contains(&line), "missing {line:?}");
        }
    }

    #[test]
    fn control_plane_unit_is_sandboxed_without_breaking_vms() {
        let unit = rendered_cp_unit();
        let s = settings(&unit);
        for line in [
            "RuntimeDirectory=glidex-cp",
            "RuntimeDirectoryMode=0755",
            "RuntimeDirectoryPreserve=yes",
            "UMask=0077",
            "NoNewPrivileges=yes",
            "PrivateTmp=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "ReadWritePaths=/var/lib/glidex-control-plane -/srv/glidex",
            "DevicePolicy=closed",
            "DeviceAllow=block-device-mapper rw",
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK",
            "LockPersonality=yes",
            "RestrictSUIDSGID=yes",
            "SystemCallFilter=@system-service",
            "ProtectKernelTunables=yes",
            "ProtectKernelModules=yes",
            "ProtectKernelLogs=yes",
        ] {
            assert!(s.contains(&line), "missing {line:?}");
        }
        assert!(
            !s.contains(&"UMask=0007"),
            "consoles are reached through the API now"
        );
        // Hypervisors run in the glidex-vm units (spec/12-reconciliation.md
        // §13.3): this one opens no device but LVM volumes (S18) and serves
        // no vhost-user socket.
        assert_eq!(
            s.iter().filter(|l| l.starts_with("DeviceAllow=")).count(),
            1,
            "only block-device-mapper"
        );
        for key in ["ReadWritePaths=-/run/glidex/vhost", "KillMode="] {
            assert!(
                !s.iter().any(|l| l.starts_with(key)),
                "{key} is for the VM units"
            );
        }
        // Not vetted against the disk tools it runs (qemu-img, sgdisk, …).
        for key in ["MemoryDenyWriteExecute=", "CapabilityBoundingSet="] {
            assert!(!s.iter().any(|l| l.starts_with(key)), "{key}");
        }
        // Firmware is in the service home, which ProtectHome= doesn't cover.
        assert!(SERVICE_HOME.starts_with("/var/lib/"));
        // Secrets come from credentials, offered commented out.
        for cred in ["tls-key", "oidc-client-secret", "secrets-kek"] {
            assert!(
                unit.lines()
                    .any(|l| l.starts_with(&format!("#LoadCredential={cred}:"))),
                "{cred}"
            );
        }
        // VMs without a credential get no login: no site-wide password.
        assert!(!unit.contains("cloud-init-passwd-hash"));
        assert!(!unit.contains("unauthenticated"));
    }

    #[test]
    fn ui_unit_runs_as_its_own_user_after_the_control_plane() {
        let unit =
            std::fs::read_to_string(workspace_root().join("packaging/glidex-ui.service")).unwrap();
        let s = settings(&unit);
        for line in [
            "User=glidex-ui",
            "Group=glidex-ui",
            "ExecStart=/usr/local/bin/glidex-ui",
            "Environment=GLIDEX_UI_DIR=/usr/local/share/glidex/ui",
            "Environment=GLIDEX_API_SOCKET=/run/glidex-cp/ui.sock",
            "After=network-online.target glidex-control-plane.service",
            "Wants=glidex-control-plane.service",
            "CapabilityBoundingSet=",
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK",
            "InaccessiblePaths=-/run/glidex -/var/lib/glidex-control-plane -/run/glidex-authd",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "PrivateTmp=yes",
            "PrivateDevices=yes",
        ] {
            assert!(s.contains(&line), "missing {line:?}");
        }
        assert_eq!(unit_user(&unit), Some(UI_USER));
        // /run/glidex-cp (ui.sock) must stay reachable: "/run/glidex " is a
        // separate path, not a prefix of it.
        let inaccessible = s
            .iter()
            .find(|l| l.starts_with("InaccessiblePaths="))
            .unwrap();
        assert!(!inaccessible.contains("glidex-cp"));
        assert!(unit.contains("GLIDEX_UI_TLS_CERT"));
    }

    #[test]
    fn authd_units_are_socket_activated_for_the_glidex_group() {
        let socket =
            std::fs::read_to_string(workspace_root().join("packaging/glidex-authd.socket"))
                .unwrap();
        let s = settings(&socket);
        for line in [
            "ListenStream=/run/glidex-authd/auth.sock",
            "SocketUser=root",
            "SocketGroup=glidex",
            "SocketMode=0660",
            "WantedBy=sockets.target",
        ] {
            assert!(s.contains(&line), "missing {line:?}");
        }
        let service =
            std::fs::read_to_string(workspace_root().join("packaging/glidex-authd.service"))
                .unwrap();
        let s = settings(&service);
        for line in [
            "ExecStart=/usr/local/bin/glidex-authd",
            "Requires=glidex-authd.socket",
            "PrivateNetwork=yes",
            "NoNewPrivileges=yes",
        ] {
            assert!(s.contains(&line), "missing {line:?}");
        }
        assert!(
            !s.iter().any(|l| l.starts_with("User=")),
            "root: it runs PAM"
        );
        let lines = |a, b, c| -> Vec<String> {
            authd_actions(a, b, c).iter().map(|c| c.join(" ")).collect()
        };
        assert_eq!(
            lines(false, true, true),
            [
                "systemctl start glidex-authd.socket",
                "systemctl try-restart glidex-authd.service"
            ]
        );
        assert_eq!(
            lines(true, true, false),
            ["systemctl restart glidex-authd.socket"]
        );
        assert!(
            lines(true, false, false).is_empty(),
            "a re-run needs no root"
        );
    }

    #[test]
    fn no_pylon_stops_and_disables_pylond_and_with_pylon_starts_it_again() {
        let lines = |on, enabled, active, stale| -> Vec<String> {
            pylond_actions(on, enabled, active, stale)
                .iter()
                .map(|c| c.join(" "))
                .collect()
        };
        let off = ["systemctl disable --now glidex-pylond.service"];
        // --no-pylon: running, enabled, or both: stopped and disabled.
        assert_eq!(lines(Some(false), true, true, false), off);
        assert_eq!(lines(Some(false), true, false, true), off);
        assert_eq!(lines(Some(false), false, true, false), off);
        assert!(
            lines(Some(false), false, false, true).is_empty(),
            "already off: nothing to do, even with a new binary"
        );
        // --with-pylon after that: enabled and started again.
        let on = [
            "systemctl enable glidex-pylond.service",
            "systemctl restart glidex-pylond.service",
        ];
        assert_eq!(lines(Some(true), false, false, false), on);
        // A host from before P11 (nothing saved) keeps it running.
        assert_eq!(lines(None, false, false, false), on);
        assert_eq!(
            lines(Some(true), true, true, true),
            ["systemctl restart glidex-pylond.service"]
        );
        assert!(lines(None, true, true, false).is_empty());

        // --pylon-from is on for its run, whatever is saved.
        let mut opts = Options::parse(None, &args(&["--no-pylon"])).unwrap();
        assert_eq!(pylon_choice(&opts), Some(false));
        opts.pylon_from = Some(PathBuf::from("/tmp/pylon"));
        assert_eq!(pylon_choice(&opts), Some(true));
        assert_eq!(pylon_choice(&Options::default()), None);
    }

    #[test]
    fn pam_file_is_ours_until_an_admin_edits_it() {
        let template =
            std::fs::read_to_string(workspace_root().join("packaging/glidex.pam")).unwrap();
        assert!(template.contains(PAM_MARKER));
        assert!(template.lines().any(|l| l == "@include common-auth"));
        assert!(template.lines().any(|l| l == "@include common-account"));
        let rh = render_pam(&template, false);
        assert!(rh.lines().any(
            |l| l.split_whitespace().collect::<Vec<_>>() == ["auth", "include", "system-auth"]
        ));
        assert!(
            rh.lines().any(|l| l.split_whitespace().collect::<Vec<_>>()
                == ["account", "include", "system-auth"])
        );
        assert!(!rh.lines().any(|l| l.starts_with("@include")));
        assert!(rh.contains(PAM_MARKER));

        let ours = render_pam(&template, true);
        assert_eq!(pam_action(None, &ours), PamAction::Write);
        assert_eq!(pam_action(Some(&ours), &ours), PamAction::UpToDate);
        // An older glidex version of the file is updated.
        assert_eq!(
            pam_action(
                Some(&format!("# {PAM_MARKER}\nauth required pam_unix.so\n")),
                &ours
            ),
            PamAction::Write
        );
        // An administrator's file (marker removed) is kept.
        assert_eq!(
            pam_action(
                Some("auth required pam_sss.so\naccount required pam_sss.so\n"),
                &ours
            ),
            PamAction::KeepLocal
        );
    }

    #[test]
    fn default_authd_config_and_policy_dir() {
        let v: serde_json::Value = serde_json::from_str(AUTHD_CONFIG_DEFAULT).unwrap();
        assert_eq!(v["service_user"], SERVICE_USER);
        assert_eq!(v["allowed_groups"], serde_json::json!([USERS_GROUP]));
        let example: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(workspace_root().join("packaging/control-plane.json.example"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(example["users_group"], USERS_GROUP);
        assert_eq!(example["admin_group"], ADMIN_GROUP);
        assert_eq!(example["ui_user"], UI_USER);
        assert_eq!(example["authz"]["policy_files_dir"], POLICY_DIR);
        assert!(policy_dir_ok(Some("750 root:glidex\n")));
        assert!(!policy_dir_ok(Some("755 root:root")));
        assert!(!policy_dir_ok(None));
    }

    #[test]
    fn active_vms_counts_running_and_paused() {
        let body = r#"[{"state":"running"},{"state":"paused"},{"state":"stopped"}]"#;
        assert_eq!(count_active_vms(body), Some(2));
        assert_eq!(
            count_active_vms(r#"{"error":{"code":"unauthenticated"}}"#),
            None
        );
    }

    #[test]
    fn netd_unit_is_notify_and_ordered_after_ovs() {
        let unit = std::fs::read_to_string(workspace_root().join("packaging/glidex-netd.service"))
            .unwrap();
        assert!(unit.contains("Type=notify"));
        assert!(unit.lines().any(|l| l.starts_with("After=")
            && l.contains("openvswitch-switch.service")
            && l.contains("glidex-ovs-vswitchd.service")));
        assert!(unit.contains("Before=glidex-control-plane.service"));
    }

    #[test]
    fn unit_file_preserves_runtime_dir() {
        let unit = std::fs::read_to_string(workspace_root().join("packaging/glidex-netd.service"))
            .unwrap();
        assert!(unit.contains("ExecStart=/usr/local/bin/glidex-netd"));
        assert!(unit.contains("RuntimeDirectory=glidex"));
        assert!(
            unit.contains("RuntimeDirectoryPreserve=yes"),
            "vhost-user sockets must survive netd restarts"
        );
    }

    #[test]
    fn stord_config_only_adds_volume_groups() {
        // No file and nothing to allow: none written (no VG is the default).
        assert_eq!(stord_config(None, &[]).unwrap(), None);
        let first = stord_config(None, &["vg-glidex".into()]).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert_eq!(v["allowed_vgs"], serde_json::json!(["vg-glidex"]));
        // The administrator's other settings stay; a VG already there is no change.
        let theirs = r#"{"allowed_vgs": ["vg-glidex"], "owner": "glidex"}"#;
        assert_eq!(
            stord_config(Some(theirs), &["vg-glidex".into()]).unwrap(),
            None
        );
        let more = stord_config(Some(theirs), &["vg2".into()])
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&more).unwrap();
        assert_eq!(v["allowed_vgs"], serde_json::json!(["vg-glidex", "vg2"]));
        assert_eq!(v["owner"], "glidex");
        assert!(stord_config(Some("not json"), &["vg2".into()]).is_err());
    }

    #[test]
    fn stord_unit_is_notify_and_sandboxed() {
        let unit = std::fs::read_to_string(workspace_root().join("packaging/glidex-stord.service"))
            .unwrap();
        let s = settings(&unit);
        for line in [
            "Type=notify",
            "ExecStart=/usr/local/bin/glidex-stord",
            "RuntimeDirectory=glidex-stord",
            "ProtectSystem=strict",
            "ReadWritePaths=/etc/lvm /run/lvm /run/lock /run/systemd/system",
            "NoNewPrivileges=yes",
            "Before=glidex-control-plane.service",
        ] {
            assert!(s.contains(&line), "missing {line:?}");
        }
    }

    #[test]
    fn metad_unit_is_unprivileged() {
        let s = std::fs::read_to_string(workspace_root().join("packaging/glidex-metad.service"))
            .unwrap();
        assert_eq!(unit_user(&s), Some(METAD_USER));
        for line in [
            "Group=glidex-metad",
            "ExecStart=/usr/local/bin/glidex-metad",
            "NoNewPrivileges=yes",
            "CapabilityBoundingSet=",
            "ProtectSystem=strict",
            "InaccessiblePaths=-/run/glidex -/var/lib/glidex-control-plane -/run/glidex-authd",
            // The vsock channel (spec/29-workload-identity.md §7.2).
            "RuntimeDirectory=glidex-metad",
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_VSOCK",
        ] {
            assert!(s.lines().any(|l| l == line), "missing {line:?}");
        }
    }

    #[test]
    fn the_guest_helper_is_built_static_for_the_hosts_arch() {
        let arm = Platform {
            os: "linux",
            arch: "aarch64",
        };
        assert_eq!(guest_helper_target(&arm), "aarch64-unknown-linux-musl");
        for (name, dest) in GUEST_PROGRAMS {
            assert!(
                guest_helper_built(&arm, name)
                    .ends_with(format!("aarch64-unknown-linux-musl/release/{name}")),
                "{name}"
            );
            assert!(dest.ends_with(name), "{dest}");
        }
        // With metad only.
        assert!(guest_helper_wanted(&Options::default()));
        let no_services = Options {
            services: false,
            ..Options::default()
        };
        assert!(!guest_helper_wanted(&no_services));
    }

    #[test]
    fn binaries_follow_options() {
        assert_eq!(
            binaries(&Options::default()),
            [
                "glidex-control-plane",
                "glidex-image-check",
                "gxctl",
                "glidex-ui",
                "glidex-vm-shim",
                "glidex-netd",
                "glidex-authd",
                "glidex-stord",
                "glidex-metad"
            ]
        );
        let no_net = Options {
            networking: false,
            ..Options::default()
        };
        assert!(!binaries(&no_net).contains(&"glidex-netd"));
        // The metadata endpoint needs netd's rules.
        assert!(!binaries(&no_net).contains(&"glidex-metad"));
        let no_services = Options {
            services: false,
            ..Options::default()
        };
        assert!(!binaries(&no_services).contains(&"glidex-authd"));
        assert!(!binaries(&no_services).contains(&"glidex-stord"));
        assert!(
            build_args(&Options::default())
                .windows(2)
                .any(|w| w == ["-p", "glidex-authd"])
        );
        assert!(!build_args(&no_services).contains(&"glidex-authd"));
        // Each binary installed is built, gxctl from its own package.
        assert!(
            build_args(&Options::default())
                .windows(2)
                .any(|w| w == ["-p", "gxctl"])
        );
    }

    #[test]
    fn toolchains_are_pinned_and_verified() {
        let x86 = Platform {
            os: "linux",
            arch: "x86_64",
        };
        let arm = Platform {
            os: "linux",
            arch: "aarch64",
        };
        assert_eq!(
            rustup_url(&x86),
            format!(
                "https://static.rust-lang.org/rustup/archive/{RUSTUP_VERSION}/x86_64-unknown-linux-gnu/rustup-init"
            )
        );
        assert!(rustup_url(&arm).contains("/aarch64-unknown-linux-gnu/"));
        assert_eq!(
            bun_url(&x86),
            format!(
                "https://github.com/oven-sh/bun/releases/download/bun-v{BUN_VERSION}/bun-linux-x64.zip"
            )
        );
        assert!(bun_url(&arm).ends_with("/bun-linux-aarch64.zip"));
        for sha in [
            rustup_asset(&x86).1,
            rustup_asset(&arm).1,
            bun_asset(&x86).1,
            bun_asset(&arm).1,
        ] {
            assert_eq!(sha.len(), 64);
            assert!(sha.chars().all(|c| c.is_ascii_hexdigit()));
        }
        // No `curl … | sh` left in the installer.
        let src =
            std::fs::read_to_string(workspace_root().join("crates/glidex-install/src/main.rs"))
                .unwrap();
        for pipe in ["| sh", "| bash"] {
            let code = src
                .lines()
                .filter(|l| !l.trim_start().starts_with("//") && !l.contains("assert"));
            assert!(
                !code
                    .into_iter()
                    .any(|l| l.contains("curl") && l.contains(pipe)),
                "{pipe}"
            );
        }
    }

    #[test]
    fn bun_is_upgraded_to_the_pin_but_never_downgraded() {
        assert_eq!(parse_version("1.4.2\n"), Some((1, 4, 2)));
        assert_eq!(parse_version("v1.10"), Some((1, 10, 0)));
        assert_eq!(parse_version("1.5.0-canary.3"), Some((1, 5, 0)));
        assert_eq!(parse_version(""), None);
        assert_eq!(bun_action(None, false), BunAction::Install);
        assert_eq!(
            bun_action(None, true),
            BunAction::Foreign,
            "a distro/npm bun is left alone"
        );
        assert_eq!(bun_action(Some("1.1.0"), true), BunAction::Install);
        assert_eq!(bun_action(Some(BUN_VERSION), true), BunAction::Keep);
        assert_eq!(bun_action(Some("99.0.0"), false), BunAction::Keep);
        assert_eq!(bun_action(Some("garbage"), false), BunAction::Install);
    }

    #[test]
    fn download_verified_rejects_a_bad_checksum() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        fs::write(&src, b"abc").unwrap();
        let url = format!("file://{}", src.display());
        let dest = dir.path().join("dest");
        download_verified(
            &url,
            &dest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )
        .unwrap();
        assert!(dest.exists());
        let bad = dir.path().join("bad");
        let err = download_verified(&url, &bad, &"0".repeat(64)).unwrap_err();
        assert!(format!("{err:#}").contains("Checksum mismatch"));
        assert!(!bad.exists(), "a mismatching download is deleted");
    }

    #[test]
    fn firmware_asset_matches_arch() {
        let x86 = Platform {
            os: "linux",
            arch: "x86_64",
        };
        let arm = Platform {
            os: "linux",
            arch: "aarch64",
        };
        assert_eq!(firmware_asset(&x86).0, "CLOUDHV.fd");
        assert_eq!(firmware_asset(&arm).0, "CLOUDHV_EFI.fd");
        for p in [&x86, &arm] {
            let sha = firmware_asset(p).1;
            assert_eq!(sha.len(), 64);
            assert!(sha.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    /// Downloads the pinned firmware from GitHub into a throwaway HOME.
    #[test]
    #[ignore = "downloads from github.com"]
    fn downloads_and_verifies_pinned_firmware() {
        let home = TempDir::new().unwrap();
        let platform = detect_platform().unwrap();
        let (asset, sha256) = firmware_asset(&platform);

        install_uefi_firmware(&platform, home.path(), false, None).unwrap();
        let dest = home.path().join(".glidex").join(asset);
        assert_eq!(file_sha256(&dest).unwrap(), sha256);
        assert!(
            !home
                .path()
                .join(".glidex")
                .join(format!("{asset}.part"))
                .exists()
        );

        // Second run sees the verified file and does not re-download.
        let mtime = fs::metadata(&dest).unwrap().modified().unwrap();
        install_uefi_firmware(&platform, home.path(), false, None).unwrap();
        assert_eq!(fs::metadata(&dest).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn file_sha256_hashes_contents() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            file_sha256(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    fn x86() -> Platform {
        Platform {
            os: "linux",
            arch: "x86_64",
        }
    }

    fn apt_names(deps: &[Dep]) -> Vec<&'static str> {
        deps.iter().map(|d| d.packages[0]).collect()
    }

    #[test]
    fn prebuilt_needs_no_build_tools() {
        let built = apt_names(&wanted_deps(&Options::default(), &x86(), None));
        for p in [
            "clang",
            "libssl-dev",
            "pkg-config",
            "unzip",
            "curl",
            "gdisk",
        ] {
            assert!(built.contains(&p), "{p} in {built:?}");
        }
        let prebuilt = Options::parse(None, &args(&["--prebuilt"])).unwrap();
        let names = apt_names(&wanted_deps(&prebuilt, &x86(), None));
        for p in ["clang", "libssl-dev", "pkg-config", "unzip"] {
            assert!(!names.contains(&p), "{p} in {names:?}");
        }
        assert!(names.contains(&"qemu-utils") && names.contains(&"curl"));
        assert!(BUILD_DEPS.iter().all(|d| d.build) && RUNTIME_DEPS.iter().all(|d| !d.build));
    }

    #[test]
    fn open_vswitch_is_checked_not_installed_here() {
        let all = Options::default();
        assert!(!apt_names(&wanted_deps(&all, &x86(), None)).contains(&"openvswitch-switch"));
        let names = apt_names(&checked_deps(&all, &x86(), None));
        for p in ["openvswitch-switch", "dnsmasq-base", "nftables"] {
            assert!(names.contains(&p), "{p} in {names:?}");
        }
        assert!(!names.contains(&"openvswitch-switch-dpdk"));
        let dpdk = Options::parse(None, &args(&["--ovs-profile", "dpdk"])).unwrap();
        assert!(apt_names(&checked_deps(&dpdk, &x86(), None)).contains(&"openvswitch-switch-dpdk"));
        let none = Options::parse(None, &args(&["--no-networking"])).unwrap();
        assert!(!apt_names(&checked_deps(&none, &x86(), None)).contains(&"openvswitch-switch"));
    }

    #[test]
    fn no_packages_is_saved_and_assets_are_not() {
        assert!(Options::default().packages);
        assert!(!Options::default().render().contains("packages"));
        let o = Options::parse(None, &args(&["--no-packages", "--assets", "/srv/pins"])).unwrap();
        assert!(!o.packages);
        assert_eq!(o.assets.as_deref(), Some(Path::new("/srv/pins")));
        assert!(o.render().contains("packages=false\n"), "{}", o.render());
        assert!(!o.render().contains("/srv/pins"), "{}", o.render());
        let again = Options::parse(Some(&o.render()), &[]).unwrap();
        assert!(!again.packages && again.assets.is_none());
        let back = Options::parse(Some(&o.render()), &args(&["--packages"])).unwrap();
        assert!(back.packages && !back.render().contains("packages"));
    }

    #[test]
    fn missing_report_names_each_package_and_its_check() {
        let deps = checked_deps(&Options::default(), &x86(), None);
        let present = |p: &Probe| !matches!(p, Probe::Cmd("clang" | "ovs-vswitchd" | "qemu-io"));
        assert_eq!(
            missing_report(&deps, Some("apt-get"), present),
            [
                "  qemu-utils (command qemu-io)",
                "  clang (command clang)",
                "  openvswitch-switch (command ovs-vswitchd)",
            ]
        );
        assert_eq!(
            missing_report(&deps, Some("dnf"), present)[0],
            "  qemu-img (command qemu-io)"
        );
        assert!(missing_report(&deps, None, |_| true).is_empty());
        let ovmf = missing_report(&deps, None, |p| !matches!(p, Probe::AnyFile(_)));
        assert!(
            ovmf[0].starts_with("  ovmf (one of /usr/share/OVMF/"),
            "{ovmf:?}"
        );
    }

    #[test]
    fn deps_report_lists_dependencies_and_downloads() {
        let r = deps_report(&Options::default(), &x86(), None, Some("apt-get"));
        assert_eq!(r["version"], 1);
        assert_eq!(r["role"], "standalone");
        assert_eq!(r["package_manager"], "apt-get");
        let deps = r["dependencies"].as_array().unwrap();
        let curl = deps.iter().find(|d| d["package"] == "curl").unwrap();
        assert_eq!(curl["probe"], serde_json::json!({ "command": "curl" }));
        assert_eq!(curl["purpose"], "runtime");
        assert!(curl["min_version"].is_null());
        assert_eq!(curl["packages"]["pacman"], "curl");
        let clang = deps.iter().find(|d| d["package"] == "clang").unwrap();
        assert_eq!(clang["purpose"], "build");
        let ssl = deps.iter().find(|d| d["package"] == "libssl-dev").unwrap();
        assert_eq!(ssl["probe"], serde_json::json!({ "pkg_config": "openssl" }));
        assert!(deps.iter().any(|d| d["package"] == "ovn-central"));
        let names: Vec<_> = r["downloads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["cloud-hypervisor-static", "CLOUDHV.fd"]);
        assert!(
            r["downloads"][0]["url"]
                .as_str()
                .unwrap()
                .ends_with(&format!(
                    "/{CLOUD_HYPERVISOR_VERSION}/cloud-hypervisor-static"
                ))
        );

        let agent = deps_report(&Options::default(), &x86(), Some("agent"), None);
        assert_eq!(agent["role"], "agent");
        let deps = agent["dependencies"].as_array().unwrap();
        assert!(deps.iter().all(|d| d["package"].is_null()));
        assert!(!deps.iter().any(|d| d["packages"]["apt"] == "ovn-central"));

        let pylon = Options::parse(None, &args(&["--with-pylon", "--prebuilt"])).unwrap();
        let r = deps_report(&pylon, &x86(), None, Some("apt-get"));
        assert_eq!(
            r["downloads"].as_array().unwrap().len(),
            2 + PYLON_ASSETS.len()
        );
        assert!(
            !r["dependencies"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["purpose"] == "build")
        );
        let local =
            Options::parse(None, &args(&["--with-pylon", "--pylon-from", "/tmp/p"])).unwrap();
        let r = deps_report(&local, &x86(), None, Some("apt-get"));
        assert_eq!(
            r["downloads"].as_array().unwrap().len(),
            2,
            "a local build isn't downloaded"
        );
    }

    /// On aarch64, `deps` lists Pylon's aarch64 VMM and the firmware
    /// (what a bundle built there downloads), and refuses `--with-pylon`
    /// as the install does, rather than leaving Pylon out unsaid.
    #[test]
    fn deps_on_aarch64_lists_its_downloads_and_refuses_pylon() {
        let arm = Platform {
            os: "linux",
            arch: "aarch64",
        };
        let prebuilt = Options::parse(None, &args(&["--prebuilt"])).unwrap();
        let r = deps_report(&prebuilt, &arm, Some("server"), Some("apt-get"));
        assert_eq!(r["platform"]["arch"], "aarch64");
        let downloads: Vec<_> = r["downloads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["name"].as_str().unwrap().to_string(),
                    a["url"].as_str().unwrap().to_string(),
                    a["sha256"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            downloads
                .iter()
                .map(|(n, _, _)| n.as_str())
                .collect::<Vec<_>>(),
            ["cloud-hypervisor-static-aarch64", "CLOUDHV_EFI.fd"]
        );
        for (name, url, sha) in &downloads {
            assert!(url.ends_with(&format!("/{name}")), "{url}");
            assert_eq!(sha.len(), 64, "{name}");
        }
        // Pylon's VMM, whose restore skips MIDR, REVIDR and AIDR
        // (32-live-migration.md decision 27), not Cloud Hypervisor's.
        assert_eq!(
            downloads[0].1,
            format!(
                "https://github.com/CMKL-APEX/pylon/releases/download/{PYLON_VERSION}/cloud-hypervisor-static-aarch64"
            )
        );
        assert_eq!(downloads[0].2, PYLON_VMM_AARCH64.1);
        assert_eq!(
            cloud_hypervisor_release(&arm),
            format!("Pylon {PYLON_VERSION}")
        );
        assert_eq!(cloud_hypervisor_release(&x86()), CLOUD_HYPERVISOR_VERSION);
        // The record the node reads says the VMM leaves MIDR to the host
        // on aarch64 only (decisions 27, 28).
        assert!(cloud_hypervisor_vmm(&arm).skips_implementation_regs());
        assert!(!cloud_hypervisor_vmm(&x86()).skips_implementation_regs());
        let raw = vmm_record(
            "/usr/local/bin/cloud-hypervisor",
            cloud_hypervisor_vmm(&arm),
            "ab".repeat(32),
        );
        let back: glidex_hv_client::vmm::VmmRecord = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.vmm.source, "pylon");
        assert_eq!(back.vmm.release, PYLON_VERSION);
        assert_eq!(back.path, "/usr/local/bin/cloud-hypervisor");
        assert!(downloads[1].1.contains(EDK2_FIRMWARE_VERSION));

        let pylon = Options::parse(None, &args(&["--with-pylon", "--prebuilt"])).unwrap();
        let err = check_pylon_arch(&pylon, &arm).unwrap_err().to_string();
        assert!(err.contains("x86_64 only"), "{err}");
        assert!(check_pylon_arch(&pylon, &x86()).is_ok());
        assert!(check_pylon_arch(&prebuilt, &arm).is_ok());
        let local =
            Options::parse(None, &args(&["--with-pylon", "--pylon-from", "/tmp/p"])).unwrap();
        assert!(
            check_pylon_arch(&local, &arm).is_ok(),
            "a local build is fine"
        );
    }

    #[test]
    fn assets_come_from_the_directory_and_are_checked() {
        let dir = TempDir::new().unwrap();
        let pin = PinnedAsset {
            name: "cloud-hypervisor-static",
            url: "https://example.com/cloud-hypervisor-static".into(),
            // sha256("abc")
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        let e = asset_in(dir.path(), &pin).unwrap_err().to_string();
        assert!(e.contains("is missing") && e.contains(pin.sha256), "{e}");
        fs::write(dir.path().join(pin.name), "abd").unwrap();
        let e = asset_in(dir.path(), &pin).unwrap_err().to_string();
        assert!(e.contains("has sha256"), "{e}");
        fs::write(dir.path().join(pin.name), "abc").unwrap();
        let out = TempDir::new().unwrap();
        let dest = out.path().join("cloud-hypervisor");
        fetch_pinned(Some(dir.path()), &pin, &dest).unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "abc");

        // Every pinned file is checked before the install changes anything.
        let o = Options::parse(None, &args(&["--assets", &dir.path().to_string_lossy()])).unwrap();
        let e = check_assets(&o, &x86()).unwrap_err().to_string();
        assert!(e.contains("has sha256"), "{e}");
        assert!(check_assets(&Options::default(), &x86()).is_ok());
    }

    #[test]
    fn an_old_ovn_names_the_release_to_install() {
        let m = ovn_too_old(&ovn_match::series_str((26, 3)), "ovn-controller 24.03.8");
        assert!(m.contains("install OVN 26.03 or newer here"), "{m}");
        assert!(m.contains("24.03.8"), "{m}");
    }
}
