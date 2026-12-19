//! `glidex-meta`: the guest side of glidex's vsock metadata channel
//! (spec/29-workload-identity.md W15, §7.2).
//!
//! It listens on `169.254.169.254:80` and relays each connection, byte for
//! byte, to the host (CID 2) on vsock port 8775, where glidex-metad answers
//! with the VM known from the device the connection came through. It adds
//! nothing, holds no token and keeps no state: every rule of the endpoint
//! stays in metad. Its unit puts the address on a dummy interface
//! (`glidex-meta0`) first, and only when `--check` finds a vsock device,
//! so a VM without one keeps the network endpoint (§7.1).

use std::fs::File;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The host's vsock port for metadata (spec/29 §7.2).
const METADATA_PORT: u32 = 8775;
/// Connections relayed at once; one more is closed at once (metad limits
/// each VM's requests anyway).
const MAX_OPEN: usize = 32;
/// `IOCTL_VM_SOCKETS_GET_LOCAL_CID` (linux/vm_sockets.h).
const GET_LOCAL_CID: libc::c_ulong = 0x7b9;

struct Opts {
    check: bool,
    listen: String,
    cid: u32,
    port: u32,
}

fn usage() -> ! {
    eprintln!(
        "usage: glidex-meta [--check] [--listen ADDR:PORT] [--port PORT]\n\
         \n\
         Relays ADDR:PORT (default 169.254.169.254:80) to the host's vsock\n\
         port (default {METADATA_PORT}). --check exits 0 when the VM has a vsock\n\
         device, 1 when it has none."
    );
    std::process::exit(2)
}

fn parse(args: impl Iterator<Item = String>) -> Opts {
    let mut o = Opts {
        check: false,
        listen: "169.254.169.254:80".into(),
        cid: libc::VMADDR_CID_HOST,
        port: METADATA_PORT,
    };
    let mut args = args.skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--check" => o.check = true,
            "--listen" => o.listen = value(),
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
                println!("no vsock device: the network endpoint answers instead");
                std::process::exit(1)
            }
        }
    }
    let listener = TcpListener::bind(&o.listen).unwrap_or_else(|e| {
        eprintln!("glidex-meta: listen on {}: {e}", o.listen);
        std::process::exit(1)
    });
    eprintln!(
        "glidex-meta: relaying {} to vsock {}:{}",
        o.listen, o.cid, o.port
    );
    serve(listener, o.cid, o.port)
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

fn serve(listener: TcpListener, cid: u32, port: u32) -> ! {
    let open = Arc::new(AtomicUsize::new(0));
    loop {
        let tcp = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) => {
                eprintln!("glidex-meta: accept: {e}");
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
        };
        if open.fetch_add(1, Ordering::SeqCst) >= MAX_OPEN {
            open.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let open = open.clone();
        std::thread::spawn(move || {
            if let Err(e) = relay(tcp, cid, port) {
                eprintln!("glidex-meta: {e}");
            }
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// Copy both ways until each side has closed its half.
fn relay(tcp: TcpStream, cid: u32, port: u32) -> std::io::Result<()> {
    let vsock = connect(cid, port)?;
    let (mut tcp_in, mut vsock_out) = (tcp.try_clone()?, vsock.try_clone()?);
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut tcp_in, &mut vsock_out);
        // SAFETY: shutdown on a socket descriptor `vsock_out` owns.
        unsafe { libc::shutdown(vsock_out.as_raw_fd(), libc::SHUT_WR) };
    });
    let (mut vsock_in, mut tcp_out) = (vsock, tcp);
    let _ = std::io::copy(&mut vsock_in, &mut tcp_out);
    let _ = tcp_out.shutdown(Shutdown::Write);
    let _ = up.join();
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
    use std::io::{Read, Write};

    /// A vsock listener on the loopback transport (CID 1), or None where
    /// the host has no `vsock_loopback`.
    fn vsock_listener() -> Option<(OwnedFd, u32)> {
        // SAFETY: as in `connect`.
        let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return None;
        }
        // SAFETY: fresh descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: as in `connect`.
        let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        addr.svm_port = libc::VMADDR_PORT_ANY;
        let len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        let p = &mut addr as *mut libc::sockaddr_vm as *mut libc::sockaddr;
        let mut got = len;
        // SAFETY: `addr` is a whole `sockaddr_vm`, `got` its length.
        let ok = unsafe {
            libc::bind(fd.as_raw_fd(), p, len) == 0
                && libc::listen(fd.as_raw_fd(), 4) == 0
                && libc::getsockname(fd.as_raw_fd(), p, &mut got) == 0
        };
        ok.then_some((fd, addr.svm_port))
    }

    /// The next connection on `server`, failing the test after 10 s
    /// rather than hanging it.
    fn accept(server: &OwnedFd) -> File {
        let mut pfd = libc::pollfd {
            fd: server.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the call.
        let ready = unsafe { libc::poll(&mut pfd, 1, 10_000) };
        assert_eq!(ready, 1, "no vsock connection within 10 s");
        // SAFETY: accept on the listening descriptor; the result is owned.
        let conn = unsafe {
            libc::accept(
                server.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert!(conn >= 0, "accept: {}", std::io::Error::last_os_error());
        // SAFETY: fresh descriptor from accept.
        File::from(unsafe { OwnedFd::from_raw_fd(conn) })
    }

    #[test]
    fn a_connection_is_relayed_to_vsock_both_ways() {
        let Some((server, port)) = vsock_listener() else {
            eprintln!("no vsock here; skipped");
            return;
        };
        // A kernel may bind vsock without a loopback transport to reach
        // it (GitHub's arm runners): skip there rather than wait.
        match connect(libc::VMADDR_CID_LOCAL, port) {
            Ok(probe) => {
                drop(probe);
                drop(accept(&server));
            }
            Err(e) => {
                eprintln!("no loopback vsock here ({e}); skipped");
                return;
            }
        }
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = tcp.local_addr().unwrap();
        std::thread::spawn(move || serve(tcp, libc::VMADDR_CID_LOCAL, port));

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        client.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        let mut conn = accept(&server);
        let mut got = Vec::new();
        conn.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"GET / HTTP/1.1\r\n\r\n");
        conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        drop(conn);

        let mut answer = Vec::new();
        client.read_to_end(&mut answer).unwrap();
        assert_eq!(answer, b"HTTP/1.1 200 OK\r\n\r\n");
    }

    #[test]
    fn options_default_to_the_metadata_address_and_port() {
        let o = parse(["glidex-meta".to_string()].into_iter());
        assert!(!o.check);
        assert_eq!(o.listen, "169.254.169.254:80");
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
