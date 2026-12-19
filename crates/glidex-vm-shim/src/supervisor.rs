//! The shim's main loop (spec/12-reconciliation.md §8.3).
//!
//! Launch: validate `launch.json`, write `instance.json`, start the console
//! proxy, spawn the hypervisor on a fresh PTY (dying with the shim, D8),
//! wait for its API socket, then bind `shim.sock` and tell systemd we are
//! ready. Run: serve `shim.sock`, carry out stops and kills, notice the
//! hypervisor's exit and record why. Release: stop the console and exit.

use crate::launch::{HypervisorKind, LaunchFile, allowed_binaries};
use crate::proto::{self, HelloResult, MAX_LINE, Op, Request, Response};
use crate::proxy::{LogWriter, Proxy};
use crate::state::{ExitCause, ExitInfo, INSTANCE_VERSION, InstanceFile, Phase, StopInfo};
use crate::util::{
    boot_id, cpu_list, cpu_set, now, now_ms, proc_starttime, set_process_affinity,
    set_thread_affinity,
};
use glidex_hv_client::{GuestState, ch::ChClient, qmp::QmpClient};
use nix::pty::{OpenptyResult, openpty};
use nix::sys::signal::{SigHandler, Signal, kill, signal};
use nix::sys::termios::{SetArg, cfmakeraw, tcgetattr, tcsetattr};
use nix::unistd::{Pid, setsid};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Exit status: released normally.
pub const EXIT_OK: i32 = 0;
/// Internal error.
pub const EXIT_INTERNAL: i32 = 1;
/// Unusable `launch.json` or a binary not on the allowlist; nothing ran.
pub const EXIT_BAD_LAUNCH: i32 = 2;

/// The environment hypervisors run with, and nothing else (§8.1).
const HV_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// After QMP `quit` / CH `vmm.shutdown`, how long before SIGKILL.
const QUIT_GRACE: Duration = Duration::from_secs(2);

static TERM: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    TERM.store(true, Ordering::SeqCst);
}

pub struct Args {
    pub dir: PathBuf,
    pub vm: Option<String>,
}

pub fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut dir = None;
    let mut vm = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--dir" => dir = args.next(),
            "--vm" => vm = args.next(),
            "--version" => return Err(format!("glidex-vm-shim {}", env!("CARGO_PKG_VERSION"))),
            other => {
                return Err(format!(
                    "unknown argument {}\nusage: glidex-vm-shim --dir <vm runtime dir> [--vm <id>]",
                    other
                ));
            }
        }
    }
    Ok(Args {
        dir: PathBuf::from(dir.ok_or("--dir is required")?),
        vm,
    })
}

/// Run the shim; returns its exit status.
pub fn run(args: Args) -> i32 {
    unsafe {
        let _ = signal(Signal::SIGTERM, SigHandler::Handler(on_term));
        let _ = signal(Signal::SIGINT, SigHandler::SigIgn);
        let _ = signal(Signal::SIGHUP, SigHandler::SigIgn);
        let _ = signal(Signal::SIGPIPE, SigHandler::SigIgn);
    }
    let launch_path = args.dir.join(crate::LAUNCH_FILE);
    let launch = match LaunchFile::read(&launch_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("glidex-vm-shim: {}", e);
            return EXIT_BAD_LAUNCH;
        }
    };
    let mut sup = match Supervisor::new(args.dir.clone(), launch) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("glidex-vm-shim: {}", e);
            return EXIT_INTERNAL;
        }
    };
    if let Err(e) = sup.launch.validate(args.vm.as_deref(), &allowed_binaries()) {
        eprintln!("glidex-vm-shim: {}", e);
        sup.record_exit(ExitCause::LaunchFailed, None, Some(e.to_string()));
        return EXIT_BAD_LAUNCH;
    }
    // Before anything opens a disk: a held lock means another node's
    // hypervisor (or disk operation) has it (spec/24-storage.md S16).
    for path in sup.launch.volume_locks.clone() {
        let why = match crate::util::try_lock_file(std::path::Path::new(&path)) {
            Ok(Some(f)) => {
                sup.locks.push(f);
                continue;
            }
            Ok(None) => format!("a disk is in use elsewhere: {path} is locked"),
            Err(e) => format!("{path}: {e}"),
        };
        eprintln!("glidex-vm-shim: {}", why);
        sup.record_exit(ExitCause::LaunchFailed, None, Some(why));
        return EXIT_BAD_LAUNCH;
    }
    sup.run()
}

struct StopState {
    deadline: Instant,
    cause: ExitCause,
}

/// Block counters from one poll, and when (unix ms).
type DiskPoll = (Vec<glidex_hv_client::stats::BlockStats>, u64);

