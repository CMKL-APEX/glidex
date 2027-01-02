//! The NBD server's side of one connection: the fixed newstyle handshake
//! and the simple replies, which is what `qemu-img` falls back to when a
//! server has nothing more.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::Duration;

use nix::errno::Errno;

use crate::volume::{SECTOR, Volume};

/// Requests of one connection served at once; `qemu-img` has no more.
const WORKERS: usize = 16;
/// Data in one request at most, which clients are told.
const REQUEST_MAX: u32 = 2 << 20;
const PREFERRED: u32 = 4096;
/// An option's data at most: a name and a list of a few numbers.
const OPTION_MAX: u32 = 8192;
/// How long a client may take over each part of the handshake.
const HANDSHAKE: Duration = Duration::from_secs(10);

const MAGIC: u64 = 0x4e42_444d_4147_4943; // "NBDMAGIC"
const OPTION: u64 = 0x4948_4156_454f_5054; // "IHAVEOPT"
const OPTION_REPLY: u64 = 0x0003_e889_0455_65a9;
const FIXED_NEWSTYLE: u16 = 1;
const NO_ZEROES: u16 = 2;

const OPT_EXPORT_NAME: u32 = 1;
const OPT_ABORT: u32 = 2;
const OPT_INFO: u32 = 6;
const OPT_GO: u32 = 7;

const REP_ACK: u32 = 1;
const REP_INFO: u32 = 3;
const REP_UNSUP: u32 = 1 << 31 | 1;
const REP_INVALID: u32 = 1 << 31 | 3;
const REP_UNKNOWN: u32 = 1 << 31 | 6;

const INFO_EXPORT: u16 = 0;
const INFO_BLOCK_SIZE: u16 = 3;

const HAS_FLAGS: u16 = 1;
const READ_ONLY: u16 = 1 << 1;
const SEND_FLUSH: u16 = 1 << 2;
const SEND_WRITE_ZEROES: u16 = 1 << 6;

const REQUEST: u32 = 0x2560_9513;
const SIMPLE_REPLY: u32 = 0x6744_6698;
const CMD_READ: u16 = 0;
const CMD_WRITE: u16 = 1;
const CMD_DISC: u16 = 2;
const CMD_FLUSH: u16 = 3;
const CMD_WRITE_ZEROES: u16 = 6;
const CMD_FLAG_NO_HOLE: u16 = 1 << 1;

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

fn array<const N: usize>(mut r: impl Read) -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

/// The name asked for in an `INFO` or `GO` option; `None` if it is
/// malformed.
fn asked_name(data: &[u8]) -> Option<&[u8]> {
    let len = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
    let name = data.get(4..4usize.checked_add(len)?)?;
    let rest = &data[4 + len..];
    let count = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?) as usize;
    (rest.len() == 2 + 2 * count).then_some(name)
}

fn transmission_flags(v: &Volume, read_only: bool) -> u16 {
    let mut f = HAS_FLAGS | SEND_FLUSH;
    if read_only {
        f |= READ_ONLY;
    } else if v.writes_zeroes() {
        f |= SEND_WRITE_ZEROES;
    }
    f
}

