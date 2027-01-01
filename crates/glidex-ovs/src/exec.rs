//! Running host commands.
//!
//! Everything glidex-ovs does to the host goes through [`Exec`], so tests
//! can swap in [`RecordingExec`] and assert the exact commands. Programs
//! come from the closed [`Program`] enum and arguments are passed as a
//! vector, never through a shell, so no caller can make netd run an
//! arbitrary program or inject shell syntax.

use crate::OvsError;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The only programs glidex-ovs ever runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Program {
    OvsVsctl,
    OvsAppctl,
    /// OpenFlow rules: VM port checks (spec/09-networking.md §9.1) and the
    /// metadata endpoint (spec/29-workload-identity.md §7.1).
    OvsOfctl,
    OvsVswitchd,
    OvnNbctl,
    OvnSbctl,
    Ip,
    /// An `ip` that can mark addresses (`IFA_PROTO`): `PATH`'s, or else the
    /// one NVIDIA's drivers install (spec/09-networking.md §8.7.2).
    IpAddrProto,
    /// A NIC's PFC and DSCP mappings (spec/09-networking.md §8.7.4).
    Dcb,
    /// NVIDIA's tool, only to give a port's DCBX back to its firmware.
    MlnxQos,
    /// A NIC's link pause, which PFC turns off.
    Ethtool,
    /// What the switch announces, when `lldpd` runs.
    Lldpctl,
    Nft,
    /// Conntrack accounting of router SNAT zones (spec/14-clustering.md §13.3).
    Conntrack,
    Iptables,
    Sysctl,
    AptGet,
    Dnf,
    UpdateAlternatives,
    Getcap,
    /// Loading `vfio-pci` before a device is bound to it (spec/27-gpu-vms.md G17).
    Modprobe,
    Systemctl,
    /// Joining a server's OVN databases to the cluster's (spec/14-clustering.md §5.7).
    OvsdbTool,
    /// Moving stale OVN database files aside before that.
    Mv,
    Dnsmasq,
    Ping,
    Ss,
    DpkgQuery,
    // Pinned source build (spec §6.3).
    Curl,
    Sha256sum,
    Tar,
    Meson,
    Ninja,
    Make,
    /// `./configure` in the command's working directory (never on PATH).
    Configure,
}

impl Program {
    pub fn name(self) -> &'static str {
        match self {
            Program::OvsVsctl => "ovs-vsctl",
            Program::OvsAppctl => "ovs-appctl",
            Program::OvsOfctl => "ovs-ofctl",
            Program::OvsVswitchd => "ovs-vswitchd",
            Program::OvnNbctl => "ovn-nbctl",
            Program::OvnSbctl => "ovn-sbctl",
            Program::Ip | Program::IpAddrProto => "ip",
            Program::Dcb => "dcb",
            Program::MlnxQos => "mlnx_qos",
            Program::Ethtool => "ethtool",
            Program::Lldpctl => "lldpctl",
            Program::Nft => "nft",
            Program::Conntrack => "conntrack",
            Program::Iptables => "iptables",
            Program::Sysctl => "sysctl",
            Program::AptGet => "apt-get",
            Program::Dnf => "dnf",
            Program::UpdateAlternatives => "update-alternatives",
            Program::Getcap => "getcap",
            Program::Modprobe => "modprobe",
            Program::Systemctl => "systemctl",
            Program::OvsdbTool => "ovsdb-tool",
            Program::Mv => "mv",
            Program::Dnsmasq => "dnsmasq",
            Program::Ping => "ping",
            Program::Ss => "ss",
            Program::DpkgQuery => "dpkg-query",
            Program::Curl => "curl",
            Program::Sha256sum => "sha256sum",
            Program::Tar => "tar",
            Program::Meson => "meson",
            Program::Ninja => "ninja",
            Program::Make => "make",
            Program::Configure => "./configure",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub program: Program,
    pub args: Vec<String>,
    pub stdin: Option<Vec<u8>>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
    pub cwd: Option<PathBuf>,
}

impl Cmd {
    pub fn new<I, S>(program: Program, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            program,
            args: args.into_iter().map(Into::into).collect(),
            stdin: None,
            env: Vec::new(),
            timeout: Duration::from_secs(30),
            cwd: None,
        }
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn stdin(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(data.into());
        self
    }

    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_string(), value.to_string()));
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// `program arg1 arg2 …` for logs and test assertions.
    pub fn display(&self) -> String {
        std::iter::once(self.program.name().to_string())
            .chain(self.args.iter().cloned())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn ok(stdout: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 0,
            stdout: stdout.into(),
            stderr: Vec::new(),
        }
    }

    pub fn failed(status: i32, stderr: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            stdout: Vec::new(),
            stderr: stderr.into(),
        }
    }

    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