struct Supervisor {
    launch: LaunchFile,
    instance_path: PathBuf,
    instance: InstanceFile,
    proxy: Option<Proxy>,
    child: Option<Child>,
    stop: Option<StopState>,
    /// SIGKILL deadline after QMP `quit`.
    kill_at: Option<Instant>,
    /// Who asked for the kill, if anyone did.
    kill_cause: Option<ExitCause>,
    /// Release as soon as the hypervisor is gone (SIGTERM).
    auto_release: bool,
    /// The last block counters and when (unix ms), from the poller.
    disk_poll: Arc<Mutex<Option<DiskPoll>>>,
    /// Tells the poller to stop.
    poll_stop: Arc<AtomicBool>,
    /// Shared disks' locks, held until the shim exits (S16).
    locks: Vec<File>,
    /// A migration's target: how the receive ended, once it has.
    receiving: Option<Receiver<Result<(), String>>>,
    /// Why the hypervisor was stopped, for its exit record.
    exit_message: Option<String>,
}

impl Supervisor {
    fn new(dir: PathBuf, launch: LaunchFile) -> std::io::Result<Self> {
        let pid = std::process::id();
        let instance = InstanceFile {
            version: INSTANCE_VERSION,
            vm_id: launch.vm_id.clone(),
            instance_id: launch.instance_id.clone(),
            boot_id: boot_id()?,
            shim_pid: pid,
            shim_starttime: proc_starttime(pid)?.unwrap_or(0),
            hypervisor_pid: None,
            hypervisor_starttime: None,
            phase: Phase::Launching,
            launched_at: now(),
            stop: None,
            exit: None,
        };
        let s = Self {
            instance_path: dir.join(crate::INSTANCE_FILE),
            launch,
            instance,
            proxy: None,
            child: None,
            stop: None,
            kill_at: None,
            kill_cause: None,
            auto_release: false,
            disk_poll: Arc::new(Mutex::new(None)),
            poll_stop: Arc::new(AtomicBool::new(false)),
            locks: Vec::new(),
            receiving: None,
            exit_message: None,
        };
        s.save();
        Ok(s)
    }

    fn save(&self) {
        if let Err(e) = self.instance.write(&self.instance_path) {
            eprintln!(
                "glidex-vm-shim: cannot write {}: {}",
                self.instance_path.display(),
                e
            );
        }
    }

    fn note(&self, text: String) {
        if let Some(p) = &self.proxy {
            p.note(text);
        }
    }

    fn record_exit(
        &mut self,
        cause: ExitCause,
        status: Option<std::process::ExitStatus>,
        message: Option<String>,
    ) {
        let code = status.and_then(|s| s.code());
        let sig = status.and_then(|s| s.signal());
        let detail = match (code, sig) {
            (_, Some(s)) => format!(" (signal {})", s),
            (Some(c), None) if c != 0 => format!(" (status {})", c),
            _ => String::new(),
        };
        // A failed launch says why on the console too: the hypervisor's own
        // output doesn't when the shim stopped it.
        let why = match (cause, message.as_deref().and_then(|m| m.lines().next())) {
            (ExitCause::LaunchFailed | ExitCause::MigrationFailed, Some(l)) if !l.is_empty() => {
                format!(": {l}")
            }
            _ => String::new(),
        };
        self.note(format!(
            "\r\n--- glidex: instance {} exited: {}{}{} ---\r\n",
            self.instance.instance_id,
            cause.as_str(),
            detail,
            why
        ));
        self.poll_stop.store(true, Ordering::SeqCst);
        let usage = self.exit_usage();
        self.instance.exit = Some(ExitInfo {
            at: now(),
            cause,
            code,
            signal: sig,
            message,
            usage,
        });
        self.instance.phase = Phase::Exited;
        self.save();
    }