/// The handshake. False when the client ended it without using the
/// volume.
fn handshake(mut s: &UnixStream, v: &Volume, flags: u16) -> io::Result<bool> {
    let mut hello = Vec::with_capacity(18);
    hello.extend(MAGIC.to_be_bytes());
    hello.extend(OPTION.to_be_bytes());
    hello.extend((FIXED_NEWSTYLE | NO_ZEROES).to_be_bytes());
    s.write_all(&hello)?;
    let client = u32::from_be_bytes(array(s)?);
    if client & FIXED_NEWSTYLE as u32 == 0 || client & !3 != 0 {
        return Err(bad("not a fixed newstyle client"));
    }
    loop {
        if u64::from_be_bytes(array(s)?) != OPTION {
            return Err(bad("not an option"));
        }
        let opt = u32::from_be_bytes(array(s)?);
        let len = u32::from_be_bytes(array(s)?);
        if len > OPTION_MAX {
            return Err(bad("an option too long"));
        }
        let mut data = vec![0u8; len as usize];
        s.read_exact(&mut data)?;
        let reply = |kind: u32, body: &[u8]| {
            let mut m = Vec::with_capacity(20 + body.len());
            m.extend(OPTION_REPLY.to_be_bytes());
            m.extend(opt.to_be_bytes());
            m.extend(kind.to_be_bytes());
            m.extend((body.len() as u32).to_be_bytes());
            m.extend(body);
            (&mut &*s).write_all(&m)
        };
        match opt {
            OPT_EXPORT_NAME => {
                // This one has no way to say no but to close.
                if !data.is_empty() {
                    return Err(bad("no export of that name"));
                }
                let mut m = Vec::with_capacity(134);
                m.extend(v.size().to_be_bytes());
                m.extend(flags.to_be_bytes());
                if client & NO_ZEROES as u32 == 0 {
                    m.extend([0u8; 124]);
                }
                s.write_all(&m)?;
                return Ok(true);
            }
            OPT_ABORT => {
                let _ = reply(REP_ACK, &[]);
                return Ok(false);
            }
            OPT_INFO | OPT_GO => match asked_name(&data) {
                None => reply(REP_INVALID, &[])?,
                Some(n) if !n.is_empty() => reply(REP_UNKNOWN, &[])?,
                Some(_) => {
                    let mut m = Vec::with_capacity(14);
                    m.extend(INFO_EXPORT.to_be_bytes());
                    m.extend(v.size().to_be_bytes());
                    m.extend(flags.to_be_bytes());
                    reply(REP_INFO, &m)?;
                    m.clear();
                    m.extend(INFO_BLOCK_SIZE.to_be_bytes());
                    m.extend((SECTOR as u32).to_be_bytes());
                    m.extend(PREFERRED.to_be_bytes());
                    m.extend(REQUEST_MAX.to_be_bytes());
                    reply(REP_INFO, &m)?;
                    reply(REP_ACK, &[])?;
                    if opt == OPT_GO {
                        return Ok(true);
                    }
                }
            },
            _ => reply(REP_UNSUP, &[])?,
        }
    }
}

struct Request {
    flags: u16,
    kind: u16,
    cookie: [u8; 8],
    off: u64,
    len: u32,
}

/// The next request, with a write's data in `buf`. `None` when the client
/// is done.
fn next(mut s: &UnixStream, buf: &mut Vec<u8>) -> io::Result<Option<Request>> {
    let h: [u8; 28] = match array(s) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        r => r?,
    };
    if h[..4] != REQUEST.to_be_bytes() {
        return Err(bad("not a request"));
    }
    let r = Request {
        flags: u16::from_be_bytes([h[4], h[5]]),
        kind: u16::from_be_bytes([h[6], h[7]]),
        cookie: h[8..16].try_into().unwrap(),
        off: u64::from_be_bytes(h[16..24].try_into().unwrap()),
        len: u32::from_be_bytes(h[24..].try_into().unwrap()),
    };
    if r.kind == CMD_DISC {
        return Ok(None);
    }
    if r.kind == CMD_WRITE {
        // Its data would have to be read to find the next request.
        if r.len > REQUEST_MAX {
            return Err(bad("a write longer than clients are told"));
        }
        buf.resize(r.len as usize, 0);
        s.read_exact(buf)?;
    }
    Ok(Some(r))
}

/// Does a request; a read's data is left in `buf`, which is empty
/// otherwise.
fn serve_one(v: &Volume, r: &Request, read_only: bool, buf: &mut Vec<u8>) -> Result<(), Errno> {
    let allowed = match r.kind {
        CMD_WRITE_ZEROES => CMD_FLAG_NO_HOLE,
        _ => 0,
    };
    if r.flags & !allowed != 0 {
        return Err(Errno::EINVAL);
    }
    if read_only && matches!(r.kind, CMD_WRITE | CMD_WRITE_ZEROES) {
        return Err(Errno::EPERM);
    }
    match r.kind {
        CMD_READ if r.len > REQUEST_MAX => Err(Errno::EINVAL),
        CMD_READ => {
            buf.resize(r.len as usize, 0);
            v.read(r.off, buf)
        }
        CMD_WRITE => v.write(r.off, buf),
        CMD_FLUSH => v.flush(),
        CMD_WRITE_ZEROES => v.write_zeroes(r.off, r.len as u64, r.flags & CMD_FLAG_NO_HOLE != 0),
        _ => Err(Errno::EINVAL),
    }
}