pub trait Exec: Send + Sync {
    /// Run a command. A non-zero exit is returned as `Ok(Output)`; use
    /// [`Exec::check`] to turn it into an error.
    fn run(&self, cmd: &Cmd) -> Result<Output, OvsError>;
    fn read_file(&self, path: &Path) -> Result<String, OvsError>;
    /// A binary file (a PCI device's `config`).
    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, OvsError> {
        self.read_file(path).map(String::into_bytes)
    }
    fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), OvsError>;
    /// Write `data` at `offset` in an existing file, leaving the rest (a
    /// register in a PCI device's `config`).
    fn write_bytes_at(&self, path: &Path, _offset: u64, _data: &[u8]) -> Result<(), OvsError> {
        Err(OvsError::Io(format!(
            "{}: writing at an offset isn't supported here",
            path.display()
        )))
    }
    fn remove_file(&self, path: &Path) -> Result<(), OvsError>;
    /// Create a directory (and parents) and set its mode.
    fn create_dir(&self, path: &Path, mode: u32) -> Result<(), OvsError>;
    fn exists(&self, path: &Path) -> bool;
    /// The names in a directory; empty when it can't be read.
    fn list_dir(&self, _path: &Path) -> Vec<String> {
        Vec::new()
    }
    /// The file name a symlink points at (`iommu_group` → `31`).
    fn link_name(&self, _path: &Path) -> Option<String> {
        None
    }
    /// The whole target of a symlink (`/proc/<pid>/fd/<n>` → `/dev/vfio/31`).
    fn read_link(&self, _path: &Path) -> Option<String> {
        None
    }
    /// Give a file to group `group` with `mode` (a VFIO group device to the
    /// VMs' group, spec/22-host-topology.md §5.3).
    fn set_group_mode(&self, _path: &Path, _group: &str, _mode: u32) -> Result<(), OvsError> {
        Ok(())
    }

    /// Use OVS tools from `dir` (a source-built prefix) from now on.
    fn set_ovs_bin_dir(&self, _dir: Option<PathBuf>) {}

    /// Run and require exit status 0.
    fn check(&self, cmd: &Cmd) -> Result<Output, OvsError> {
        let out = self.run(cmd)?;
        if out.status == 0 {
            Ok(out)
        } else {
            Err(OvsError::command_failed(cmd, &out))
        }
    }
}

/// Runs real commands. `ovs_bin_dir` lets a source-built OVS prefix take
/// precedence over `PATH` for OVS tools. With `sudo`, every command runs
/// through `sudo` (the installer, which runs as the user); file writes are
/// then refused, since nothing in that path needs them.
pub struct SystemExec {
    ovs_bin_dir: Mutex<Option<PathBuf>>,
    /// The `ip` found for [`Program::IpAddrProto`].
    addr_proto_ip: Mutex<Option<PathBuf>>,
    sudo: bool,
}

/// Where NVIDIA's drivers (MLNX_OFED, DOCA) put their own iproute2, which
/// isn't on `PATH`.
const NVIDIA_IP: &str = "/opt/mellanox/iproute2/sbin/ip";

/// Whether `ip` can mark addresses, by its own usage text: `ip address help`
/// changes nothing, and names `ADDRPROTO` only where `proto` is taken.
fn marks_addresses(ip: &Path) -> bool {
    Command::new(ip)
        .args(["address", "help"])
        .env_remove("NOTIFY_SOCKET")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| usage_has_addr_proto(&o.stdout) || usage_has_addr_proto(&o.stderr))
}

fn usage_has_addr_proto(usage: &[u8]) -> bool {
    String::from_utf8_lossy(usage).contains("ADDRPROTO")
}

impl SystemExec {
    pub fn new() -> Self {
        Self {
            ovs_bin_dir: Mutex::new(None),
            addr_proto_ip: Mutex::new(None),
            sudo: false,
        }
    }