    fn run(mut self) -> i32 {
        for path in [&self.launch.api_socket, &self.launch.shim_socket]
            .into_iter()
            .chain(&self.launch.vsock_socket)
        {
            let _ = std::fs::remove_file(path);
        }
        let log = match LogWriter::open(Path::new(&self.launch.log_path), self.launch.log_max_bytes)
        {
            Ok(l) => l,
            Err(e) => {
                self.record_exit(
                    ExitCause::LaunchFailed,
                    None,
                    Some(format!("console log: {}", e)),
                );
                return EXIT_INTERNAL;
            }
        };
        match Proxy::start(Path::new(&self.launch.console_socket), log) {
            Ok(p) => self.proxy = Some(p),
            Err(e) => {
                self.record_exit(
                    ExitCause::LaunchFailed,
                    None,
                    Some(format!("console socket: {}", e)),
                );
                return EXIT_INTERNAL;
            }
        }
        self.note(format!(
            "\r\n--- glidex: instance {} started {} ---\r\n",
            self.instance.instance_id,
            rfc3339(now())
        ));

        // The guest's metadata over vsock: failing it costs only that.
        if let (Some(sock), Some(relay)) = (&self.launch.vsock_socket, &self.launch.vsock_relay)
            && let Err(e) = crate::vsock_relay::spawn(&self.launch.vm_id, sock, relay)
        {
            eprintln!("glidex-vm-shim: the vsock relay: {e}");
        }
        self.launch_hypervisor();

        let listener = match bind_shim_socket(Path::new(&self.launch.shim_socket)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("glidex-vm-shim: shim socket: {}", e);
                if let Some(c) = self.child.as_mut() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                self.release();
                return EXIT_INTERNAL;
            }
        };
        let (req_tx, req_rx) = channel();
        spawn_acceptor(listener, req_tx);
        crate::sd::notify_ready();
        self.serve(req_rx)
    }

    /// Spawn the hypervisor (and QEMU's fallback, once) and wait for its
    /// socket. Ends in `Running`, or `Exited` with `LaunchFailed`.
    fn launch_hypervisor(&mut self) {
        let mut argv = self.launch.argv.clone();
        let mut fallback = self.launch.fallback.clone();
        loop {
            match self.spawn(&argv) {
                Ok(child) => {
                    self.instance.hypervisor_pid = Some(child.id());
                    self.instance.hypervisor_starttime = proc_starttime(child.id()).ok().flatten();
                    self.child = Some(child);
                    self.save();
                    if self.launch.job {
                        // Nothing to wait for: the run ends when it exits.
                        self.instance.phase = Phase::Running;
                        self.save();
                        return;
                    }
                }
                Err(e) => {
                    self.record_exit(
                        ExitCause::LaunchFailed,
                        None,
                        Some(format!("cannot start {}: {}", argv[0], e)),
                    );
                    return;
                }
            }
            let wait = self.launch.ready_timeout_secs.max(1);
            let deadline = Instant::now() + Duration::from_secs(wait);
            // READY=1 waits for the hypervisor; systemd's 60 s must not
            // end the launch before our own deadline does.
            crate::sd::extend_start_timeout(wait + crate::launch::START_MARGIN_SECS);
            loop {
                if TERM.load(Ordering::SeqCst) {
                    self.hard_kill();
                    let status = self.child.as_mut().and_then(|c| c.wait().ok());
                    self.child = None;
                    self.record_exit(ExitCause::Terminated, status, None);
                    self.auto_release = true;
                    return;
                }
                if let Some(status) = self
                    .child
                    .as_mut()
                    .and_then(|c| c.try_wait().ok().flatten())
                {
                    self.child = None;
                    // Let the proxy read what it printed.
                    std::thread::sleep(Duration::from_millis(100));
                    let output = self
                        .proxy
                        .as_ref()
                        .map(|p| p.captured_stderr())
                        .unwrap_or_default();
                    if let Some(fb) = fallback.take() {
                        let lower = output.to_ascii_lowercase();
                        if fb
                            .when_output_matches
                            .iter()
                            .any(|m| lower.contains(&m.to_ascii_lowercase()))
                        {
                            self.note(format!(
                                "\r\n--- glidex: {} exited at launch; retrying with the fallback command line ---\r\n",
                                argv[0]
                            ));
                            argv = fb.argv;
                            break;
                        }
                    }
                    let message = format!(
                        "{} exited with {} before its API socket was ready.\n{}",
                        argv[0],
                        status,
                        output.trim()
                    );
                    self.record_exit(ExitCause::LaunchFailed, Some(status), Some(message));
                    return;
                }
                if self.ready() {
                    if let Err(message) = self.pin_vcpus() {
                        self.hard_kill();
                        let status = self.child.as_mut().and_then(|c| c.wait().ok());
                        self.child = None;
                        self.record_exit(ExitCause::LaunchFailed, status, Some(message));
                        return;
                    }
                    if let Some(r) = self.launch.restore.clone()
                        && let Err(message) = self.restore_vm(&r)
                    {
                        self.hard_kill();
                        let status = self.child.as_mut().and_then(|c| c.wait().ok());
                        self.child = None;
                        self.record_exit(ExitCause::LaunchFailed, status, Some(message));
                        return;
                    }
                    if let Some(url) = self.launch.receive.clone() {
                        self.start_receiving(url);
                        return;
                    }
                    self.instance.phase = Phase::Running;
                    self.save();
                    self.start_disk_poller();
                    return;
                }
                if Instant::now() >= deadline {
                    self.hard_kill();
                    let status = self.child.as_mut().and_then(|c| c.wait().ok());
                    self.child = None;
                    let output = self
                        .proxy
                        .as_ref()
                        .map(|p| p.captured_stderr())
                        .unwrap_or_default();
                    let message = format!(
                        "{} API socket not ready after {} s.\n{}",
                        argv[0],
                        self.launch.ready_timeout_secs,
                        output.trim()
                    );
                    self.record_exit(ExitCause::LaunchFailed, status, Some(message));
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    /// A VM restored from a snapshot (spec/33-agent-sandboxes.md §5): the
    /// VMM, which has no VM, restores it from `r.source` and resumes it.
    /// A `copy` restore takes as long as its memory takes to read, so
    /// systemd's start timeout is first extended by the restore's wait.
    fn restore_vm(&mut self, r: &crate::launch::Restore) -> Result<(), String> {
        self.note(format!(
            "\r\n--- glidex: restoring the VM from {} ({:?}) ---\r\n",
            r.source, r.mode
        ));
        let wait = r.timeout_secs.max(1);
        crate::sd::extend_start_timeout(wait + crate::launch::START_MARGIN_SECS);
        ChClient::new(&self.launch.api_socket)
            .restore(
                std::path::Path::new(&r.source),
                r.mode,
                true,
                Duration::from_secs(wait),
            )
            .map_err(|e| format!("restoring the VM from {}: {e}", r.source))
    }

    /// A migration's target (spec/32-live-migration.md §4): ask the VMM,
    /// which has no VM, to receive one over `url`. Its answer comes when
    /// the migration ends, so it is awaited on a thread; [`Self::serve`]
    /// takes it from there.
    fn start_receiving(&mut self, url: String) {
        self.instance.phase = Phase::Receiving;
        self.save();
        self.note(format!(
            "\r\n--- glidex: receiving a migrating VM over {url} ---\r\n"
        ));
        let (tx, rx) = channel();
        let sock = self.launch.api_socket.clone();
        let spawned = std::thread::Builder::new()
            .name("receive".into())
            .spawn(move || {
                let r = ChClient::new(&sock)
                    .receive_migration(&url)
                    .map_err(|e| e.to_string());
                let _ = tx.send(r);
            });
        match spawned {
            Ok(_) => self.receiving = Some(rx),
            Err(e) => self.receive_failed(format!("cannot wait for the migration: {e}")),
        }
    }

    /// How the receive ended, if it has: the guest runs here, or the VMM
    /// (with no guest) is stopped.
    fn check_receiving(&mut self) {
        let Some(rx) = &self.receiving else { return };
        match rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.receiving = None,
            Ok(Ok(())) => {
                self.receiving = None;
                self.instance.phase = Phase::Running;
                self.save();
                self.note("\r\n--- glidex: the migrated VM runs here ---\r\n".into());
                self.start_disk_poller();
            }
            Ok(Err(e)) => {
                self.receiving = None;
                self.receive_failed(format!("receiving the migration: {e}"));
            }
        }
    }

    fn receive_failed(&mut self, message: String) {
        if self.exit_message.is_none() {
            self.exit_message = Some(message);
        }
        self.kill(ExitCause::MigrationFailed);
    }

    /// QEMU: pin vCPU `i` to `vcpu_pins[i]` (host-topology §7.3). A
    /// dedicated VM never runs with its vCPUs unpinned, so any failure
    /// fails the launch.
    fn pin_vcpus(&self) -> Result<(), String> {
        let pins = &self.launch.vcpu_pins;
        if pins.is_empty() {
            return Ok(());
        }
        let cpus = QmpClient::new(&self.launch.api_socket)
            .query_cpus_fast()
            .map_err(|e| format!("pinning vCPUs: {}", e))?;
        if cpus.len() != pins.len() {
            return Err(format!(
                "pinning vCPUs: QEMU has {} vCPUs, launch.json pins {}",
                cpus.len(),
                pins.len()
            ));
        }
        for (index, thread) in cpus {
            let cpu = *pins
                .get(index as usize)
                .ok_or_else(|| format!("pinning vCPUs: no pin for vCPU {} (cpu-index)", index))?;
            set_thread_affinity(thread, &cpu_set(&[cpu]))
                .map_err(|e| format!("pinning vCPU {} to CPU {}: {}", index, cpu, e))?;
        }
        self.note(format!(
            "\r\n--- glidex: pinned {} vCPUs to CPUs {} ---\r\n",
            pins.len(),
            cpu_list(pins)
        ));
        Ok(())
    }

    /// Poll the hypervisor's block counters every `meter_poll_secs` on a
    /// thread of its own, so a slow answer never holds up supervision.
    fn start_disk_poller(&self) {
        let secs = self.launch.meter_poll_secs;
        if secs == 0 {
            return;
        }
        let (sock, kind) = (self.launch.api_socket.clone(), self.launch.hypervisor);
        let (out, stop) = (self.disk_poll.clone(), self.poll_stop.clone());
        let _ = std::thread::Builder::new()
            .name("disk-poll".into())
            .spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let stats = match kind {
                        HypervisorKind::CloudHypervisor => ChClient::new(&sock).block_stats(),
                        HypervisorKind::Qemu => QmpClient::new(&sock).block_stats(),
                    };
                    if let Ok(s) = stats {
                        *out.lock().unwrap_or_else(|e| e.into_inner()) = Some((s, now_ms()));
                    }
                    for _ in 0..secs * 10 {
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            });
    }

    /// The exit snapshot (D12): this unit's cgroup counters, read after
    /// the hypervisor was reaped (the cgroup still holds what it used),
    /// and the last block counters. Only under the systemd runner: a
    /// detached shim's cgroup is not the VM's own.
    fn exit_usage(&self) -> Option<crate::state::ExitUsage> {
        let mut u = crate::state::ExitUsage::default();
        let unit = format!("glidex-vm@{}.service", self.launch.vm_id);
        let cgroup = std::fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|t| {
                t.lines()
                    .find_map(|l| l.strip_prefix("0::").map(|p| p.trim().to_string()))
            })
            .filter(|p| p.ends_with(&unit))
            .map(|p| Path::new("/sys/fs/cgroup").join(p.trim_start_matches('/')));
        if let Some(cg) = cgroup {
            u.cpu_usage_usec = std::fs::read_to_string(cg.join("cpu.stat"))
                .ok()
                .and_then(|t| {
                    t.lines()
                        .find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse().ok())
                });
            u.memory_peak_bytes = std::fs::read_to_string(cg.join("memory.peak"))
                .ok()
                .and_then(|t| t.trim().parse().ok());
        }
        if let Some((disks, at)) = self
            .disk_poll
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            u.disks = disks;
            u.disks_at = Some(at);
        }
        (u != crate::state::ExitUsage::default()).then_some(u)
    }

    /// Whether the hypervisor's own socket answers.
    fn ready(&self) -> bool {
        if !Path::new(&self.launch.api_socket).exists() {
            return false;
        }
        match self.launch.hypervisor {
            HypervisorKind::CloudHypervisor => {
                ChClient::new(&self.launch.api_socket).ping().is_ok()
            }
            HypervisorKind::Qemu => QmpClient::new(&self.launch.api_socket).ping().is_ok(),
        }
    }

    /// Spawn `argv` on a fresh raw PTY (stdin/stdout) with stderr on a pipe,
    /// both handed to the console proxy.
    fn spawn(&self, argv: &[String]) -> std::io::Result<Child> {
        apply_cpu_weight(self.launch.cpu_weight);
        let OpenptyResult { master, slave } = openpty(None, None).map_err(std::io::Error::from)?;
        // openpty's fds are inheritable: a hypervisor holding the master
        // itself would never see the hangup when the shim dies.
        for fd in [master.as_fd(), slave.as_fd()] {
            nix::fcntl::fcntl(
                fd,
                nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
            )
            .map_err(std::io::Error::from)?;
        }
        let mut termios = tcgetattr(&slave).map_err(std::io::Error::from)?;
        cfmakeraw(&mut termios);
        tcsetattr(&slave, SetArg::TCSANOW, &termios).map_err(std::io::Error::from)?;
        let (err_r, err_w) =
            nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).map_err(std::io::Error::from)?;

        let parent = std::process::id() as libc::pid_t;
        // Built here: pre_exec runs after fork and must not allocate.
        let affinity =
            (!self.launch.cpu_affinity.is_empty()).then(|| cpu_set(&self.launch.cpu_affinity));
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env_clear()
            .env("LC_ALL", "C")
            .env("PATH", HV_PATH)
            .stdin(Stdio::from(File::from(slave.try_clone()?)))
            .stdout(Stdio::from(File::from(slave)))
            .stderr(Stdio::from(File::from(err_w)));
        unsafe {
            cmd.pre_exec(move || {
                // D8: the hypervisor never outlives its shim, two ways.
                // The PTY becomes its controlling terminal, so when the shim
                // dies and the master closes, the kernel hangs the terminal
                // up and sends the hypervisor SIGHUP (raw mode: no other
                // terminal signals). That survives exec of a binary with
                // file capabilities (cloud-hypervisor's cap_net_admin),
                // which clears PR_SET_PDEATHSIG; the death signal still
                // covers everything else.
                // Ignored signals stay ignored across exec: undo the
                // shim's own SIG_IGNs, or the hangup would be lost.
                for sig in [libc::SIGHUP, libc::SIGINT, libc::SIGPIPE] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                setsid().ok();
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The shim may have died between fork and prctl.
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                // Placement (host-topology §7): the hypervisor and every
                // thread it starts inherit this; the shim stays unbound.
                // Failing here fails the spawn: never start a VM unbound.
                if let Some(set) = &affinity {
                    set_thread_affinity(0, set)?;
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        // `cmd` holds copies of the slave and the pipe's write end; drop
        // them so EOF arrives once the hypervisor exits.
        drop(cmd);
        if let Some(p) = &self.proxy {
            p.attach(File::from(master), File::from(err_r));
        }
        Ok(child)
    }

    fn hard_kill(&mut self) {
        if let Some(c) = self.child.as_mut() {
            let _ = c.kill();
        }
    }

    fn serve(mut self, requests: Receiver<(Request, Sender<Response>)>) -> i32 {
        if self.instance.phase == Phase::Exited && self.auto_release {
            self.release();
            return EXIT_OK;
        }
        loop {
            // Requests first, so a `stop` racing an exit is still answered.
            while let Ok((req, reply)) = requests.try_recv() {
                let (resp, release) = self.handle(req);
                let _ = reply.send(resp);
                if release {
                    // Let the connection thread send the reply first.
                    std::thread::sleep(Duration::from_millis(50));
                    self.release();
                    return EXIT_OK;
                }
            }

            self.check_receiving();

            if TERM.swap(false, Ordering::SeqCst) {
                if self.instance.phase == Phase::Exited {
                    self.release();
                    return EXIT_OK;
                }
                self.auto_release = true;
                self.begin_stop(self.launch.host_shutdown_grace_secs, ExitCause::Terminated);
            }

            if let Some(status) = self
                .child
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten())
            {
                self.child = None;
                let cause = match (self.kill_cause, &self.stop) {
                    (Some(c), _) => c,
                    (None, Some(s)) => s.cause,
                    // A target's VMM gone before the guest ran here.
                    (None, None) if self.instance.phase == Phase::Receiving => {
                        ExitCause::MigrationFailed
                    }
                    (None, None) if status.code() == Some(0) => ExitCause::CleanExit,
                    (None, None) => ExitCause::Crashed,
                };
                self.receiving = None;
                // Let the proxy drain the guest's last words first.
                std::thread::sleep(Duration::from_millis(50));
                let message = self.exit_message.take();
                self.record_exit(cause, Some(status), message);
                if self.auto_release {
                    self.release();
                    return EXIT_OK;
                }
            }

            if self.child.is_some() {
                let now = Instant::now();
                if self.stop.as_ref().is_some_and(|s| now >= s.deadline) && self.kill_at.is_none() {
                    let cause = self.stop.as_ref().map(|s| s.cause);
                    self.kill(cause.unwrap_or(ExitCause::Requested));
                }
                if self.kill_at.is_some_and(|t| now >= t) {
                    self.hard_kill();
                }
            }

            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Returns the response and whether to release afterwards.
    fn handle(&mut self, req: Request) -> (Response, bool) {
        let id = req.id;
        match req.op {
            Op::Hello { .. } => (
                Response::err(id, proto::E_PROTOCOL, "hello was already sent"),
                false,
            ),
            Op::Status => (
                Response::ok(id, serde_json::to_value(&self.instance).unwrap_or_default()),
                false,
            ),
            Op::Stop { grace_secs } => {
                self.begin_stop(grace_secs, ExitCause::Requested);
                (Response::ok(id, serde_json::Value::Null), false)
            }
            Op::Kill => {
                if self.child.is_some() {
                    self.kill(ExitCause::Requested);
                }
                (Response::ok(id, serde_json::Value::Null), false)
            }
            Op::SetAffinity { cpus } => (self.set_affinity(id, cpus), false),
            Op::Release => {
                if self.instance.phase == Phase::Exited {
                    (Response::ok(id, serde_json::Value::Null), true)
                } else {
                    (
                        Response::err(
                            id,
                            proto::E_NOT_EXITED,
                            "the hypervisor is still running; stop it first",
                        ),
                        false,
                    )
                }
            }
        }
    }

    /// Rebind the running hypervisor's threads (`set_affinity`).
    fn set_affinity(&mut self, id: u64, cpus: Vec<u32>) -> Response {
        if !self.launch.vcpu_pins.is_empty() {
            return Response::err(
                id,
                proto::E_INVALID,
                "this VM's vCPUs are pinned; it is not rebound",
            );
        }
        if cpus.is_empty() {
            return Response::err(id, proto::E_INVALID, "cpus is empty");
        }
        if let Some(c) = cpus.iter().find(|&&c| c >= crate::util::CPU_SETSIZE) {
            return Response::err(id, proto::E_INVALID, format!("CPU {} is out of range", c));
        }
        let Some(pid) = self.child.as_ref().map(|c| c.id()) else {
            return Response::err(id, proto::E_NOT_RUNNING, "no hypervisor is running");
        };
        // Kept for the record; the shim never relaunches once running.
        self.launch.cpu_affinity = cpus.clone();
        match set_process_affinity(pid, &cpus) {
            Ok(n) => {
                self.note(format!(
                    "\r\n--- glidex: hypervisor rebound to CPUs {} ---\r\n",
                    cpu_list(&cpus)
                ));
                Response::ok(id, serde_json::json!({ "threads": n }))
            }
            Err(e) => Response::err(
                id,
                proto::E_INTERNAL,
                format!("binding to CPUs {}: {}", cpu_list(&cpus), e),
            ),
        }
    }

    /// Resume if paused, press the power button, kill at the deadline.
    /// Idempotent; a later call can only shorten the deadline.
    fn begin_stop(&mut self, grace_secs: u64, cause: ExitCause) {
        if self.child.is_none() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(grace_secs);
        let first = self.stop.is_none();
        match &mut self.stop {
            Some(s) => s.deadline = s.deadline.min(deadline),
            None => self.stop = Some(StopState { deadline, cause }),
        }
        // A target still receiving has no guest to ask: stop it now.
        if self.instance.phase == Phase::Receiving {
            self.kill(cause);
            return;
        }
        let wall_deadline = now() + grace_secs;
        let info = match &self.instance.stop {
            Some(s) if s.deadline <= wall_deadline => s.clone(),
            _ => StopInfo {
                requested_at: now(),
                grace_secs,
                deadline: wall_deadline,
            },
        };
        self.instance.stop = Some(info);
        self.save();
        if grace_secs == 0 {
            self.kill(cause);
            return;
        }
        if first && self.press_power_button().is_err() {
            // No ACPI to talk to: stop it hard.
            self.kill(cause);
        }
    }

    fn press_power_button(&self) -> Result<(), glidex_hv_client::HvError> {
        let sock = &self.launch.api_socket;
        match self.launch.hypervisor {
            HypervisorKind::CloudHypervisor => {
                let c = ChClient::new(sock);
                if c.observe()
                    .map(|o| o.guest == GuestState::Paused)
                    .unwrap_or(false)
                {
                    c.resume()?;
                }
                c.power_button()
            }
            HypervisorKind::Qemu => {
                let c = QmpClient::new(sock);
                if c.observe()
                    .map(|o| o.guest == GuestState::Paused)
                    .unwrap_or(false)
                {
                    c.cont()?;
                }
                c.system_powerdown()
            }
        }
    }

    /// Stop the hypervisor now, without the guest's cooperation, but let
    /// it close its disks: QEMU `quit`, CH `vmm.shutdown`; SIGKILL if it is
    /// still there after a moment (a bare SIGKILL can leave a qcow2 disk
    /// CH refuses to reopen).
    fn kill(&mut self, cause: ExitCause) {
        if self.kill_cause.is_none() {
            self.kill_cause = Some(cause);
        }
        if self.kill_at.is_some() {
            return;
        }
        // A VMM receiving a migration answers nothing until it ends, and
        // has no disks open to close: SIGKILL.
        if self.instance.phase == Phase::Receiving {
            self.hard_kill();
            self.kill_at = Some(Instant::now() + QUIT_GRACE);
            return;
        }
        let sock = self.launch.api_socket.clone();
        let _ = match self.launch.hypervisor {
            HypervisorKind::Qemu => QmpClient::new(&sock).quit(),
            HypervisorKind::CloudHypervisor => ChClient::new(&sock).shutdown_vmm(),
        };
        self.kill_at = Some(Instant::now() + QUIT_GRACE);
    }

    /// Stop the console (draining it into the log), remove the sockets.
    /// `instance.json` and the logs stay for the control plane.
    fn release(&mut self) {
        if let Some(c) = self.child.as_mut() {
            // Never leave a hypervisor without its shim.
            let _ = kill(Pid::from_raw(c.id() as i32), Signal::SIGKILL);
            let _ = c.wait();
        }
        if let Some(p) = self.proxy.take() {
            p.stop();
        }
        for path in [
            &self.launch.console_socket,
            &self.launch.api_socket,
            &self.launch.shim_socket,
        ]
        .into_iter()
        .chain(&self.launch.vsock_socket)
        {
            let _ = std::fs::remove_file(path);
        }
        if let (Some(sock), Some(relay)) = (&self.launch.vsock_socket, &self.launch.vsock_relay) {
            let _ = std::fs::remove_file(crate::vsock_relay::port_socket(sock, relay.port));
        }
    }
}

/// Apply cgroup v2 `cpu.weight` (1..=10000) to this process's cgroup if supported.
pub(crate) fn apply_cpu_weight_to_cgroup(
    cgroup_content: &str,
    cgroup_root: &Path,
    weight: u32,
) -> bool {
    if !(1..=10000).contains(&weight) {
        return false;
    }
    if let Some(path) = cgroup_content
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(|p| cgroup_root.join(p.trim_start_matches('/')))
    {
        let weight_file = path.join("cpu.weight");
        if weight_file.exists() {
            return std::fs::write(&weight_file, weight.to_string()).is_ok();
        }
    }
    false
}

fn apply_cpu_weight(weight: u32) {
    if let Ok(cgroup) = std::fs::read_to_string("/proc/self/cgroup") {
        apply_cpu_weight_to_cgroup(&cgroup, Path::new("/sys/fs/cgroup"), weight);
    }
}

fn bind_shim_socket(path: &Path) -> std::io::Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

/// Accept connections on a thread; each connection gets its own thread
/// that answers `hello` itself and forwards everything else to the main
/// loop.
fn spawn_acceptor(listener: UnixListener, tx: Sender<(Request, Sender<Response>)>) {
    let me = nix::unistd::getuid();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // §8.5: only our own user (the socket is 0600 anyway).
            let peer_ok =
                nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::PeerCredentials)
                    .map(|c| c.uid() == me.as_raw() || c.uid() == 0)
                    .unwrap_or(false);
            if !peer_ok {
                continue;
            }
            let tx = tx.clone();
            std::thread::spawn(move || connection(stream, tx));
        }
    });
}

