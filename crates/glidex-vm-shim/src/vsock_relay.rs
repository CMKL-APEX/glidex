//! Cloud Hypervisor's hybrid vsock, relayed to glidex-metad
//! (spec/29-workload-identity.md §7.2). A guest's connection to the host
//! on port `p` becomes Cloud Hypervisor's connection to `<socket>_<p>`;
//! the shim listens there, and passes each connection to metad's relay
//! socket after one line naming the VM. metad takes that line only from
//! the shim's user, so the guest's VM is the one whose device the
//! connection came through.

use crate::launch::VsockRelay;
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Connections relayed at once, per VM; more wait in the backlog.
const MAX_OPEN: usize = 16;

/// The path Cloud Hypervisor connects to for guest port `port`.
pub fn port_socket(vsock_socket: &str, port: u32) -> String {
    format!("{vsock_socket}_{port}")
}

/// Listen for VM `vm_id`'s guest on `relay.port` and relay to
/// `relay.to`, on threads of their own.
pub fn spawn(vm_id: &str, vsock_socket: &str, relay: &VsockRelay) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = port_socket(vsock_socket, relay.port);
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let (vm, to) = (vm_id.to_string(), relay.to.clone());
    let open = Arc::new(AtomicUsize::new(0));
    std::thread::spawn(move || accept(listener, &vm, &to, &open));
    Ok(())
}

fn accept(listener: UnixListener, vm: &str, to: &str, open: &Arc<AtomicUsize>) {
    for guest in listener.incoming().flatten() {
        while open.load(Ordering::Acquire) >= MAX_OPEN {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let metad = match UnixStream::connect(to) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("glidex-vm-shim: metad's relay {to}: {e}");
                continue;
            }
        };
        open.fetch_add(1, Ordering::AcqRel);
        let (open, vm) = (open.clone(), vm.to_string());
        std::thread::spawn(move || {
            let _ = relay(guest, metad, &vm);
            open.fetch_sub(1, Ordering::AcqRel);
        });
    }
}

/// Name the VM, then copy both ways until both sides are done.
fn relay(guest: UnixStream, mut metad: UnixStream, vm: &str) -> std::io::Result<()> {
    use std::net::Shutdown;
    metad.write_all(format!("vm {vm}\n").as_bytes())?;
    let (mut g_read, mut m_write) = (guest.try_clone()?, metad.try_clone()?);
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut g_read, &mut m_write);
        let _ = m_write.shutdown(Shutdown::Write);
    });
    let (mut m_read, mut g_write) = (metad, guest);
    let _ = std::io::copy(&mut m_read, &mut g_write);
    let _ = g_write.shutdown(Shutdown::Write);
    let _ = up.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};

    /// A guest's bytes reach metad after the line naming the VM, and
    /// metad's answer reaches the guest.
    #[test]
    fn a_guest_connection_is_relayed_with_its_vm() {
        let dir = tempfile::tempdir().unwrap();
        let metad_path = dir.path().join("relay.sock");
        let metad = UnixListener::bind(&metad_path).unwrap();
        let vsock = dir.path().join("vsock.sock").to_string_lossy().into_owned();
        spawn(
            "vm-1",
            &vsock,
            &VsockRelay {
                port: 8775,
                to: metad_path.to_string_lossy().into_owned(),
            },
        )
        .unwrap();

        let mut guest = UnixStream::connect(port_socket(&vsock, 8775)).unwrap();
        guest.write_all(b"GET /v1/ HTTP/1.1\r\n\r\n").unwrap();
        guest.shutdown(std::net::Shutdown::Write).unwrap();

        let (m, _) = metad.accept().unwrap();
        let mut r = BufReader::new(m.try_clone().unwrap());
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert_eq!(line, "vm vm-1\n");
        let mut rest = String::new();
        r.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "GET /v1/ HTTP/1.1\r\n\r\n");
        (&m).write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        m.shutdown(std::net::Shutdown::Write).unwrap();

        let mut answer = String::new();
        guest.read_to_string(&mut answer).unwrap();
        assert_eq!(answer, "HTTP/1.1 200 OK\r\n\r\n");
    }
}
