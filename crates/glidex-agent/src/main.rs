//! `glidex-agent`: glidex's guest agent (spec/33-agent-sandboxes.md D26).
//!
//! It keeps one request open to `glidex-metad` on the host (CID 2, vsock
//! port 8775): `GET /v1/agent/wait`, which metad answers when there is
//! something for this VM, or after a while with nothing. Each answer names
//! the VM the request came from, as metad knows it by the vsock device.
//! The agent only asks: it never listens, and the host never connects to
//! it (spec/29-workload-identity.md's *Out*).
//!
//! An answer that says `fork` means this guest was restored from a
//! checkpoint as another VM: the agent runs the post-fork hook (D27,
//! `hook`) once for it, then reports it done (`POST /v1/agent/forked`),
//! and the host brings the fork's NICs up.
//!
//! `freeze` and `thaw` come around a checkpoint (D29, `freeze`): the agent
//! freezes the guest's filesystems and reports it (`POST
//! /v1/agent/frozen`), and thaws them once the VM runs again, or by itself
//! 30 s on.

mod freeze;
mod hook;

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

/// The host's vsock port for metadata (spec/29 §7.2).
const METADATA_PORT: u32 = 8775;
/// `IOCTL_VM_SOCKETS_GET_LOCAL_CID` (linux/vm_sockets.h).
const GET_LOCAL_CID: libc::c_ulong = 0x7b9;
/// How long an answer may take: metad holds a wait for less.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest pause between failed requests.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// The largest answer read.
const MAX_ANSWER: u64 = 64 * 1024;
/// How long to wait before asking again while the host still says
/// `fork` for a fork whose hook has run.
const AFTER_HOOK: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 5_000 });
/// Where the guest's files are.
const ROOT: &str = "/";
/// The guest's mounts.
const MOUNTINFO: &str = "/proc/self/mountinfo";

struct Opts {
    check: bool,
    cid: u32,
    port: u32,
}

fn usage() -> ! {
    eprintln!(
        "usage: glidex-agent [--check] [--port PORT]\n\
         \n\
         Asks the host's glidex-metad over vsock (default port {METADATA_PORT})\n\
         what to do. --check exits 0 when the VM has a vsock device, 1 when\n\
         it has none."
    );
    std::process::exit(2)
}

fn parse(args: impl Iterator<Item = String>) -> Opts {
    let mut o = Opts {
        check: false,
        cid: libc::VMADDR_CID_HOST,
        port: METADATA_PORT,
    };
    let mut args = args.skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--check" => o.check = true,
            "--port" => o.port = value().parse().unwrap_or_else(|_| usage()),
            // For tests over the loopback transport (CID 1).
            "--cid" => o.cid = value().parse().unwrap_or_else(|_| usage()),
            _ => usage(),
        }
    }
    o
}