fn connection(stream: UnixStream, tx: Sender<(Request, Sender<Response>)>) {
    stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream).take(u64::MAX);
    let mut greeted = false;
    loop {
        let mut line = String::new();
        reader.set_limit(MAX_LINE as u64 + 1);
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line.len() > MAX_LINE {
            let _ = send(
                &mut writer,
                &Response::err(0, proto::E_PROTOCOL, "line too long"),
            );
            return;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = send(
                    &mut writer,
                    &Response::err(0, proto::E_PROTOCOL, e.to_string()),
                );
                return;
            }
        };
        let resp = match (&req.op, greeted) {
            (Op::Hello { protocol }, false) => {
                if *protocol < proto::MIN_PROTOCOL_VERSION {
                    Response::err(
                        req.id,
                        proto::E_PROTOCOL,
                        format!("protocol {} is too old", protocol),
                    )
                } else {
                    greeted = true;
                    let r = HelloResult {
                        protocol: (*protocol).min(proto::PROTOCOL_VERSION),
                        shim_version: env!("CARGO_PKG_VERSION").to_string(),
                    };
                    Response::ok(req.id, serde_json::to_value(r).unwrap_or_default())
                }
            }
            (_, false) => Response::err(req.id, proto::E_PROTOCOL, "send hello first"),
            (_, true) => {
                let (rtx, rrx) = channel();
                if tx.send((req.clone(), rtx)).is_err() {
                    return;
                }
                match rrx.recv_timeout(Duration::from_secs(30)) {
                    Ok(r) => r,
                    Err(_) => Response::err(req.id, proto::E_INTERNAL, "no answer from the shim"),
                }
            }
        };
        if send(&mut writer, &resp).is_err() {
            return;
        }
    }
}

