//! Shows a volume served over vhost-user-blk, as `hyperstor-vhost` serves
//! hyperstor's, to `qemu-img` as an NBD export on a Unix socket
//! (spec/24-storage.md S58). Distribution builds of `qemu-img` can't open
//! a vhost-user socket, but can open NBD.
//!
//! ```no_run
//! # use std::path::Path;
//! # fn main() -> Result<(), glidex_volume_nbd::Error> {
//! use glidex_volume_nbd::{Bridge, Options};
//! let bridge = Bridge::start(
//!     Path::new("/run/volumes/v.sock"),
//!     Path::new("/var/lib/glidex/moves/v"),
//!     Options::default(),
//! )?;
//! // qemu-img convert -n --target-is-zero -O raw disk.qcow2 <bridge.image()>
//! bridge.flush()?;
//! // qemu-img compare disk.qcow2 <bridge.image()>
//! bridge.close()?;
//! # Ok(())
//! # }
//! ```
//!
//! - **Who may connect:** the socket is in a directory only this process's
//!   user can open, and a client of another user is turned away.
//! - **A back end that goes away or stops answering** is an I/O error to
//!   the client, never a hang; [`Bridge::failure`] says which it was.
//! - **After [`Bridge::close`] succeeds**, no write made through the
//!   bridge can still reach the volume. After an error from it, or just a
//!   drop, one can: detach the volume before anything else writes to it.
//! - **`qemu-img convert` doesn't flush** unless told to: call
//!   [`Bridge::flush`] before relying on what it wrote.
//!
//! Everything here blocks; the bridge runs on threads of its own.

mod nbd;
mod volume;
mod wire;

use std::collections::HashMap;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::eventfd::{EfdFlags, EventFd};
use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};

use volume::Volume;

/// Clients at once; `qemu-img` makes one connection per image it opens.
const CLIENTS: usize = 4;
const SOCKET: &str = "nbd.sock";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The volume's vhost-user socket couldn't be used.
    #[error("the volume at {socket}: {source}")]
    Volume { socket: PathBuf, source: io::Error },
    /// The NBD socket couldn't be made.
    #[error("the NBD socket in {dir}: {source}")]
    Socket { dir: PathBuf, source: io::Error },
    /// What was written isn't known to be on stable storage.
    #[error("flushing the volume: {0}")]
    Flush(String),
    /// A request may still change the volume.
    #[error("closing the volume: {0}")]
    Close(String),
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Refuse writes: for a volume that is only copied from.
    pub read_only: bool,
    /// How long the back end may leave a request unanswered before the
    /// volume is given up. `hyperstor-vhost` itself tries for 30 s, and
    /// keeps a write waiting while its pool is full.
    pub stall: Duration,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            read_only: false,
            stall: Duration::from_secs(120),
        }
    }
}

struct Server {
    volume: Volume,
    read_only: bool,
    quit: EventFd,
    /// The clients being served, and whether new ones are.
    clients: Mutex<Clients>,
}

#[derive(Default)]
struct Clients {
    closed: bool,
    next: u64,
    open: HashMap<u64, Arc<UnixStream>>,
}

/// A volume shown as an NBD export, until it is closed or dropped.
pub struct Bridge {
    server: Arc<Server>,
    socket: PathBuf,
    accepting: Option<JoinHandle<()>>,
}

/// Makes `dir`, or checks that it is ours and closed to others.
fn private_dir(dir: &Path) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let m = std::fs::symlink_metadata(dir)?;
    if !m.is_dir() || m.uid() != nix::unistd::geteuid().as_raw() || m.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "not a directory that only this user can open",
        ));
    }
    Ok(())
}

fn listen(dir: &Path) -> io::Result<(UnixListener, PathBuf)> {
    if dir.to_str().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a path that isn't UTF-8 can't be told to qemu-img",
        ));
    }
    private_dir(dir)?;
    let path = dir.join(SOCKET);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let l = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    l.set_nonblocking(true)?;
    Ok((l, path))
}

impl Server {
    fn clients(&self) -> MutexGuard<'_, Clients> {
        self.clients.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes a client in, unless it is another user's or one too many.
    fn admit(&self, s: UnixStream) -> Option<(u64, Arc<UnixStream>)> {
        let uid = getsockopt(&s, PeerCredentials).ok()?.uid();
        if uid != 0 && uid != nix::unistd::geteuid().as_raw() {
            tracing::warn!(uid, "another user's client was turned away");
            return None;
        }
        s.set_nonblocking(false).ok()?;
        let mut c = self.clients();
        if c.closed || c.open.len() >= CLIENTS {
            return None;
        }
        let (id, s) = (c.next, Arc::new(s));
        c.next += 1;
        c.open.insert(id, s.clone());
        Some((id, s))
    }