    pub fn with_ovs_bin_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            ovs_bin_dir: Mutex::new(Some(dir.into())),
            addr_proto_ip: Mutex::new(None),
            sudo: false,
        }
    }

    /// Run commands via `sudo`. Call `sudo -v` first so a password prompt
    /// doesn't count against a command's timeout.
    pub fn sudo() -> Self {
        Self {
            ovs_bin_dir: Mutex::new(None),
            addr_proto_ip: Mutex::new(None),
            sudo: true,
        }
    }

    /// The first `ip` that `marks` addresses. One that was found is kept
    /// while it is there. With none it is `PATH`'s, whose refusal says why,
    /// and the next command looks again: a package may bring one.
    fn addr_proto_ip(&self, marks: impl Fn(&Path) -> bool) -> PathBuf {
        let on_path = Path::new(Program::Ip.name());
        let mut found = self.addr_proto_ip.lock().unwrap();
        if let Some(ip) = found.as_deref()
            && (ip == on_path || ip.is_file())
        {
            return ip.to_path_buf();
        }
        *found = [on_path, Path::new(NVIDIA_IP)]
            .into_iter()
            .find(|ip| marks(ip))
            .map(Path::to_path_buf);
        found.clone().unwrap_or_else(|| on_path.to_path_buf())
    }

    fn resolve(&self, cmd: &Cmd) -> Result<PathBuf, OvsError> {
        let program = cmd.program;
        if program == Program::IpAddrProto {
            return Ok(self.addr_proto_ip(marks_addresses));
        }
        if program == Program::Configure {
            // Absolute, so it can only ever be the build tree's script.
            return cmd
                .cwd
                .as_ref()
                .map(|d| d.join("configure"))
                .ok_or_else(|| OvsError::Io("./configure needs a working directory".into()));
        }
        if matches!(
            program,
            Program::OvsVsctl | Program::OvsAppctl | Program::OvsVswitchd
        ) && let Some(dir) = self.ovs_bin_dir.lock().unwrap().as_ref()
        {
            // ovs-vswitchd lives in sbin/ of a source prefix.
            let sbin = dir.parent().map(|p| p.join("sbin").join(program.name()));
            return Ok(match (program, sbin) {
                (Program::OvsVswitchd, Some(p)) => p,
                _ => dir.join(program.name()),
            });
        }
        Ok(PathBuf::from(program.name()))
    }
}

