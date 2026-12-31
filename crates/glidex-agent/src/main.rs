//! `glidex-agent`: glidex's guest agent (spec/33-agent-sandboxes.md D26).
//!
//! It keeps one request open to `glidex-metad` on the host (CID 2, vsock
//! port 8775): `GET /v1/agent/wait`, which metad answers when there is
//! something for this VM, or after a while with nothing. Each answer names
//! the VM the request came from, as metad knows it by the vsock device.
//! The agent only asks: it never listens, and the host never connects to
//! it (spec/29-workload-identity.md's *Out*).
//!
//! What it does with an answer comes with SB2's tasks: a VM id other than
//! the one it last saw means the guest was restored as a fork, which the
//! post-fork hook (D27) will act on; until then it is logged.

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
    let mut agent = Agent::default();
    let mut backoff = Duration::from_secs(1);
    loop {
        match wait(o.cid, o.port, agent.vm_id.as_deref()) {
            Ok(answer) => {
                backoff = Duration::from_secs(1);
                if let Some(note) = agent.take(&answer) {
                    eprintln!("glidex-agent: {note}");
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
}

/// One answer to `wait`.
#[derive(Debug, PartialEq, Eq)]
struct Answer {
    vm_id: String,
    action: String,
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
            "none" => note,
            other => Some(format!(
                "{}the host asked for {other:?}, which this agent doesn't know",
                note.map(|n| n + "; ").unwrap_or_default()
            )),
        }
    }
}

/// Ask metad once: `GET /v1/agent/wait[?since=<vm>]`.
fn wait(cid: u32, port: u32, since: Option<&str>) -> std::io::Result<Answer> {
    let mut s = connect(cid, port)?;
    set_read_timeout(&s, READ_TIMEOUT)?;
    let query = since.map(|v| format!("?since={v}")).unwrap_or_default();
    write!(
        s,
        "GET /v1/agent/wait{query} HTTP/1.1\r\n\
         Host: 169.254.169.254\r\n\
         Metadata-Flavor: Glidex\r\n\
         Connection: close\r\n\r\n"
    )?;
    let mut raw = Vec::new();
    (&mut s).take(MAX_ANSWER).read_to_end(&mut raw)?;
    answer(&raw)
}

/// The answer in an HTTP response, or why there is none.
fn answer(raw: &[u8]) -> std::io::Result<Answer> {
    let bad = |m: String| std::io::Error::other(m);
    let text = std::str::from_utf8(raw).map_err(|_| bad("an answer that isn't UTF-8".into()))?;
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| bad("an answer without a body".into()))?;
    let status = head.split(' ').nth(1).unwrap_or("");
    if status != "200" {
        return Err(bad(format!("metad answered {status}: {}", body.trim())));
    }
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| bad(format!("metad's answer: {e}")))?;
    let field = |k: &str| v[k].as_str().map(str::to_string);
    Ok(Answer {
        vm_id: field("vm_id").ok_or_else(|| bad("an answer without vm_id".into()))?,
        action: field("action").unwrap_or_else(|| "none".into()),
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
                action: "none".into()
            }
        );
        let refused = b"HTTP/1.1 403 Forbidden\r\n\r\n{\"error\":\"only over vsock\"}";
        let e = answer(refused).unwrap_err().to_string();
        assert!(e.contains("403") && e.contains("only over vsock"), "{e}");
        for bad in [
            &b"HTTP/1.1 200 OK\r\n\r\n{}"[..],
            b"HTTP/1.1 200 OK\r\n\r\nnot json",
            b"HTTP/1.1 200 OK",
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
        };
        assert_eq!(a.take(&ans("p", "none")).unwrap(), "this VM is p");
        assert_eq!(a.take(&ans("p", "none")), None);
        let n = a.take(&ans("f", "none")).unwrap();
        assert!(n.contains("now f, was p") && n.contains("fork"), "{n}");
        assert_eq!(a.vm_id.as_deref(), Some("f"));
        let n = a.take(&ans("f", "dance")).unwrap();
        assert!(n.contains("\"dance\""), "{n}");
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