fn send(w: &mut UnixStream, r: &Response) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(r).map_err(std::io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line)
}

/// `2026-10-03T12:34:56Z` from unix seconds (UTC), without a date crate.
fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_791_000_000), "2026-10-03T04:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn args() {
        let a = parse_args(
            ["--vm", "x", "--dir", "/run/x"]
                .map(String::from)
                .into_iter(),
        )
        .unwrap();
        assert_eq!(
            (a.dir, a.vm.as_deref()),
            (PathBuf::from("/run/x"), Some("x"))
        );
        assert!(parse_args(std::iter::empty()).is_err());
        assert!(parse_args(["--bogus".to_string()].into_iter()).is_err());
    }

    #[test]
    fn cgroup_cpu_weight_applied_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let cgroup_dir = dir.path().join("system.slice/glidex-vm@test.service");
        std::fs::create_dir_all(&cgroup_dir).unwrap();
        let weight_file = cgroup_dir.join("cpu.weight");
        std::fs::write(&weight_file, "100").unwrap();

        let cgroup_entry = "0::/system.slice/glidex-vm@test.service\n";

        // Valid weight
        assert!(apply_cpu_weight_to_cgroup(cgroup_entry, dir.path(), 500));
        assert_eq!(std::fs::read_to_string(&weight_file).unwrap(), "500");

        // Out-of-bounds weight (0 or > 10000) is ignored
        assert!(!apply_cpu_weight_to_cgroup(cgroup_entry, dir.path(), 0));
        assert_eq!(std::fs::read_to_string(&weight_file).unwrap(), "500");
        assert!(!apply_cpu_weight_to_cgroup(cgroup_entry, dir.path(), 10001));
        assert_eq!(std::fs::read_to_string(&weight_file).unwrap(), "500");

        // Missing weight file does not error
        std::fs::remove_file(&weight_file).unwrap();
        assert!(!apply_cpu_weight_to_cgroup(cgroup_entry, dir.path(), 200));
    }
}
