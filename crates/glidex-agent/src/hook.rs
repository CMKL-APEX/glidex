//! The post-fork hook (spec/33-agent-sandboxes.md D27): what a fork's guest
//! does to stop being its parent before its NICs come up.
//!
//! Files are written under a root (`/` in a guest, a directory in tests);
//! links, keys and services are changed through the guest's own tools
//! (`ip`, `ssh-keygen`, `systemctl`, `netplan`), as an administrator
//! would. A step that can't be done is logged and the rest go on, except
//! the NICs: a NIC left with its parent's MAC or address would send as the
//! parent, so then the hook fails and isn't reported, and the fork's NICs
//! stay held.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What the host sent for the hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fork {
    pub vm_id: String,
    pub hostname: String,
    /// Each NIC: its MAC as the guest has it (the parent's), and its own.
    pub nics: Vec<(String, String)>,
    /// 64 bytes from the host's RNG.
    pub random: Vec<u8>,
    /// The host's time, nanoseconds since the epoch.
    pub time_ns: u64,
}

impl Fork {
    /// The `fork` object of an answer, with the answer's VM and hostname.
    pub fn parse(v: &serde_json::Value) -> Result<Fork, String> {
        let f = &v["fork"];
        let s = |x: &serde_json::Value, k: &str| {
            x[k].as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("the fork's answer has no {k}"))
        };
        let random = hex(&s(f, "random")?).ok_or("the fork's random bytes aren't hex")?;
        if random.len() < 32 {
            return Err("too few random bytes for the fork".into());
        }
        let mut nics = Vec::new();
        for n in f["nics"].as_array().into_iter().flatten() {
            let (was, mac) = (s(n, "was")?, s(n, "mac")?);
            if !is_mac(&was) || !is_mac(&mac) {
                return Err(format!("a NIC's MACs aren't MACs: {was}, {mac}"));
            }
            nics.push((was.to_ascii_lowercase(), mac.to_ascii_lowercase()));
        }
        let hostname = s(v, "hostname")?;
        if hostname.is_empty()
            || hostname.len() > 63
            || !hostname
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(format!("{hostname:?} isn't a hostname"));
        }
        Ok(Fork {
            vm_id: s(v, "vm_id")?,
            hostname,
            nics,
            random,
            time_ns: f["time_ns"]
                .as_u64()
                .ok_or("the fork's answer has no time_ns")?,
        })
    }
}

