//! `launch.json`: everything the shim needs, written by the control plane
//! before it starts the shim (spec/12-reconciliation.md §8.1), and the
//! hypervisor allowlist (§8.3).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const LAUNCH_VERSION: u32 = 1;

/// How long past `ready_timeout_secs` the shim asks systemd to wait for it
/// each time it spawns the hypervisor (`EXTEND_TIMEOUT_USEC`;
/// spec/12-reconciliation.md D22): time to stop a hypervisor that missed
/// its deadline and report why.
pub const START_MARGIN_SECS: u64 = 30;

/// How many times a launch spawns a hypervisor at most: its command line,
/// then its fallback's.
pub const MAX_SPAWNS: u64 = 2;

/// Which hypervisor `argv` runs: decides how the shim checks it is up and
/// how it presses the power button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HypervisorKind {
    CloudHypervisor,
    Qemu,
}

/// QEMU's "retry once without `-cpu host`" (04-hypervisors.md): run `argv`
/// instead if the first attempt exits before its socket answers and its
/// output contains one of `when_output_matches` (case-insensitive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fallback {
    pub argv: Vec<String>,
    pub when_output_matches: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaunchFile {
    pub version: u32,
    pub vm_id: String,
    pub instance_id: String,
    pub hypervisor: HypervisorKind,
    /// The hypervisor command line, carrying the whole VM config (D9).
    pub argv: Vec<String>,
    #[serde(default)]
    pub fallback: Option<Fallback>,
    pub api_socket: String,
    pub console_socket: String,
    pub shim_socket: String,
    pub log_path: String,
    pub log_max_bytes: u64,
    pub ready_timeout_secs: u64,
    pub host_shutdown_grace_secs: u64,
    /// The VM spec this launch was built from, for the control plane's
    /// `RestartRequired` comparison (§7.3). The shim ignores it.
    #[serde(default)]
    pub spec: serde_json::Value,
    /// Poll the hypervisor's block counters this often for the exit
    /// snapshot (spec/13-metering.md D12); 0 = never.
    #[serde(default)]
    pub meter_poll_secs: u64,
    /// Host CPUs the hypervisor and all its threads may run on (NUMA
    /// placement, host-topology §7). Set by the shim before exec, since
    /// the unprivileged control plane cannot write unit drop-ins. Empty:
    /// leave the affinity alone.
    #[serde(default)]
    pub cpu_affinity: Vec<u32>,
    /// QEMU only: vCPU `i` (QMP `cpu-index`) runs on host CPU
    /// `vcpu_pins[i]`, set once QMP answers. QEMU has no option for it;
    /// Cloud Hypervisor takes `--cpus affinity=` instead. Empty: none.
    #[serde(default)]
    pub vcpu_pins: Vec<u32>,
    /// A one-shot run, not a VM (spec/23-kernel-boot.md §10.2): `Running` as
    /// soon as the hypervisor starts, without waiting for its API socket,
    /// so an exit is recorded as usual (status 0: `clean_exit`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub job: bool,
    /// Lock files of the VM's disks on shared datastores: the shim holds a
    /// write lock on each for as long as it runs, taken before the
    /// hypervisor starts, so no other node's hypervisor opens those disks
    /// meanwhile (spec/24-storage.md S16). Empty: none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volume_locks: Vec<String>,
    /// Cgroup v2 `cpu.weight` (1..=10000, default 100); spec/30-pylon.md §5.
    #[serde(default = "default_cpu_weight")]
    pub cpu_weight: u32,
    /// Cloud Hypervisor only: a live migration's target
    /// (spec/32-live-migration.md §4). `argv` starts a VMM with no VM; once
    /// its socket answers the shim asks it to receive the VM over this URL
    /// (`unix:<absolute path>`), and the instance is `Receiving` until the
    /// guest runs here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receive: Option<String>,
    /// Cloud Hypervisor (and Pylon) only: a VM restored from a snapshot
    /// (spec/33-agent-sandboxes.md §5). `argv` starts a VMM with no VM;
    /// once its socket answers the shim asks it to restore from
    /// `restore.source` and resume the guest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<Restore>,
    /// The VM's vsock device (spec/29-workload-identity.md §7.2): the
    /// host's Unix socket under Cloud Hypervisor, which the shim clears
    /// before the hypervisor binds it and after it exits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsock_socket: Option<String>,
    /// The CID it holds on the host (QEMU), so a control plane adopting
    /// the instance knows it. The shim ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsock_cid: Option<u32>,
    /// Cloud Hypervisor only: relay the guest's vsock connections to this
    /// port on to glidex-metad (`crate::vsock_relay`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsock_relay: Option<VsockRelay>,
}