/// The protocol's number for an error.
fn number(e: Errno) -> u32 {
    match e {
        Errno::EPERM => 1,
        Errno::EINVAL => 22,
        Errno::ENOSPC => 28,
        Errno::ENOTSUP => 95,
        _ => 5,
    }
}

/// One of a connection's workers: reads a request, does it, answers it.
fn work(
    s: &UnixStream,
    reader: &Mutex<bool>,
    writer: &Mutex<()>,
    v: &Volume,
    read_only: bool,
) -> io::Result<()> {
    let mut buf = Vec::new();
    loop {
        let r = {
            // Holds whether there is more to read.
            let mut more = reader.lock().unwrap_or_else(|e| e.into_inner());
            if !*more {
                return Ok(());
            }
            match next(s, &mut buf) {
                Ok(Some(r)) => r,
                end => {
                    *more = false;
                    return end.map(|_| ());
                }
            }
        };
        let done = serve_one(v, &r, read_only, &mut buf);
        let mut head = [0u8; 16];
        head[..4].copy_from_slice(&SIMPLE_REPLY.to_be_bytes());
        head[4..8].copy_from_slice(&done.err().map_or(0, number).to_be_bytes());
        head[8..].copy_from_slice(&r.cookie);
        let _one = writer.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = s;
        s.write_all(&head)?;
        if r.kind == CMD_READ && done.is_ok() {
            s.write_all(&buf)?;
        }
    }
}

/// Serves one client until it is done or its connection is shut down.
pub fn serve(s: &UnixStream, v: &Volume, read_only: bool) -> io::Result<()> {
    s.set_read_timeout(Some(HANDSHAKE))?;
    s.set_write_timeout(Some(HANDSHAKE))?;
    if !handshake(s, v, transmission_flags(v, read_only))? {
        return Ok(());
    }
    s.set_read_timeout(None)?;
    s.set_write_timeout(None)?;
    let (reader, writer) = (Mutex::new(true), Mutex::new(()));
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS)
            .map(|_| {
                std::thread::Builder::new()
                    .name("volume-nbd".into())
                    .spawn_scoped(scope, || {
                        work(s, &reader, &writer, v, read_only).inspect_err(|_| {
                            // The others stop reading and writing too.
                            let _ = s.shutdown(std::net::Shutdown::Both);
                        })
                    })
            })
            .collect();
        let mut result = Ok(());
        for w in workers {
            let r = match w {
                Ok(w) => w.join().unwrap_or_else(|_| Err(bad("a worker panicked"))),
                Err(e) => {
                    let _ = s.shutdown(std::net::Shutdown::Both);
                    Err(e)
                }
            };
            result = result.and(r);
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_go_option_names_an_export_or_is_malformed() {
        let go = |name: &[u8], infos: u16, extra: &[u8]| {
            let mut d = (name.len() as u32).to_be_bytes().to_vec();
            d.extend(name);
            d.extend(infos.to_be_bytes());
            d.extend(extra);
            d
        };
        assert_eq!(asked_name(&go(b"", 0, &[])), Some(&b""[..]));
        assert_eq!(asked_name(&go(b"x", 1, &[0, 3])), Some(&b"x"[..]));
        assert_eq!(asked_name(&go(b"", 1, &[])), None);
        assert_eq!(asked_name(&go(b"", 0, &[1])), None);
        assert_eq!(asked_name(&[]), None);
        assert_eq!(asked_name(&u32::MAX.to_be_bytes()), None);
    }
}