fn hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn is_mac(m: &str) -> bool {
    let parts: Vec<&str> = m.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Where the guest's files are: `/`, or a directory in tests.
pub struct Guest {
    pub root: PathBuf,
    /// Run the guest's tools, and change its clock and hostname: off in
    /// tests.
    pub system: bool,
}

impl Guest {
    fn at(&self, p: &str) -> PathBuf {
        self.root.join(p.trim_start_matches('/'))
    }

    /// Run the hook's steps, in D27's order. `Err` when a NIC couldn't be
    /// made the fork's: then it isn't reported.
    pub fn run(&self, f: &Fork) -> Result<(), String> {
        // The freeze's thaw comes first here, with the freeze (SB2 task 4).
        self.step("mixing the host's random bytes into the RNG", || {
            write_existing(&self.at("/dev/urandom"), &f.random)
        });
        self.nics(f)?;
        self.step("a new machine-id", || self.machine_id());
        self.step("new SSH host keys", || self.host_keys());
        self.step(&format!("hostname {}", f.hostname), || {
            self.hostname(&f.hostname)
        });
        if self.system {
            self.step("the host's time", || set_clock(f.time_ns));
        }
        self.step("dropping leases and neighbours", || self.leases());
        self.step("/run/glidex/generation", || self.generation(&f.vm_id));
        Ok(())
    }

    fn step(&self, what: &str, f: impl FnOnce() -> Result<(), String>) {
        match f() {
            Ok(()) => eprintln!("glidex-agent: fork: {what}"),
            Err(e) => eprintln!("glidex-agent: fork: {what}: {e}"),
        }
    }

    /// Each NIC that has its parent's MAC gets its own, without its
    /// parent's addresses; netplan's matches follow (glidex's seed
    /// matches NICs by MAC).
    fn nics(&self, f: &Fork) -> Result<(), String> {
        let links = self.links();
        for (was, mac) in &f.nics {
            let Some(dev) = links.iter().find(|(_, a)| a == was).map(|(d, _)| d) else {
                if links.iter().any(|(_, a)| a == mac) {
                    continue;
                }
                eprintln!("glidex-agent: fork: no NIC has MAC {was}; left alone");
                continue;
            };
            if self.system {
                for args in [
                    &["link", "set", "dev", dev, "down"][..],
                    &["addr", "flush", "dev", dev],
                    &["link", "set", "dev", dev, "address", mac],
                    &["link", "set", "dev", dev, "up"],
                ] {
                    run("ip", args).map_err(|e| format!("NIC {dev}: {e}"))?;
                }
            }
            eprintln!("glidex-agent: fork: NIC {dev} is now {mac}, was {was}");
        }
        self.step("netplan's MACs", || self.netplan(&f.nics));
        Ok(())
    }

    /// The guest's links and their MACs.
    fn links(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let Ok(dir) = std::fs::read_dir(self.at("/sys/class/net")) else {
            return out;
        };
        for e in dir.flatten() {
            if let Ok(a) = std::fs::read_to_string(e.path().join("address")) {
                out.push((
                    e.file_name().to_string_lossy().into_owned(),
                    a.trim().to_ascii_lowercase(),
                ));
            }
        }
        out.sort();
        out
    }

    fn netplan(&self, nics: &[(String, String)]) -> Result<(), String> {
        let Ok(dir) = std::fs::read_dir(self.at("/etc/netplan")) else {
            return Ok(());
        };
        for e in dir.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "yaml") {
                continue;
            }
            let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let new = replace_macs(&text, nics);
            if new != text {
                // In place: the file keeps its mode (netplan wants 0600).
                std::fs::write(&p, new).map_err(|e| format!("{}: {e}", p.display()))?;
            }
        }
        Ok(())
    }

    fn machine_id(&self) -> Result<(), String> {
        let mut b = [0u8; 16];
        getrandom(&mut b)?;
        let id: String = b.iter().map(|x| format!("{x:02x}")).collect();
        let p = self.at("/etc/machine-id");
        std::fs::write(&p, format!("{id}\n")).map_err(|e| format!("{}: {e}", p.display()))?;
        // D-Bus's copy, where it is one and not a link to it.
        let d = self.at("/var/lib/dbus/machine-id");
        if std::fs::symlink_metadata(&d).is_ok_and(|m| m.is_file()) {
            std::fs::write(&d, format!("{id}\n")).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        Ok(())
    }

    fn host_keys(&self) -> Result<(), String> {
        let dir = self.at("/etc/ssh");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Ok(());
        };
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with("ssh_host_") {
                std::fs::remove_file(e.path())
                    .map_err(|x| format!("{}: {x}", e.path().display()))?;
            }
        }
        if self.system {
            run("ssh-keygen", &["-A"])?;
            // Ubuntu's is ssh.service, others' sshd.service.
            let _ = run("systemctl", &["try-restart", "ssh.service", "sshd.service"]);
        }
        Ok(())
    }

    fn hostname(&self, name: &str) -> Result<(), String> {
        let p = self.at("/etc/hostname");
        let old = std::fs::read_to_string(&p).unwrap_or_default();
        std::fs::write(&p, format!("{name}\n")).map_err(|e| format!("{}: {e}", p.display()))?;
        // `127.0.1.1 <hostname>`, where the image has it, so the guest
        // still resolves its own name.
        let hosts = self.at("/etc/hosts");
        if let Ok(text) = std::fs::read_to_string(&hosts) {
            let new = rename_host(&text, old.trim(), name);
            if new != text {
                std::fs::write(&hosts, new).map_err(|e| format!("{}: {e}", hosts.display()))?;
            }
        }
        if self.system {
            // SAFETY: a pointer and length of a live byte string.
            let r = unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) };
            if r != 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
        }
        Ok(())
    }

    /// The parent's DHCP leases and neighbour entries: the fork asks for
    /// its own.
    fn leases(&self) -> Result<(), String> {
        for dir in [
            "/run/systemd/netif/leases",
            "/var/lib/dhcp",
            "/var/lib/NetworkManager",
        ] {
            let Ok(entries) = std::fs::read_dir(self.at(dir)) else {
                continue;
            };
            for e in entries.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if dir.ends_with("leases") || n.ends_with(".leases") || n.ends_with(".lease") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        if self.system {
            run("ip", &["neigh", "flush", "all"])?;
        }
        Ok(())
    }

    /// The VM this is now, for programs that rotate their own secrets
    /// (§8): they watch this file.
    pub fn generation(&self, vm_id: &str) -> Result<(), String> {
        let p = self.at("/run/glidex/generation");
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        let tmp = p.with_extension("new");
        std::fs::write(&tmp, format!("{vm_id}\n"))
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &p).map_err(|e| format!("{}: {e}", p.display()))
    }

    /// Once the fork's NICs are up: its network asks for its own
    /// addresses now rather than at DHCP's next retry.
    pub fn network_up(&self) {
        if !self.system {
            return;
        }
        let r = if self.at("/etc/netplan").is_dir() {
            run("netplan", &["apply"])
        } else {
            run("networkctl", &["reload"])
        };
        if let Err(e) = r {
            eprintln!("glidex-agent: fork: reconfiguring the network: {e}");
        }
    }
}