    fn accept(self: &Arc<Self>, l: UnixListener) {
        let mut threads: Vec<JoinHandle<()>> = Vec::new();
        loop {
            let mut fds = [
                PollFd::new(l.as_fd(), PollFlags::POLLIN),
                PollFd::new(self.quit.as_fd(), PollFlags::POLLIN),
            ];
            match poll(&mut fds, PollTimeout::NONE) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(e) => {
                    tracing::warn!("waiting for NBD clients: {e}");
                    break;
                }
            }
            if fds[1].any().unwrap_or(false) {
                break;
            }
            threads.retain(|t| !t.is_finished());
            let s = match l.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => {
                    // Out of descriptors, say: the client is still queued.
                    tracing::warn!("taking an NBD client: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let Some((id, s)) = self.admit(s) else {
                continue;
            };
            let me = self.clone();
            let t = std::thread::Builder::new()
                .name("volume-nbd".into())
                .spawn(move || {
                    if let Err(e) = nbd::serve(&s, &me.volume, me.read_only) {
                        tracing::debug!("an NBD client: {e}");
                    }
                    me.clients().open.remove(&id);
                });
            match t {
                Ok(t) => threads.push(t),
                Err(e) => {
                    tracing::warn!("serving an NBD client: {e}");
                    self.clients().open.remove(&id);
                }
            }
        }
        for t in threads {
            let _ = t.join();
        }
    }
}

impl Bridge {
    /// Opens the volume at the vhost-user socket `volume` and serves it on
    /// a socket in `dir`, which is made if it isn't there; its parent must
    /// be. What an earlier bridge left there is replaced.
    pub fn start(volume: &Path, dir: &Path, options: Options) -> Result<Bridge, Error> {
        let no_socket = |source| Error::Socket {
            dir: dir.into(),
            source,
        };
        let (listener, socket) = listen(dir).map_err(no_socket)?;
        let opened = Volume::open(volume, options.stall).map_err(|source| {
            let _ = std::fs::remove_file(&socket);
            Error::Volume {
                socket: volume.into(),
                source,
            }
        })?;
        let quit = EventFd::from_flags(EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK)
            .map_err(|e| no_socket(e.into()))?;
        let server = Arc::new(Server {
            read_only: options.read_only || opened.read_only(),
            volume: opened,
            quit,
            clients: Mutex::default(),
        });
        let s = server.clone();
        let accepting = std::thread::Builder::new()
            .name("volume-nbd".into())
            .spawn(move || s.accept(listener))
            .map_err(no_socket)?;
        Ok(Bridge {
            server,
            socket,
            accepting: Some(accepting),
        })
    }

    /// The NBD socket.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// What to give `qemu-img` for a file name, with the format `raw`.
    ///
    /// Not an `nbd+unix:` URI: QEMU releases differ in how often they
    /// undo its escapes, so a path with a `%` can't be written for all.
    pub fn image(&self) -> String {
        serde_json::json!({
            "driver": "raw",
            "file": {
                "driver": "nbd",
                "server": {"type": "unix", "path": self.socket.to_str()},
            },
        })
        .to_string()
        .replacen('{', "json:{", 1)
    }

    /// The volume's size in bytes.
    pub fn size(&self) -> u64 {
        self.server.volume.size()
    }

    /// Puts what was written on stable storage.
    pub fn flush(&self) -> Result<(), Error> {
        self.server
            .volume
            .flush()
            .map_err(|e| Error::Flush(self.failure().unwrap_or_else(|| e.to_string())))
    }

    /// Why the volume was given up, if it was: the reason behind the I/O
    /// errors a client got.
    pub fn failure(&self) -> Option<String> {
        self.server.volume.broken()
    }

    /// Cuts clients off and waits until the back end is done with what it
    /// was given, up to 45 s.
    pub fn close(mut self) -> Result<(), Error> {
        self.end();
        self.server.volume.stop().map_err(Error::Close)
    }

    fn end(&mut self) {
        let Some(accepting) = self.accepting.take() else {
            return;
        };
        {
            let mut c = self.server.clients();
            c.closed = true;
            for s in c.open.values() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
        self.server.volume.refuse();
        let _ = self.server.quit.write(1);
        let _ = accepting.join();
        let _ = std::fs::remove_file(&self.socket);
        if let Some(dir) = self.socket.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.end();
    }
}