fn main() {
    let o = parse(std::env::args());
    if o.check {
        match local_cid() {
            Some(cid) => {
                println!("vsock device: CID {cid}");
                std::process::exit(0)
            }
            None => {
                println!("no vsock device: nothing to ask the host over");
                std::process::exit(1)
            }
        }
    }
    eprintln!("glidex-agent: asking vsock {}:{}", o.cid, o.port);
    let guest = hook::Guest {
        root: ROOT.into(),
        system: true,
    };
    let freezer = freeze::Freezer::new(std::sync::Arc::new(freeze::Kernel), MOUNTINFO.into());
    let mut agent = Agent::default();
    let mut backoff = Duration::from_secs(1);
    loop {
        match wait(o.cid, o.port, agent.vm_id.as_deref()) {
            Ok(answer) => {
                backoff = Duration::from_secs(1);
                let first = agent.vm_id.as_deref() != Some(answer.vm_id.as_str());
                if let Some(note) = agent.take(&answer) {
                    eprintln!("glidex-agent: {note}");
                }
                if first && let Err(e) = guest.generation(&answer.vm_id) {
                    eprintln!("glidex-agent: /run/glidex/generation: {e}");
                }
                if let Some(f) = &answer.fork {
                    // It woke up as its parent was, maybe frozen (D29).
                    if let Some((c, n)) = freezer.thaw() {
                        eprintln!(
                            "glidex-agent: fork: thawed {n} filesystems frozen for checkpoint {c}"
                        );
                    }
                    agent.fork(f, &guest, || forked(o.cid, o.port));
                }
                match (answer.action.as_str(), &answer.checkpoint) {
                    ("freeze", Some(c)) => match freezer.freeze(c) {
                        Ok(n) => {
                            eprintln!(
                                "glidex-agent: freeze: {n} filesystems frozen for checkpoint {c}"
                            );
                            if let Err(e) = frozen(o.cid, o.port, c) {
                                eprintln!("glidex-agent: freeze: reporting: {e}");
                            }
                        }
                        Err(e) => eprintln!(
                            "glidex-agent: freeze: {e}; none frozen, so checkpoint {c} is crash-consistent"
                        ),
                    },
                    ("thaw", Some(c)) => match freezer.thaw() {
                        Some((was, n)) => eprintln!(
                            "glidex-agent: thaw: {n} filesystems thawed (frozen for checkpoint {was}, the host's thaw for {c})"
                        ),
                        None => eprintln!("glidex-agent: thaw: nothing frozen for checkpoint {c}"),
                    },
                    _ => {}
                }
            }
            Err(e) => {
                eprintln!("glidex-agent: {e}; again in {}s", backoff.as_secs());
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// What the agent knows between answers.
#[derive(Default)]
struct Agent {
    /// The VM the last answer named.
    vm_id: Option<String>,
    /// The fork whose hook ran, and how: `Some(true)` reported,
    /// `Some(false)` not yet, `None` failed (never reported).
    hooked: Option<(String, Option<bool>)>,
}

/// One answer to `wait`.
#[derive(Debug, PartialEq, Eq)]
struct Answer {
    vm_id: String,
    action: String,
    /// With `action: fork`, what the hook needs.
    fork: Option<hook::Fork>,
    /// With `freeze` and `thaw`, the checkpoint it is for.
    checkpoint: Option<String>,
}

impl Agent {
    /// Take in an answer; what to log, if anything.
    fn take(&mut self, a: &Answer) -> Option<String> {
        let note = match self.vm_id.as_deref() {
            None => Some(format!("this VM is {}", a.vm_id)),
            Some(old) if old != a.vm_id => Some(format!(
                "this VM is now {}, was {old}: restored as a fork",
                a.vm_id
            )),
            Some(_) => None,
        };
        self.vm_id = Some(a.vm_id.clone());
        match a.action.as_str() {
            "none" | "fork" | "freeze" | "thaw" => note,
            other => Some(format!(
                "{}the host asked for {other:?}, which this agent doesn't know",
                note.map(|n| n + "; ").unwrap_or_default()
            )),
        }
    }
}

impl Agent {
    /// The host says this VM is a fork whose hook is still to run: run it
    /// once, then report it with `report` until that is taken. Meanwhile,
    /// and after a failure, ask again only every few seconds.
    fn fork(
        &mut self,
        f: &hook::Fork,
        guest: &hook::Guest,
        report: impl FnOnce() -> std::io::Result<()>,
    ) {
        let done = match &self.hooked {
            Some((vm, state)) if *vm == f.vm_id => *state,
            _ => {
                eprintln!(
                    "glidex-agent: fork: running the post-fork hook as {}",
                    f.vm_id
                );
                let state = match guest.run(f) {
                    Ok(()) => Some(false),
                    Err(e) => {
                        eprintln!("glidex-agent: fork: {e}; not reported, so its NICs stay held");
                        None
                    }
                };
                self.hooked = Some((f.vm_id.clone(), state));
                state
            }
        };
        if done == Some(false) {
            match report() {
                Ok(()) => {
                    eprintln!("glidex-agent: fork: reported; its NICs come up");
                    self.hooked = Some((f.vm_id.clone(), Some(true)));
                    guest.network_up();
                    return;
                }
                Err(e) => eprintln!("glidex-agent: fork: reporting: {e}"),
            }
        }
        std::thread::sleep(AFTER_HOOK);
    }
}

/// Ask metad once: `GET /v1/agent/wait[?since=<vm>]`.
fn wait(cid: u32, port: u32, since: Option<&str>) -> std::io::Result<Answer> {
    let query = since.map(|v| format!("?since={v}")).unwrap_or_default();
    answer(&request(
        cid,
        port,
        "GET",
        &format!("/v1/agent/wait{query}"),
    )?)
}

/// Report the filesystems frozen: `POST /v1/agent/frozen?checkpoint=<c>`.
fn frozen(cid: u32, port: u32, checkpoint: &str) -> std::io::Result<()> {
    let path = format!("/v1/agent/frozen?checkpoint={checkpoint}");
    body(&request(cid, port, "POST", &path)?).map(|_| ())
}

/// Report the post-fork hook done: `POST /v1/agent/forked`.
fn forked(cid: u32, port: u32) -> std::io::Result<()> {
    body(&request(cid, port, "POST", "/v1/agent/forked")?).map(|_| ())
}

/// One request to metad, and its raw response.
fn request(cid: u32, port: u32, method: &str, path: &str) -> std::io::Result<Vec<u8>> {
    let mut s = connect(cid, port)?;
    set_read_timeout(&s, READ_TIMEOUT)?;
    write!(
        s,
        "{method} {path} HTTP/1.1\r\n\
         Host: 169.254.169.254\r\n\
         Metadata-Flavor: Glidex\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n"
    )?;
    let mut raw = Vec::new();
    (&mut s).take(MAX_ANSWER).read_to_end(&mut raw)?;
    Ok(raw)
}

/// The JSON body of a 200 response, or why there is none.
fn body(raw: &[u8]) -> std::io::Result<serde_json::Value> {
    let bad = |m: String| std::io::Error::other(m);
    let text = std::str::from_utf8(raw).map_err(|_| bad("an answer that isn't UTF-8".into()))?;
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| bad("an answer without a body".into()))?;
    let status = head.split(' ').nth(1).unwrap_or("");
    if status != "200" {
        return Err(bad(format!("metad answered {status}: {}", body.trim())));
    }
    serde_json::from_str(body).map_err(|e| bad(format!("metad's answer: {e}")))
}

/// The answer in an HTTP response to `wait`, or why there is none.
fn answer(raw: &[u8]) -> std::io::Result<Answer> {
    let v = body(raw)?;
    let field = |k: &str| v[k].as_str().map(str::to_string);
    let action = field("action").unwrap_or_else(|| "none".into());
    let fork = match action.as_str() {
        "fork" => Some(hook::Fork::parse(&v).map_err(std::io::Error::other)?),
        _ => None,
    };
    // A checkpoint's id goes into a request line: only what an id holds.
    let checkpoint = match action.as_str() {
        "freeze" | "thaw" => Some(
            field("checkpoint")
                .filter(|c| {
                    !c.is_empty()
                        && c.len() <= 64
                        && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
                .ok_or_else(|| std::io::Error::other(format!("{action} without a checkpoint")))?,
        ),
        _ => None,
    };
    Ok(Answer {
        vm_id: field("vm_id").ok_or_else(|| std::io::Error::other("an answer without vm_id"))?,
        action,
        fork,
        checkpoint,
    })
}

/// The guest's own CID, if a vsock device gives it one. A guest without
/// a device has no `/dev/vsock`, or reports `VMADDR_CID_ANY`.
fn local_cid() -> Option<u32> {
    let f = File::open("/dev/vsock").ok()?;
    let mut cid: u32 = libc::VMADDR_CID_ANY;
    // SAFETY: the ioctl writes one u32 into `cid`, which outlives the call.
    let r = unsafe { libc::ioctl(f.as_raw_fd(), GET_LOCAL_CID as _, &mut cid) };
    (r == 0 && cid > libc::VMADDR_CID_HOST && cid != libc::VMADDR_CID_ANY).then_some(cid)
}

fn set_read_timeout(s: &File, t: Duration) -> std::io::Result<()> {
    // SAFETY: zeroed is a valid `timeval`; its seconds are set next.
    let mut tv: libc::timeval = unsafe { std::mem::zeroed() };
    tv.tv_sec = t.as_secs() as _;
    // SAFETY: setsockopt with a whole timeval on a socket `s` owns.
    let r = unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &tv as *const libc::timeval as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A connected vsock stream, as a `File` for its reads and writes.
fn connect(cid: u32, port: u32) -> std::io::Result<File> {
    // SAFETY: plain socket(2); the descriptor is owned at once below.
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: zeroed is a valid `sockaddr_vm`; its fields are set next.
    let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    addr.svm_cid = cid;
    addr.svm_port = port;
    // SAFETY: `addr` is a whole `sockaddr_vm` of the length given.
    let r = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            &addr as *const libc::sockaddr_vm as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    };
    if r < 0 {
        let e = std::io::Error::last_os_error();
        return Err(std::io::Error::new(
            e.kind(),
            format!("connect to vsock {cid}:{port}: {e}"),
        ));
    }
    Ok(File::from(fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_names_the_vm_and_what_to_do() {
        let ok = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n\
                   {\"vm_id\":\"v1\",\"action\":\"none\"}";
        assert_eq!(
            answer(ok).unwrap(),
            Answer {
                vm_id: "v1".into(),
                action: "none".into(),
                fork: None,
                checkpoint: None,
            }
        );
        let freeze = b"HTTP/1.1 200 OK\r\n\r\n{\"vm_id\":\"v1\",\"action\":\"freeze\",\"checkpoint\":\"c-1\"}";
        assert_eq!(answer(freeze).unwrap().checkpoint.as_deref(), Some("c-1"));
        let refused = b"HTTP/1.1 403 Forbidden\r\n\r\n{\"error\":\"only over vsock\"}";
        let e = answer(refused).unwrap_err().to_string();
        assert!(e.contains("403") && e.contains("only over vsock"), "{e}");
        for bad in [
            &b"HTTP/1.1 200 OK\r\n\r\n{}"[..],
            b"HTTP/1.1 200 OK\r\n\r\nnot json",
            b"HTTP/1.1 200 OK",
            b"HTTP/1.1 200 OK\r\n\r\n{\"vm_id\":\"v1\",\"action\":\"thaw\"}",
            b"HTTP/1.1 200 OK\r\n\r\n{\"vm_id\":\"v1\",\"action\":\"freeze\",\"checkpoint\":\"a b\"}",
        ] {
            assert!(answer(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn another_vm_id_is_a_fork() {
        let mut a = Agent::default();
        let ans = |vm: &str, action: &str| Answer {
            vm_id: vm.into(),
            action: action.into(),
            fork: None,
            checkpoint: None,
        };
        assert_eq!(a.take(&ans("p", "none")).unwrap(), "this VM is p");
        assert_eq!(a.take(&ans("p", "none")), None);
        let n = a.take(&ans("f", "none")).unwrap();
        assert!(n.contains("now f, was p") && n.contains("fork"), "{n}");
        assert_eq!(a.vm_id.as_deref(), Some("f"));
        let n = a.take(&ans("f", "dance")).unwrap();
        assert!(n.contains("\"dance\""), "{n}");
    }

    /// A fork's hook runs once; its report is tried until taken, and the
    /// hook isn't run again meanwhile.
    #[test]
    fn a_forks_hook_runs_once_and_is_reported() {
        let root = std::env::temp_dir().join(format!("glidex-agent-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::write(root.join("etc/hostname"), "p\n").unwrap();
        let guest = hook::Guest {
            root: root.clone(),
            system: false,
        };
        let f = hook::Fork {
            vm_id: "f".into(),
            hostname: "f".into(),
            nics: vec![],
            random: vec![1; 64],
            time_ns: 1,
        };
        let mut a = Agent::default();
        a.fork(&f, &guest, || Err(std::io::Error::other("metad away")));
        assert_eq!(a.hooked, Some(("f".into(), Some(false))));
        std::fs::write(root.join("etc/hostname"), "changed since\n").unwrap();
        a.fork(&f, &guest, || Ok(()));
        assert_eq!(a.hooked, Some(("f".into(), Some(true))));
        assert_eq!(
            std::fs::read_to_string(root.join("etc/hostname")).unwrap(),
            "changed since\n",
            "not run again"
        );
        let mut asked = false;
        a.fork(&f, &guest, || {
            asked = true;
            Ok(())
        });
        assert!(!asked, "reported once");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn options_default_to_the_host_and_metads_port() {
        let o = parse(["glidex-agent".to_string()].into_iter());
        assert!(!o.check);
        assert_eq!((o.cid, o.port), (2, 8775));
        let o = parse(
            ["x", "--check", "--port", "9"]
                .map(String::from)
                .into_iter(),
        );
        assert!(o.check);
        assert_eq!(o.port, 9);
    }
}
