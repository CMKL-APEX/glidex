//! The front end's side of a vhost-user connection: the few messages a
//! vhost-user-blk device needs to be set up and stopped.
//!
//! Written here rather than taken from rust-vmm's `vhost`: its front end
//! takes a socket's timeout for "try again" and would wait forever for a
//! back end that doesn't answer.

use std::io::{self, IoSlice, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};

/// How long one message's answer may take while the device is set up.
const ANSWER: Duration = Duration::from_secs(10);
/// How long stopping the ring may take: the back end first finishes what
/// it has taken (`hyperstor-vhost` allows that 35 s).
const STOP: Duration = Duration::from_secs(45);

const GET_FEATURES: u32 = 1;
const SET_FEATURES: u32 = 2;
const SET_OWNER: u32 = 3;
const SET_MEM_TABLE: u32 = 5;
const SET_VRING_NUM: u32 = 8;
const SET_VRING_ADDR: u32 = 9;
const SET_VRING_BASE: u32 = 10;
const GET_VRING_BASE: u32 = 11;
const SET_VRING_KICK: u32 = 12;
const SET_VRING_CALL: u32 = 13;
const GET_PROTOCOL_FEATURES: u32 = 15;
const SET_PROTOCOL_FEATURES: u32 = 16;
const SET_VRING_ENABLE: u32 = 18;
const GET_CONFIG: u32 = 24;

const VERSION: u32 = 1;
const REPLY: u32 = 1 << 2;
const NEED_REPLY: u32 = 1 << 3;
/// The longest answer read, as the protocol has it.
const MESSAGE_MAX: usize = 4096;

/// The virtio feature bit that says there are protocol features.
pub const F_PROTOCOL_FEATURES: u64 = 1 << 30;
pub const PROTOCOL_REPLY_ACK: u64 = 1 << 3;
pub const PROTOCOL_CONFIG: u64 = 1 << 9;

/// Where the one ring's parts are, as addresses in this process.
pub struct RingAddr {
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
}

/// The shared memory, as the back end is told of it.
pub struct Region {
    pub guest: u64,
    pub len: u64,
    pub user: u64,
}

pub struct Conn {
    sock: UnixStream,
    /// The back end answers every message (`REPLY_ACK`), so a refused one
    /// is seen where it was sent.
    acks: bool,
}

impl AsFd for Conn {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.sock.as_fd()
    }
}

fn bad(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

fn late(e: io::Error, limit: Duration) -> io::Error {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no answer in {} s", limit.as_secs()),
        ),
        io::ErrorKind::UnexpectedEof => {
            io::Error::new(e.kind(), "the back end closed the connection")
        }
        _ => e,
    }
}

impl Conn {
    pub fn connect(path: &Path) -> io::Result<Conn> {
        let s = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        // Also bounds connect(2), which waits while the listener's backlog
        // is full.
        s.set_write_timeout(Some(ANSWER))?;
        s.set_read_timeout(Some(ANSWER))?;
        s.connect(&socket2::SockAddr::unix(path)?)
            .map_err(|e| late(e, ANSWER))?;
        Ok(Conn {
            sock: UnixStream::from(OwnedFd::from(s)),
            acks: false,
        })
    }

    fn send(&self, request: u32, flags: u32, body: &[u8], fds: &[RawFd]) -> io::Result<()> {
        let mut m = Vec::with_capacity(12 + body.len());
        m.extend(request.to_ne_bytes());
        m.extend((VERSION | flags).to_ne_bytes());
        m.extend((body.len() as u32).to_ne_bytes());
        m.extend(body);
        let rights = [ControlMessage::ScmRights(fds)];
        let n = loop {
            match sendmsg::<()>(
                self.sock.as_raw_fd(),
                &[IoSlice::new(&m)],
                if fds.is_empty() { &[] } else { &rights },
                MsgFlags::MSG_NOSIGNAL,
                None,
            ) {
                Err(nix::errno::Errno::EINTR) => {}
                r => break r.map_err(|e| late(e.into(), ANSWER))?,
            }
        };
        // Far smaller than a socket's buffer: never sent in part unless
        // something is wrong.
        if n != m.len() {
            return Err(bad("a message was sent only in part"));
        }
        Ok(())
    }

    fn answer(&self, request: u32, limit: Duration) -> io::Result<Vec<u8>> {
        let mut head = [0u8; 12];
        (&self.sock)
            .read_exact(&mut head)
            .map_err(|e| late(e, limit))?;
        let word = |i: usize| u32::from_ne_bytes(head[i * 4..i * 4 + 4].try_into().unwrap());
        let (r, flags, len) = (word(0), word(1), word(2) as usize);
        if r != request || flags & 3 != VERSION || flags & REPLY == 0 || len > MESSAGE_MAX {
            return Err(bad(format!(
                "an answer to request {r} ({len} bytes) where {request}'s was due"
            )));
        }
        let mut body = vec![0u8; len];
        (&self.sock)
            .read_exact(&mut body)
            .map_err(|e| late(e, limit))?;
        Ok(body)
    }