/// Where a Cloud Hypervisor guest's metadata connections go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VsockRelay {
    /// The guest's port on the host.
    pub port: u32,
    /// glidex-metad's relay socket.
    pub to: String,
}

/// Where and how a VM is restored (`LaunchFile::restore`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restore {
    /// The snapshot's directory, absolute: a fork's own (spec/33 D18).
    pub source: String,
    #[serde(default)]
    pub mode: glidex_hv_client::ch::MemoryRestoreMode,
    /// How long the restore may take before the launch fails.
    #[serde(default = "default_restore_secs")]
    pub timeout_secs: u64,
}

pub fn default_restore_secs() -> u64 {
    300
}

pub fn default_cpu_weight() -> u32 {
    100
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("cannot read {0}: {1}")]
    Read(String, std::io::Error),
    #[error("{0} is not a valid launch file: {1}")]
    Parse(String, serde_json::Error),
    #[error("unsupported launch file version {0}")]
    Version(u32),
    #[error("launch file is for VM {found}, not {expected}")]
    WrongVm { expected: String, found: String },
    #[error("{0}")]
    Invalid(String),
    #[error("{0} is not an allowed hypervisor binary (see /etc/glidex/vm-shim.json)")]
    NotAllowed(String),
}

impl LaunchFile {
    pub fn read(path: &Path) -> Result<Self, LaunchError> {
        let shown = path.display().to_string();
        let bytes = std::fs::read(path).map_err(|e| LaunchError::Read(shown.clone(), e))?;
        let f: LaunchFile =
            serde_json::from_slice(&bytes).map_err(|e| LaunchError::Parse(shown, e))?;
        if f.version != LAUNCH_VERSION {
            return Err(LaunchError::Version(f.version));
        }
        Ok(f)
    }

    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::util::write_atomic(path, &bytes)
    }

    /// Structural checks plus the allowlist for every command it may run.
    pub fn validate(
        &self,
        expected_vm: Option<&str>,
        allowed: &[PathBuf],
    ) -> Result<(), LaunchError> {
        if let Some(vm) = expected_vm
            && vm != self.vm_id
        {
            return Err(LaunchError::WrongVm {
                expected: vm.to_string(),
                found: self.vm_id.clone(),
            });
        }
        if self.argv.is_empty() {
            return Err(LaunchError::Invalid("argv is empty".into()));
        }
        for path in [
            &self.api_socket,
            &self.console_socket,
            &self.shim_socket,
            &self.log_path,
        ] {
            if !Path::new(path).is_absolute() {
                return Err(LaunchError::Invalid(format!(
                    "{} is not an absolute path",
                    path
                )));
            }
        }
        check_allowed(&self.argv[0], allowed)?;
        if let Some(fb) = &self.fallback {
            if fb.argv.is_empty() {
                return Err(LaunchError::Invalid("fallback argv is empty".into()));
            }
            check_allowed(&fb.argv[0], allowed)?;
        }
        if let Some(c) = self
            .cpu_affinity
            .iter()
            .chain(&self.vcpu_pins)
            .find(|&&c| c >= crate::util::CPU_SETSIZE)
        {
            return Err(LaunchError::Invalid(format!(
                "CPU {} is out of range (at most {})",
                c,
                crate::util::CPU_SETSIZE - 1
            )));
        }
        if let Some(url) = &self.receive {
            if self.hypervisor != HypervisorKind::CloudHypervisor || self.job {
                return Err(LaunchError::Invalid(
                    "receive is for a Cloud Hypervisor VM".into(),
                ));
            }
            if !url
                .strip_prefix("unix:")
                .is_some_and(|p| Path::new(p).is_absolute())
            {
                return Err(LaunchError::Invalid(format!(
                    "receive {url:?}: not unix:<absolute path>"
                )));
            }
        }
        if let Some(r) = &self.restore {
            if self.hypervisor != HypervisorKind::CloudHypervisor || self.job {
                return Err(LaunchError::Invalid(
                    "restore is for a Cloud Hypervisor or Pylon VM".into(),
                ));
            }
            if self.receive.is_some() {
                return Err(LaunchError::Invalid(
                    "a launch either receives or restores, not both".into(),
                ));
            }
            if !Path::new(&r.source).is_absolute() {
                return Err(LaunchError::Invalid(format!(
                    "restore source {:?} is not an absolute path",
                    r.source
                )));
            }
        }
        if !self.vcpu_pins.is_empty() && self.hypervisor == HypervisorKind::CloudHypervisor {
            return Err(LaunchError::Invalid(
                "vcpu_pins is for QEMU; Cloud Hypervisor pins vCPUs with --cpus affinity=".into(),
            ));
        }
        Ok(())
    }
}