/// `text` with each parent MAC replaced by the fork's, in any case.
fn replace_macs(text: &str, nics: &[(String, String)]) -> String {
    let mut out = text.to_string();
    for (was, mac) in nics {
        let lower = out.to_ascii_lowercase();
        let mut s = String::with_capacity(out.len());
        let mut last = 0;
        for (i, _) in lower.match_indices(was.as_str()) {
            s.push_str(&out[last..i]);
            s.push_str(mac);
            last = i + was.len();
        }
        s.push_str(&out[last..]);
        out = s;
    }
    out
}

/// `/etc/hosts` with `old` renamed `new` on its `127.0.1.1` line.
fn rename_host(text: &str, old: &str, new: &str) -> String {
    if old.is_empty() {
        return text.to_string();
    }
    let mut out: String = text
        .lines()
        .map(|l| {
            let mut f = l.split_whitespace();
            if f.next() == Some("127.0.1.1") && l.split_whitespace().any(|w| w == old) {
                let names: Vec<&str> = l
                    .split_whitespace()
                    .skip(1)
                    .map(|w| if w == old { new } else { w })
                    .collect();
                format!("127.0.1.1 {}", names.join(" "))
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn write_existing(p: &Path, b: &[u8]) -> Result<(), String> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(p)
        .and_then(|mut f| f.write_all(b))
        .map_err(|e| format!("{}: {e}", p.display()))
}

fn getrandom(b: &mut [u8]) -> Result<(), String> {
    // SAFETY: getrandom(2) writes at most `b.len()` bytes into `b`.
    let n = unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), 0) };
    if n != b.len() as isize {
        return Err(format!("getrandom: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

fn set_clock(ns: u64) -> Result<(), String> {
    let ts = libc::timespec {
        tv_sec: (ns / 1_000_000_000) as _,
        tv_nsec: (ns % 1_000_000_000) as _,
    };
    // SAFETY: a whole timespec, read during the call.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

fn run(cmd: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("{cmd}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{cmd} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn answer() -> serde_json::Value {
        json!({ "vm_id": "f1", "hostname": "box-fork-1", "action": "fork", "fork": {
            "nics": [{ "was": "02:AA:00:00:00:01", "mac": "02:bb:00:00:00:01" }],
            "random": "ab".repeat(64), "time_ns": 1_800_000_000_000_000_000u64 } })
    }

    #[test]
    fn a_forks_answer_is_checked() {
        let f = Fork::parse(&answer()).unwrap();
        assert_eq!(f.vm_id, "f1");
        assert_eq!(
            f.nics,
            vec![("02:aa:00:00:00:01".into(), "02:bb:00:00:00:01".into())]
        );
        assert_eq!(f.random, vec![0xab; 64]);
        for (k, bad) in [
            ("hostname", json!("a b")),
            ("hostname", json!("")),
            ("vm_id", json!(null)),
        ] {
            let mut a = answer();
            a[k] = bad;
            assert!(Fork::parse(&a).is_err(), "{k}");
        }
        let mut a = answer();
        a["fork"]["random"] = json!("zz");
        assert!(Fork::parse(&a).is_err());
        a = answer();
        a["fork"]["nics"][0]["mac"] = json!("02:bb");
        assert!(Fork::parse(&a).is_err());
    }

    #[test]
    fn netplan_and_hosts_follow_the_fork() {
        let nics = [(
            "02:aa:00:00:00:01".to_string(),
            "02:bb:00:00:00:01".to_string(),
        )];
        assert_eq!(
            replace_macs("  match:\n    macaddress: '02:AA:00:00:00:01'\n", &nics),
            "  match:\n    macaddress: '02:bb:00:00:00:01'\n"
        );
        assert_eq!(
            rename_host(
                "127.0.0.1 localhost\n127.0.1.1 box box.lan\n",
                "box",
                "box-fork-1"
            ),
            "127.0.0.1 localhost\n127.0.1.1 box-fork-1 box.lan\n"
        );
        assert_eq!(
            rename_host("127.0.0.1 localhost\n", "box", "f"),
            "127.0.0.1 localhost\n"
        );
    }

    /// The hook's files in a guest's tree: its machine-id, host keys,
    /// hostname, netplan, leases and generation are the fork's.
    #[test]
    fn the_hook_rewrites_the_guests_files() {
        let root = std::env::temp_dir().join(format!("glidex-agent-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let g = Guest {
            root: root.clone(),
            system: false,
        };
        let w = |p: &str, t: &str| {
            let p = g.at(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        };
        w("/dev/urandom", "");
        w("/sys/class/net/enp0s4/address", "02:aa:00:00:00:01\n");
        w(
            "/etc/netplan/50-cloud-init.yaml",
            "macaddress: '02:aa:00:00:00:01'\n",
        );
        w("/etc/machine-id", "0123456789abcdef0123456789abcdef\n");
        w("/etc/ssh/ssh_host_ed25519_key", "parent's");
        w("/etc/ssh/sshd_config", "keep");
        w("/etc/hostname", "box\n");
        w("/etc/hosts", "127.0.1.1 box\n");
        w("/run/systemd/netif/leases/2", "parent's lease");
        g.run(&Fork::parse(&answer()).unwrap()).unwrap();
        let r = |p: &str| std::fs::read_to_string(g.at(p)).unwrap_or_default();
        assert_eq!(std::fs::read(g.at("/dev/urandom")).unwrap(), vec![0xab; 64]);
        assert_eq!(
            r("/etc/netplan/50-cloud-init.yaml"),
            "macaddress: '02:bb:00:00:00:01'\n"
        );
        let id = r("/etc/machine-id");
        assert_eq!(id.trim().len(), 32);
        assert_ne!(id, "0123456789abcdef0123456789abcdef\n");
        assert!(!g.at("/etc/ssh/ssh_host_ed25519_key").exists());
        assert_eq!(r("/etc/ssh/sshd_config"), "keep");
        assert_eq!(r("/etc/hostname"), "box-fork-1\n");
        assert_eq!(r("/etc/hosts"), "127.0.1.1 box-fork-1\n");
        assert!(!g.at("/run/systemd/netif/leases/2").exists());
        assert_eq!(r("/run/glidex/generation"), "f1\n");
        let _ = std::fs::remove_dir_all(&root);
    }
}