impl Default for SystemExec {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemExec {
    /// The process for `cmd`, run as `program`.
    fn command(&self, cmd: &Cmd, program: &Path) -> Command {
        let mut command = if self.sudo {
            // sudo resets the environment; pass variables through `env`.
            let mut c = Command::new("sudo");
            if !cmd.env.is_empty() {
                c.arg("env");
                c.args(cmd.env.iter().map(|(k, v)| format!("{}={}", k, v)));
            }
            c.arg(program);
            c
        } else {
            Command::new(program)
        };
        // systemd's notify socket is the service's own (netd is
        // `Type=notify`, `NotifyAccess=main`). A child that inherits it may
        // send to it: systemctl 255 sends `EXIT_STATUS=` as it exits, and
        // systemd logs a warning for each message from a PID that isn't the
        // main one.
        command.env_remove("NOTIFY_SOCKET");
        if !self.sudo {
            command.envs(cmd.env.iter().map(|(k, v)| (k, v)));
        }
        if let Some(dir) = &cmd.cwd {
            command.current_dir(dir);
        }
        // The OVN clients log to syslog at INFO: each command line ("Called
        // as …") and each clustered server that isn't the leader. The leader's
        // network controller runs hundreds a minute, which buried the
        // journal; warnings and errors still go.
        if matches!(cmd.program, Program::OvnNbctl | Program::OvnSbctl) {
            command.arg("-vsyslog:warn");
        }
        command
    }
}

impl Exec for SystemExec {
    fn run(&self, cmd: &Cmd) -> Result<Output, OvsError> {
        let program = self.resolve(cmd)?;
        let mut command = self.command(cmd, &program);
        let mut child = command
            .args(&cmd.args)
            .stdin(if cmd.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| OvsError::Io(format!("{}: {}", cmd.program.name(), e)))?;

        if let Some(data) = &cmd.stdin {
            let mut stdin = child.stdin.take().expect("piped stdin");
            stdin
                .write_all(data)
                .map_err(|e| OvsError::Io(format!("{} stdin: {}", cmd.program.name(), e)))?;
        }

        // Drain output on threads so a chatty child can't block on a full pipe.
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let out_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        });
        let err_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        });

        let deadline = Instant::now() + cmd.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(OvsError::Io(format!(
                        "{} timed out after {:?}",
                        cmd.display(),
                        cmd.timeout
                    )));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(OvsError::Io(format!("{}: {}", cmd.program.name(), e))),
            }
        };

        Ok(Output {
            status: status.code().unwrap_or(-1),
            stdout: out_thread.join().unwrap_or_default(),
            stderr: err_thread.join().unwrap_or_default(),
        })
    }

    fn read_file(&self, path: &Path) -> Result<String, OvsError> {
        std::fs::read_to_string(path)
            .map_err(|e| OvsError::Io(format!("{}: {}", path.display(), e)))
    }

    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, OvsError> {
        std::fs::read(path).map_err(|e| OvsError::Io(format!("{}: {}", path.display(), e)))
    }

    fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), OvsError> {
        if self.sudo {
            return Err(OvsError::Io(format!(
                "refusing to write {} via sudo",
                path.display()
            )));
        }
        std::fs::write(path, data).map_err(|e| OvsError::Io(format!("{}: {}", path.display(), e)))
    }

    fn write_bytes_at(&self, path: &Path, offset: u64, data: &[u8]) -> Result<(), OvsError> {
        use std::os::unix::fs::FileExt;
        if self.sudo {
            return Err(OvsError::Io(format!(
                "refusing to write {} via sudo",
                path.display()
            )));
        }
        let io = |e: std::io::Error| OvsError::Io(format!("{}: {}", path.display(), e));
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(io)?;
        f.write_all_at(data, offset).map_err(io)
    }

    fn remove_file(&self, path: &Path) -> Result<(), OvsError> {
        if self.sudo {
            return Err(OvsError::Io(format!(
                "refusing to remove {} via sudo",
                path.display()
            )));
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(OvsError::Io(format!("{}: {}", path.display(), e))),
        }
    }

    fn create_dir(&self, path: &Path, mode: u32) -> Result<(), OvsError> {
        use std::os::unix::fs::PermissionsExt;
        if self.sudo {
            return Err(OvsError::Io(format!(
                "refusing to create {} via sudo",
                path.display()
            )));
        }
        let err = |e: std::io::Error| OvsError::Io(format!("{}: {}", path.display(), e));
        std::fs::create_dir_all(path).map_err(err)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(err)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn list_dir(&self, path: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(path)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn link_name(&self, path: &Path) -> Option<String> {
        std::fs::read_link(path)
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
    }

    fn read_link(&self, path: &Path) -> Option<String> {
        std::fs::read_link(path)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn set_group_mode(&self, path: &Path, group: &str, mode: u32) -> Result<(), OvsError> {
        use std::os::unix::fs::PermissionsExt;
        let gid = std::fs::read_to_string("/etc/group")
            .ok()
            .and_then(|g| {
                g.lines().find_map(|l| {
                    let mut f = l.split(':');
                    (f.next() == Some(group))
                        .then(|| f.nth(1).and_then(|id| id.parse::<u32>().ok()))
                        .flatten()
                })
            })
            .ok_or_else(|| OvsError::Io(format!("no group {group}")))?;
        std::os::unix::fs::chown(path, None, Some(gid))
            .map_err(|e| OvsError::Io(format!("{}: {e}", path.display())))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| OvsError::Io(format!("{}: {e}", path.display())))
    }

    fn set_ovs_bin_dir(&self, dir: Option<PathBuf>) {
        *self.ovs_bin_dir.lock().unwrap() = dir;
    }
}

/// Test double: returns scripted outputs and records every call.
///
/// Responses are matched by the longest registered prefix of the command
/// line (`"ovs-vsctl br-exists gxbr"`); unmatched commands succeed with
/// empty output, so tests only script what they care about.
#[derive(Default)]
pub struct RecordingExec {
    responses: Mutex<Vec<(String, VecDeque<Output>)>>,
    files: Mutex<Vec<(PathBuf, String)>>,
    links: Mutex<Vec<(PathBuf, String)>>,
    binaries: Mutex<Vec<(PathBuf, Vec<u8>)>>,
    calls: Mutex<Vec<String>>,
    writes: Mutex<Vec<(PathBuf, Vec<u8>)>>,
}

impl RecordingExec {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue an output for commands starting with `prefix`. Several
    /// outputs for one prefix are returned in order; the last one repeats.
    pub fn on(&self, prefix: &str, output: Output) -> &Self {
        let mut responses = self.responses.lock().unwrap();
        match responses.iter_mut().find(|(p, _)| p == prefix) {
            Some((_, queue)) => queue.push_back(output),
            None => responses.push((prefix.to_string(), VecDeque::from([output]))),
        }
        self
    }

    /// Replace any queued outputs for `prefix` with this one.
    pub fn set(&self, prefix: &str, output: Output) -> &Self {
        let mut responses = self.responses.lock().unwrap();
        responses.retain(|(p, _)| p != prefix);
        responses.push((prefix.to_string(), VecDeque::from([output])));
        self
    }

    /// A symlink at `path` whose target's file name is `name`.
    pub fn link(&self, path: &str, name: &str) -> &Self {
        self.links
            .lock()
            .unwrap()
            .push((PathBuf::from(path), name.to_string()));
        self
    }

    pub fn file(&self, path: &str, contents: &str) -> &Self {
        self.files
            .lock()
            .unwrap()
            .push((PathBuf::from(path), contents.to_string()));
        self
    }

    /// A binary file, for [`Exec::read_bytes`].
    pub fn bytes(&self, path: &str, contents: &[u8]) -> &Self {
        self.binaries
            .lock()
            .unwrap()
            .push((PathBuf::from(path), contents.to_vec()));
        self
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub fn writes(&self) -> Vec<(PathBuf, Vec<u8>)> {
        self.writes.lock().unwrap().clone()
    }

    pub fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }
}

impl Exec for RecordingExec {
    fn run(&self, cmd: &Cmd) -> Result<Output, OvsError> {
        let line = cmd.display();
        let mut recorded = line.clone();
        if let Some(dir) = &cmd.cwd {
            recorded.push_str(&format!(" (in {})", dir.display()));
        }
        if let Some(stdin) = &cmd.stdin {
            recorded.push_str(" <<< ");
            recorded.push_str(&String::from_utf8_lossy(stdin));
        }
        self.calls.lock().unwrap().push(recorded);

        let mut responses = self.responses.lock().unwrap();
        let best = responses
            .iter_mut()
            .filter(|(prefix, _)| line.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len());
        Ok(match best {
            Some((_, queue)) if queue.len() > 1 => queue.pop_front().unwrap(),
            Some((_, queue)) => queue.front().cloned().unwrap_or_default(),
            None => Output::default(),
        })
    }

    fn read_file(&self, path: &Path) -> Result<String, OvsError> {
        self.files
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p == path)
            .map(|(_, c)| c.clone())
            .ok_or_else(|| OvsError::Io(format!("{}: not found", path.display())))
    }

    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, OvsError> {
        let binary = self
            .binaries
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p == path)
            .map(|(_, c)| c.clone());
        match binary {
            Some(b) => Ok(b),
            None => self.read_file(path).map(String::into_bytes),
        }
    }

    fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), OvsError> {
        self.writes
            .lock()
            .unwrap()
            .push((path.to_path_buf(), data.to_vec()));
        self.files.lock().unwrap().push((
            path.to_path_buf(),
            String::from_utf8_lossy(data).into_owned(),
        ));
        Ok(())
    }

    fn write_bytes_at(&self, path: &Path, offset: u64, data: &[u8]) -> Result<(), OvsError> {
        let mut b = self.read_bytes(path)?;
        let at = offset as usize;
        if at + data.len() > b.len() {
            return Err(OvsError::Io(format!(
                "{}: write past its end",
                path.display()
            )));
        }
        b[at..at + data.len()].copy_from_slice(data);
        self.writes.lock().unwrap().push((
            PathBuf::from(format!("{}@{offset:#x}", path.display())),
            data.to_vec(),
        ));
        self.binaries.lock().unwrap().push((path.to_path_buf(), b));
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> Result<(), OvsError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("rm {}", path.display()));
        self.files.lock().unwrap().retain(|(p, _)| p != path);
        Ok(())
    }

    fn create_dir(&self, path: &Path, mode: u32) -> Result<(), OvsError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("mkdir -m {:o} {}", mode, path.display()));
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        self.files.lock().unwrap().iter().any(|(p, _)| p == path)
    }

    /// The direct children of `path` among the scripted files and links.
    fn list_dir(&self, path: &Path) -> Vec<String> {
        let files = self.files.lock().unwrap();
        let links = self.links.lock().unwrap();
        let mut names: Vec<String> = files
            .iter()
            .map(|(p, _)| p)
            .chain(links.iter().map(|(p, _)| p))
            .filter_map(|p| p.strip_prefix(path).ok())
            .filter_map(|rest| rest.components().next())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    fn read_link(&self, path: &Path) -> Option<String> {
        self.link_name(path)
    }

    fn link_name(&self, path: &Path) -> Option<String> {
        self.links
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(p, _)| p == path)
            .map(|(_, n)| n.clone())
    }

    fn set_group_mode(&self, path: &Path, group: &str, mode: u32) -> Result<(), OvsError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("chgrp {group} {}; chmod {mode:o}", path.display()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roce_commands_use_an_ip_that_marks_addresses() {
        // iproute2 6.1's usage, and 6.19's.
        assert!(!usage_has_addr_proto(
            b"Usage: ip address {add|change|replace} IFADDR dev IFNAME [ LIFETIME ]\n"
        ));
        assert!(usage_has_addr_proto(
            b"          [ proto ADDRPROTO ]\nADDRPROTO := [ NAME | NUMBER ]\n"
        ));

        let (path, nvidia) = (Path::new("ip"), Path::new(NVIDIA_IP));
        // `PATH`'s wins where both can.
        assert_eq!(SystemExec::new().addr_proto_ip(|_| true), path);
        // With neither it is `PATH`'s, and the next command looks again.
        let exec = SystemExec::new();
        assert_eq!(exec.addr_proto_ip(|_| false), path);
        assert_eq!(exec.addr_proto_ip(|ip| ip == nvidia), nvidia);
        // One that was found isn't asked again.
        let exec = SystemExec::new();
        assert_eq!(exec.addr_proto_ip(|_| true), path);
        assert_eq!(exec.addr_proto_ip(|_| panic!("asked again")), path);
        // Errors and tests name it as they do any `ip`.
        assert_eq!(
            Cmd::new(Program::IpAddrProto, ["addr"]).display(),
            "ip addr"
        );
        // Every other command keeps `PATH`'s.
        assert_eq!(
            exec.resolve(&Cmd::new(Program::Ip, ["addr"])).unwrap(),
            path
        );
    }

    #[test]
    fn commands_run_without_the_services_notify_socket() {
        let cmd = Cmd::new(Program::Systemctl, ["enable", "ovn-central"]);
        let command = SystemExec::new().command(&cmd, Path::new("/usr/bin/systemctl"));
        assert!(
            command
                .get_envs()
                .any(|(k, v)| k == "NOTIFY_SOCKET" && v.is_none()),
            "the child inherits NOTIFY_SOCKET"
        );
    }

    #[test]
    fn ovn_clients_log_only_warnings_to_syslog() {
        for (program, sudo) in [
            (Program::OvnNbctl, false),
            (Program::OvnSbctl, false),
            (Program::OvnNbctl, true),
        ] {
            let cmd = Cmd::new(program, ["show"]);
            let exec = if sudo {
                SystemExec::sudo()
            } else {
                SystemExec::new()
            };
            let mut command = exec.command(&cmd, Path::new(program.name()));
            command.args(&cmd.args);
            let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy()).collect();
            // Right after the program (sudo's argument, or argv[0]).
            let want: Vec<&str> = if sudo {
                vec![program.name(), "-vsyslog:warn", "show"]
            } else {
                vec!["-vsyslog:warn", "show"]
            };
            assert_eq!(args, want);
        }
        let cmd = Cmd::new(Program::OvsVsctl, ["show"]);
        let command = SystemExec::new().command(&cmd, Path::new("ovs-vsctl"));
        assert_eq!(command.get_args().count(), 0);
    }
}