fn check_allowed(binary: &str, allowed: &[PathBuf]) -> Result<(), LaunchError> {
    let canon =
        std::fs::canonicalize(binary).map_err(|_| LaunchError::NotAllowed(binary.to_string()))?;
    if allowed.contains(&canon) {
        Ok(())
    } else {
        Err(LaunchError::NotAllowed(binary.to_string()))
    }
}

/// Where the installer writes the allowlist (root-owned, 0644).
pub const ALLOWLIST_PATH: &str = "/etc/glidex/vm-shim.json";

#[derive(Deserialize)]
struct AllowlistFile {
    hypervisors: Vec<String>,
}

/// The canonical paths of the hypervisor binaries the shim may run:
/// `/etc/glidex/vm-shim.json`, or else every `cloud-hypervisor` and
/// `qemu-system-<arch>` in `/usr/local/bin` and `/usr/bin`.
///
/// Outside systemd (no `INVOCATION_ID`: dev runs and tests), the
/// colon-separated `GLIDEX_VM_SHIM_ALLOW` adds to the list. A unit's
/// environment is fixed by its unit file, so the control plane cannot use
/// this to widen what a `glidex-vm@` unit runs.
pub fn allowed_binaries() -> Vec<PathBuf> {
    allowed_binaries_from(Path::new(ALLOWLIST_PATH))
}

pub fn allowed_binaries_from(file: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = match std::fs::read(file) {
        Ok(bytes) => match serde_json::from_slice::<AllowlistFile>(&bytes) {
            Ok(f) => f
                .hypervisors
                .iter()
                .filter_map(|p| std::fs::canonicalize(p).ok())
                .collect(),
            Err(e) => {
                eprintln!(
                    "glidex-vm-shim: ignoring unreadable {}: {}",
                    file.display(),
                    e
                );
                Vec::new()
            }
        },
        Err(_) => default_binaries(),
    };
    if std::env::var_os("INVOCATION_ID").is_none()
        && let Ok(extra) = std::env::var("GLIDEX_VM_SHIM_ALLOW")
    {
        out.extend(
            extra
                .split(':')
                .filter(|s| !s.is_empty())
                .filter_map(|p| std::fs::canonicalize(p).ok()),
        );
    }
    out
}