    /// A message the back end has nothing to say to but, with
    /// `REPLY_ACK`, whether it took it.
    fn tell(&self, request: u32, body: &[u8], fds: &[RawFd]) -> io::Result<()> {
        self.send(request, if self.acks { NEED_REPLY } else { 0 }, body, fds)?;
        if self.acks {
            let b = self.answer(request, ANSWER)?;
            if b.len() != 8 {
                return Err(bad("an acknowledgement of the wrong length"));
            }
            if b.iter().any(|b| *b != 0) {
                return Err(bad(format!("the back end refused request {request}")));
            }
        }
        Ok(())
    }

    fn ask_u64(&self, request: u32) -> io::Result<u64> {
        self.send(request, 0, &[], &[])?;
        let b = self.answer(request, ANSWER)?;
        Ok(u64::from_ne_bytes(
            b.try_into()
                .map_err(|_| bad("an answer of the wrong length"))?,
        ))
    }

    pub fn set_owner(&self) -> io::Result<()> {
        self.tell(SET_OWNER, &[], &[])
    }

    pub fn features(&self) -> io::Result<u64> {
        self.ask_u64(GET_FEATURES)
    }

    pub fn set_features(&self, f: u64) -> io::Result<()> {
        self.tell(SET_FEATURES, &f.to_ne_bytes(), &[])
    }

    pub fn protocol_features(&self) -> io::Result<u64> {
        self.ask_u64(GET_PROTOCOL_FEATURES)
    }

    pub fn set_protocol_features(&mut self, f: u64) -> io::Result<()> {
        self.tell(SET_PROTOCOL_FEATURES, &f.to_ne_bytes(), &[])?;
        self.acks = f & PROTOCOL_REPLY_ACK != 0;
        Ok(())
    }

    /// The first `len` bytes of the device's configuration space.
    pub fn config(&self, len: usize) -> io::Result<Vec<u8>> {
        let mut b = Vec::with_capacity(12 + len);
        b.extend(0u32.to_ne_bytes()); // offset
        b.extend((len as u32).to_ne_bytes());
        b.extend(0u32.to_ne_bytes()); // flags
        b.resize(12 + len, 0);
        self.send(GET_CONFIG, 0, &b, &[])?;
        let a = self.answer(GET_CONFIG, ANSWER)?;
        if a.len() != 12 + len {
            return Err(bad("the back end gave no configuration"));
        }
        Ok(a[12..].to_vec())
    }

    pub fn set_memory(&self, r: &Region, fd: BorrowedFd<'_>) -> io::Result<()> {
        let mut b = Vec::with_capacity(40);
        b.extend(1u32.to_ne_bytes()); // regions
        b.extend(0u32.to_ne_bytes());
        for v in [r.guest, r.len, r.user, 0] {
            b.extend(v.to_ne_bytes());
        }
        self.tell(SET_MEM_TABLE, &b, &[fd.as_raw_fd()])
    }

    fn ring_state(&self, request: u32, value: u32) -> io::Result<()> {
        let mut b = [0u8; 8]; // ring 0
        b[4..].copy_from_slice(&value.to_ne_bytes());
        self.tell(request, &b, &[])
    }

    /// Sets ring 0 up and starts it.
    pub fn start_ring(
        &self,
        size: u16,
        at: &RingAddr,
        kick: BorrowedFd<'_>,
        call: BorrowedFd<'_>,
    ) -> io::Result<()> {
        self.ring_state(SET_VRING_NUM, size as u32)?;
        self.ring_state(SET_VRING_BASE, 0)?;
        let mut b = vec![0u8; 8]; // ring 0, no flags
        for v in [at.desc, at.used, at.avail, 0] {
            b.extend(v.to_ne_bytes());
        }
        self.tell(SET_VRING_ADDR, &b, &[])?;
        let ring0 = 0u64.to_ne_bytes();
        self.tell(SET_VRING_CALL, &ring0, &[call.as_raw_fd()])?;
        self.tell(SET_VRING_KICK, &ring0, &[kick.as_raw_fd()])?;
        self.ring_state(SET_VRING_ENABLE, 1)
    }

    /// Stops ring 0. The back end answers once it is done with what it
    /// has taken from it, or has given up on that.
    pub fn stop_ring(&self) -> io::Result<()> {
        self.sock.set_read_timeout(Some(STOP))?;
        self.send(GET_VRING_BASE, 0, &[0u8; 8], &[])?;
        self.answer(GET_VRING_BASE, STOP).map(|_| ())
    }
}