fn default_binaries() -> Vec<PathBuf> {
    let qemu = format!("qemu-system-{}", std::env::consts::ARCH);
    ["/usr/local/bin", "/usr/bin"]
        .iter()
        .flat_map(|dir| {
            ["cloud-hypervisor", "pylon", qemu.as_str()].map(|name| Path::new(dir).join(name))
        })
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn sample(dir: &Path, argv0: &str) -> LaunchFile {
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        LaunchFile {
            version: LAUNCH_VERSION,
            vm_id: "vm-1".into(),
            instance_id: "inst-1".into(),
            hypervisor: HypervisorKind::CloudHypervisor,
            argv: vec![argv0.into(), "--api-socket".into()],
            fallback: None,
            api_socket: p("api.sock"),
            console_socket: p("console.sock"),
            shim_socket: p("shim.sock"),
            log_path: p("console.log"),
            log_max_bytes: 1 << 20,
            ready_timeout_secs: 5,
            host_shutdown_grace_secs: 0,
            spec: serde_json::Value::Null,
            meter_poll_secs: 0,
            cpu_affinity: vec![],
            vcpu_pins: vec![],
            job: false,
            volume_locks: vec![],
            cpu_weight: 100,
            receive: None,
            restore: None,
            vsock_socket: None,
            vsock_cid: None,
            vsock_relay: None,
        }
    }

    #[test]
    fn round_trips_and_checks_version() {
        let dir = tempfile::tempdir().unwrap();
        let f = sample(dir.path(), "/bin/true");
        let path = dir.path().join(crate::LAUNCH_FILE);
        f.write(&path).unwrap();
        assert_eq!(LaunchFile::read(&path).unwrap(), f);
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        v["version"] = 2.into();
        std::fs::write(&path, v.to_string()).unwrap();
        assert!(matches!(
            LaunchFile::read(&path),
            Err(LaunchError::Version(2))
        ));
    }

    #[test]
    fn placement_fields_round_trip_and_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::LAUNCH_FILE);
        let mut f = sample(dir.path(), "/bin/true");
        f.hypervisor = HypervisorKind::Qemu;
        f.cpu_affinity = vec![64, 65, 66, 67];
        f.vcpu_pins = vec![64, 65];
        f.write(&path).unwrap();
        assert_eq!(LaunchFile::read(&path).unwrap(), f);

        // A launch file from before NUMA placement: no fields, no binding.
        let mut v = serde_json::to_value(sample(dir.path(), "/bin/true")).unwrap();
        let o = v.as_object_mut().unwrap();
        o.remove("cpu_affinity");
        o.remove("vcpu_pins");
        std::fs::write(&path, v.to_string()).unwrap();
        let old = LaunchFile::read(&path).unwrap();
        assert!(old.cpu_affinity.is_empty() && old.vcpu_pins.is_empty());
    }

    #[test]
    fn cpu_weight_rounds_trip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::LAUNCH_FILE);
        let mut f = sample(dir.path(), "/bin/true");
        f.cpu_weight = 500;
        f.write(&path).unwrap();
        assert_eq!(LaunchFile::read(&path).unwrap().cpu_weight, 500);

        // Omitted cpu_weight in JSON defaults to 100
        let mut v = serde_json::to_value(sample(dir.path(), "/bin/true")).unwrap();
        let o = v.as_object_mut().unwrap();
        o.remove("cpu_weight");
        std::fs::write(&path, v.to_string()).unwrap();
        let parsed = LaunchFile::read(&path).unwrap();
        assert_eq!(parsed.cpu_weight, 100);
    }

    #[test]
    fn placement_fields_are_validated() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("hv");
        std::fs::write(&bin, "").unwrap();
        let allowed = vec![std::fs::canonicalize(&bin).unwrap()];
        let mut f = sample(dir.path(), bin.to_str().unwrap());
        f.cpu_affinity = vec![0, 1023];
        f.validate(None, &allowed).unwrap();
        f.cpu_affinity = vec![1024];
        assert!(
            matches!(f.validate(None, &allowed), Err(LaunchError::Invalid(m)) if m.contains("1024"))
        );
        f.cpu_affinity = vec![];
        f.vcpu_pins = vec![3];
        assert!(
            matches!(f.validate(None, &allowed), Err(LaunchError::Invalid(m)) if m.contains("vcpu_pins"))
        );
        f.hypervisor = HypervisorKind::Qemu;
        f.validate(None, &allowed).unwrap();
        f.vcpu_pins = vec![3, 4096];
        assert!(
            matches!(f.validate(None, &allowed), Err(LaunchError::Invalid(m)) if m.contains("4096"))
        );
    }

    #[test]
    fn a_restore_is_a_cloud_hypervisor_vms_from_an_absolute_directory() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("hv");
        std::fs::write(&bin, "").unwrap();
        let allowed = vec![std::fs::canonicalize(&bin).unwrap()];
        let path = dir.path().join(crate::LAUNCH_FILE);
        let mut f = sample(dir.path(), bin.to_str().unwrap());
        f.restore = Some(Restore {
            source: "/run/glidex/vms/v/restore".into(),
            mode: glidex_hv_client::ch::MemoryRestoreMode::CopyOnWrite,
            timeout_secs: 60,
        });
        f.validate(None, &allowed).unwrap();
        f.write(&path).unwrap();
        assert_eq!(LaunchFile::read(&path).unwrap(), f);
        let ok = f.clone();
        f.restore.as_mut().unwrap().source = "relative/dir".into();
        assert!(matches!(
            f.validate(None, &allowed),
            Err(LaunchError::Invalid(_))
        ));
        let mut f = ok.clone();
        f.receive = Some("unix:/m.sock".into());
        assert!(
            matches!(f.validate(None, &allowed), Err(LaunchError::Invalid(m)) if m.contains("not both"))
        );
        let mut f = ok.clone();
        f.hypervisor = HypervisorKind::Qemu;
        assert!(matches!(
            f.validate(None, &allowed),
            Err(LaunchError::Invalid(_))
        ));
        // Mode and wait default when left out; older launch files have none.
        let mut v = serde_json::to_value(&ok).unwrap();
        let r = v["restore"].as_object_mut().unwrap();
        r.remove("mode");
        r.remove("timeout_secs");
        std::fs::write(&path, v.to_string()).unwrap();
        let read = LaunchFile::read(&path).unwrap().restore.unwrap();
        assert_eq!(read.mode, glidex_hv_client::ch::MemoryRestoreMode::Copy);
        assert_eq!(read.timeout_secs, default_restore_secs());
        v.as_object_mut().unwrap().remove("restore");
        std::fs::write(&path, v.to_string()).unwrap();
        assert_eq!(LaunchFile::read(&path).unwrap().restore, None);
    }

    #[test]
    fn a_receive_is_a_cloud_hypervisor_vms_over_a_unix_socket() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("hv");
        std::fs::write(&bin, "").unwrap();
        let allowed = vec![std::fs::canonicalize(&bin).unwrap()];
        let path = dir.path().join(crate::LAUNCH_FILE);
        let mut f = sample(dir.path(), bin.to_str().unwrap());
        f.receive = Some("unix:/run/glidex/vms/v/migration.sock".into());
        f.validate(None, &allowed).unwrap();
        f.write(&path).unwrap();
        assert_eq!(LaunchFile::read(&path).unwrap(), f);
        for url in ["tcp:10.0.0.1:6000", "unix:relative.sock", "/abs.sock"] {
            f.receive = Some(url.into());
            assert!(
                matches!(f.validate(None, &allowed), Err(LaunchError::Invalid(_))),
                "{url}"
            );
        }
        f.receive = Some("unix:/m.sock".into());
        f.hypervisor = HypervisorKind::Qemu;
        assert!(matches!(
            f.validate(None, &allowed),
            Err(LaunchError::Invalid(_))
        ));
        // An older launch file has none.
        let mut v = serde_json::to_value(sample(dir.path(), "/bin/true")).unwrap();
        v.as_object_mut().unwrap().remove("receive");
        std::fs::write(&path, v.to_string()).unwrap();
        assert_eq!(LaunchFile::read(&path).unwrap().receive, None);
    }

    #[test]
    fn allowlist_is_enforced_on_canonical_paths() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("hv");
        std::fs::write(&bin, "").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&bin, &link).unwrap();
        let allowed = vec![std::fs::canonicalize(&bin).unwrap()];

        let f = sample(dir.path(), link.to_str().unwrap());
        f.validate(Some("vm-1"), &allowed).unwrap();
        assert!(matches!(
            f.validate(Some("vm-2"), &allowed),
            Err(LaunchError::WrongVm { .. })
        ));
        assert!(matches!(
            sample(dir.path(), "/bin/sh").validate(None, &allowed),
            Err(LaunchError::NotAllowed(_))
        ));

        let mut fb = sample(dir.path(), bin.to_str().unwrap());
        fb.fallback = Some(Fallback {
            argv: vec!["/bin/sh".into()],
            when_output_matches: vec![],
        });
        assert!(matches!(
            fb.validate(None, &allowed),
            Err(LaunchError::NotAllowed(_))
        ));
    }

    #[test]
    fn allowlist_file_replaces_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("hv");
        std::fs::write(&bin, "").unwrap();
        let file = dir.path().join("vm-shim.json");
        std::fs::write(
            &file,
            serde_json::json!({"hypervisors": [bin, "/nonexistent/qemu"]}).to_string(),
        )
        .unwrap();
        let list = allowed_binaries_from(&file);
        assert!(list.contains(&std::fs::canonicalize(&bin).unwrap()));
        assert!(!list.iter().any(|p| p.ends_with("cloud-hypervisor")));
    }
}
