//! An attached volume: a virtio-blk driver over one shared ring, whose
//! callers wait for their own requests.
//!
//! The memory the back end sees is one memfd: the ring, then a header and
//! a data buffer for each of [`SLOTS`] requests. A slot has its own
//! descriptors, so there is nothing to allocate but the slot. What the
//! back end writes there is checked before it is used, and a slot it
//! hasn't answered is never used again.

use std::collections::VecDeque;
use std::io;
use std::num::NonZeroUsize;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU16, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::eventfd::{EfdFlags, EventFd};
use nix::sys::memfd::{MFdFlags, memfd_create};
use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};

use crate::wire::{
    Conn, F_PROTOCOL_FEATURES, PROTOCOL_CONFIG, PROTOCOL_REPLY_ACK, Region, RingAddr,
};

pub const SECTOR: u64 = 512;

/// Requests in flight at most.
const SLOTS: u16 = 16;
/// A request's data at most.
const SLOT_DATA: usize = 1 << 20;
/// A data segment at most, and how many a request may have.
const SEGMENT: usize = 64 << 10;
const SEGMENTS: usize = SLOT_DATA / SEGMENT;
/// A slot's descriptors: the header, the data, the status.
const CHAIN: u16 = SEGMENTS as u16 + 2;
const QUEUE: u16 = 512;
const _: () = assert!(SLOTS * CHAIN <= QUEUE && QUEUE.is_power_of_two());

// The shared memory.
const DESC: usize = 0;
const AVAIL: usize = DESC + 16 * QUEUE as usize;
const USED: usize = 12 << 10;
const HEADERS: usize = 20 << 10;
/// A slot's header: the request (16 bytes), a write-zeroes range (16),
/// the status.
const HEADER: usize = 64;
const RANGE_AT: usize = 16;
const STATUS_AT: usize = 32;
const DATA: usize = 64 << 10;
const MEMORY: usize = DATA + SLOTS as usize * SLOT_DATA;
const _: () = assert!(AVAIL + 6 + 2 * QUEUE as usize <= USED);
const _: () = assert!(USED + 6 + 8 * QUEUE as usize <= HEADERS);
const _: () = assert!(HEADERS + SLOTS as usize * HEADER <= DATA);
/// Where the back end finds it: any address but 0 does.
const GUEST: u64 = 1 << 28;

const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
const USED_NO_NOTIFY: u16 = 1;

const F_SIZE_MAX: u64 = 1 << 1;
const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_FLUSH: u64 = 1 << 9;
const F_WRITE_ZEROES: u64 = 1 << 14;
const F_VERSION_1: u64 = 1 << 32;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_WRITE_ZEROES: u32 = 13;

const S_OK: u8 = 0;
const S_UNSUPP: u8 = 2;
/// Put there before each request; no back end answers it.
const S_NONE: u8 = 0xff;

/// `struct virtio_blk_config` up to the write-zeroes fields.
const CONFIG: usize = 60;

/// What the back end said of itself.
#[derive(Debug, Clone, Copy)]
struct Limits {
    size: u64,
    read_only: bool,
    flush: bool,
    /// Bytes per segment and data bytes per request.
    segment: usize,
    request: usize,
    /// Bytes one write-zeroes may cover, 0 when it doesn't do them, and
    /// whether it may drop the blocks.
    zeroes: u64,
    unmap: bool,
}

impl Limits {
    fn read(features: u64, c: &[u8]) -> io::Result<Limits> {
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
        let u32_at = |i: usize| u32::from_le_bytes(c[i..i + 4].try_into().unwrap());
        let sectors = u64::from_le_bytes(c[..8].try_into().unwrap());
        let size = sectors
            .checked_mul(SECTOR)
            .filter(|s| *s > 0 && *s <= i64::MAX as u64)
            .ok_or_else(|| bad("the volume's size makes no sense"))?;
        // QEMU's own back end offers the limit and gives 0 for none.
        let size_max = match u32_at(8) as usize {
            n if features & F_SIZE_MAX != 0 && n > 0 => n,
            _ => SEGMENT,
        };
        let seg_max = if features & F_SEG_MAX != 0 {
            u32_at(12) as usize
        } else {
            1
        };
        let segment = size_max.min(SEGMENT) / SECTOR as usize * SECTOR as usize;
        if segment == 0 || seg_max == 0 {
            return Err(bad("the back end takes no whole sector in a segment"));
        }
        // Whole 4 KiB blocks where it can: a volume writes a part of one
        // by reading it first.
        let zeroes = if features & F_WRITE_ZEROES != 0 && u32_at(52) > 0 {
            u32_at(48) as u64 * SECTOR / 4096 * 4096
        } else {
            0
        };
        Ok(Limits {
            size,
            read_only: features & F_RO != 0,
            flush: features & F_FLUSH != 0,
            segment,
            request: segment * seg_max.min(SEGMENTS),
            zeroes,
            unmap: c[56] != 0,
        })
    }
}

/// The mapping shared with the back end. Only raw reads and writes: the
/// other side may write to it at any time.
struct Memory {
    at: NonNull<u8>,
    fd: OwnedFd,
}

// SAFETY: a mapping that lives as long as the value and isn't tied to a
// thread; every access goes through raw pointers, and the callers keep to
// the slots and ring parts they own (the state's lock, or a slot taken).
unsafe impl Send for Memory {}
// SAFETY: as above.
unsafe impl Sync for Memory {}

impl Memory {
    fn new() -> io::Result<Memory> {
        let fd = memfd_create(c"glidex-volume-nbd", MFdFlags::MFD_CLOEXEC)?;
        nix::unistd::ftruncate(&fd, MEMORY as i64)?;
        // SAFETY: a new shared mapping of a file of just this length, at
        // an address the kernel picks.
        let at = unsafe {
            mmap(
                None,
                NonZeroUsize::new(MEMORY).unwrap(),
                ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
                MapFlags::MAP_SHARED,
                &fd,
                0,
            )?
        };
        Ok(Memory { at: at.cast(), fd })
    }

    fn ptr(&self, off: usize, len: usize) -> *mut u8 {
        assert!(off.checked_add(len).is_some_and(|e| e <= MEMORY));
        // SAFETY: within the mapping, just checked.
        unsafe { self.at.as_ptr().add(off) }
    }

    fn put(&self, off: usize, b: &[u8]) {
        // SAFETY: `ptr` checks the range; `b` is this process's own
        // memory and can't overlap the mapping, which is never borrowed.
        unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), self.ptr(off, b.len()), b.len()) }
    }

    fn get(&self, off: usize, b: &mut [u8]) {
        // SAFETY: as in `put`.
        unsafe { std::ptr::copy_nonoverlapping(self.ptr(off, b.len()), b.as_mut_ptr(), b.len()) }
    }

    fn index(&self, off: usize) -> &AtomicU16 {
        assert!(off.is_multiple_of(2));
        // SAFETY: in the mapping (`ptr` checks) and aligned, as the
        // mapping is page-aligned; the back end also accesses it as an
        // atomic, as virtio asks.
        unsafe { AtomicU16::from_ptr(self.ptr(off, 2).cast()) }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `new`; nothing borrowed from it
        // outlives `self`.
        let _ = unsafe { munmap(self.at.cast(), MEMORY) };
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Slot {
    Free,
    /// Taken by a caller, which fills it or reads it.
    Held,
    /// The back end has it, since then.
    Flying(Instant),
    /// Answered with this status.
    Answered(u8),
}

struct State {
    slots: [Slot; SLOTS as usize],
    avail: u16,
    used: u16,
    /// Why no request can be made any more.
    broken: Option<String>,
}

/// One piece of a caller's request.
#[derive(Clone, Copy)]
struct Piece {
    off: u64,
    len: u64,
}

struct Shared {
    mem: Memory,
    limits: Limits,
    state: Mutex<State>,
    /// A slot was answered or let go, or the volume broke.
    changed: Condvar,
    kick: EventFd,
    call: EventFd,
    /// Ends the watcher.
    quit: EventFd,
    stall: Duration,
}

pub struct Volume {
    shared: Arc<Shared>,
    conn: Arc<Conn>,
    watcher: Mutex<Option<std::thread::JoinHandle<()>>>,
}

fn event() -> io::Result<EventFd> {
    Ok(EventFd::from_flags(
        EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK,
    )?)
}

/// `off..off + len` in pieces that end at multiples of `max`.
fn pieces(off: u64, len: u64, max: u64) -> impl Iterator<Item = Piece> {
    let (mut at, end) = (off, off + len);
    std::iter::from_fn(move || {
        (at < end).then(|| {
            let len = ((at / max + 1) * max).min(end) - at;
            let p = Piece { off: at, len };
            at += len;
            p
        })
    })
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fail(&self, why: String) {
        let mut s = self.lock();
        if s.broken.is_none() {
            s.broken = Some(why);
        }
        self.changed.notify_all();
    }

    /// Takes the answers on the used ring.
    fn harvest(&self, s: &mut State) {
        let index = self.mem.index(USED + 2);
        while s.used != index.load(Ordering::Acquire) {
            let mut e = [0u8; 4];
            self.mem
                .get(USED + 4 + 8 * (s.used % QUEUE) as usize, &mut e);
            let head = u32::from_le_bytes(e);
            let slot = (head / CHAIN as u32) as usize;
            if !head.is_multiple_of(CHAIN as u32)
                || !matches!(s.slots.get(slot), Some(Slot::Flying(_)))
            {
                s.broken.get_or_insert(format!(
                    "the back end answered a request it wasn't given ({head})"
                ));
                break;
            }
            let mut status = [0u8];
            self.mem
                .get(HEADERS + slot * HEADER + STATUS_AT, &mut status);
            s.slots[slot] = Slot::Answered(status[0]);
            s.used = s.used.wrapping_add(1);
        }
        self.changed.notify_all();
    }

    /// Takes the back end's answers as they come, and notices when none
    /// will: the connection closed, or a request unanswered for too long.
    fn watch(&self, conn: &Conn) {
        let tick = (self.stall / 4).clamp(Duration::from_millis(10), Duration::from_secs(1));
        loop {
            let mut fds = [
                PollFd::new(self.call.as_fd(), PollFlags::POLLIN),
                PollFd::new(self.quit.as_fd(), PollFlags::POLLIN),
                // Nothing to read is due; a closed one is always told.
                PollFd::new(conn.as_fd(), PollFlags::empty()),
            ];
            match poll(&mut fds, PollTimeout::from(tick.as_millis() as u16)) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(e) => return self.fail(format!("waiting for the back end: {e}")),
            }
            let [_, quit, gone] = fds.map(|f| f.any().unwrap_or(false));
            if quit {
                return;
            }
            let _ = self.call.read();
            let mut s = self.lock();
            self.harvest(&mut s);
            if gone {
                s.broken
                    .get_or_insert("the back end closed the connection".into());
            }
            let oldest = s.slots.iter().filter_map(|s| match s {
                Slot::Flying(since) => Some(since.elapsed()),
                _ => None,
            });
            if oldest.max().is_some_and(|d| d >= self.stall) {
                s.broken.get_or_insert(format!(
                    "the back end left a request unanswered for {:?}",
                    self.stall
                ));
            }
            if s.broken.is_some() {
                self.changed.notify_all();
                return;
            }
        }
    }

    /// A slot to fill. `None` when all are taken and `wait` is false.
    fn take(&self, wait: bool) -> Result<Option<usize>, Errno> {
        let mut s = self.lock();
        loop {
            if s.broken.is_some() {
                return Err(Errno::EIO);
            }
            if let Some(i) = s.slots.iter().position(|s| *s == Slot::Free) {
                s.slots[i] = Slot::Held;
                return Ok(Some(i));
            }
            if !wait {
                return Ok(None);
            }
            s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn release(&self, slot: usize) {
        self.lock().slots[slot] = Slot::Free;
        self.changed.notify_all();
    }

    /// Gives a held slot to the back end: a request of `kind` at byte
    /// `off`, with `len` bytes of its data buffer, or its range for
    /// write-zeroes.
    fn submit(&self, slot: usize, kind: u32, off: u64, len: usize) -> Result<(), Errno> {
        let header = HEADERS + slot * HEADER;
        let mut h = [0u8; 16];
        h[..4].copy_from_slice(&kind.to_le_bytes());
        h[8..].copy_from_slice(&(off / SECTOR).to_le_bytes());
        self.mem.put(header, &h);
        self.mem.put(header + STATUS_AT, &[S_NONE]);

        let head = slot as u16 * CHAIN;
        let mut next = head;
        let mut desc = |at: usize, len: usize, flags: u16| {
            let mut d = [0u8; 16];
            d[..8].copy_from_slice(&(GUEST + at as u64).to_le_bytes());
            d[8..12].copy_from_slice(&(len as u32).to_le_bytes());
            d[12..14].copy_from_slice(&flags.to_le_bytes());
            d[14..].copy_from_slice(&(next + 1).to_le_bytes());
            self.mem.put(DESC + 16 * next as usize, &d);
            next += 1;
        };
        desc(header, 16, DESC_NEXT);
        if kind == T_WRITE_ZEROES {
            desc(header + RANGE_AT, 16, DESC_NEXT);
        } else {
            let data = DATA + slot * SLOT_DATA;
            let flags = DESC_NEXT | if kind == T_IN { DESC_WRITE } else { 0 };
            for at in (0..len).step_by(self.limits.segment) {
                desc(data + at, (len - at).min(self.limits.segment), flags);
            }
        }
        desc(header + STATUS_AT, 1, DESC_WRITE);

        let mut s = self.lock();
        if s.broken.is_some() {
            s.slots[slot] = Slot::Free;
            return Err(Errno::EIO);
        }
        s.slots[slot] = Slot::Flying(Instant::now());
        self.mem.put(
            AVAIL + 4 + 2 * (s.avail % QUEUE) as usize,
            &head.to_le_bytes(),
        );
        s.avail = s.avail.wrapping_add(1);
        self.mem.index(AVAIL + 2).store(s.avail, Ordering::Release);
        // The index must be out before the flag is read, or both sides
        // could wait for the other.
        fence(Ordering::SeqCst);
        if self.mem.index(USED).load(Ordering::Relaxed) & USED_NO_NOTIFY == 0 {
            let _ = self.kick.write(1);
        }
        Ok(())
    }

    /// Waits for a slot's answer. The caller holds it again then; without
    /// an answer it stays the back end's for good.
    fn wait(&self, slot: usize) -> Result<(), Errno> {
        let mut s = self.lock();
        loop {
            if let Slot::Answered(status) = s.slots[slot] {
                s.slots[slot] = Slot::Held;
                return match status {
                    S_OK => Ok(()),
                    S_UNSUPP => Err(Errno::ENOTSUP),
                    _ => Err(Errno::EIO),
                };
            }
            if s.broken.is_some() {
                return Err(Errno::EIO);
            }
            s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Runs `pieces` as requests, several at once. `fill` prepares a slot
    /// and sends it; `done` gets each answered slot. The first error ends
    /// it, once what was sent is answered.
    fn run(
        &self,
        pieces: impl Iterator<Item = Piece>,
        mut fill: impl FnMut(usize, Piece) -> Result<(), Errno>,
        mut done: impl FnMut(usize, Piece),
    ) -> Result<(), Errno> {
        let mut flying: VecDeque<(usize, Piece)> = VecDeque::new();
        let mut result = Ok(());
        let mut finish = |(slot, p): (usize, Piece)| {
            let r = self.wait(slot);
            if r.is_ok() {
                done(slot, p);
            }
            // Only a slot that is ours again is let go.
            let mut s = self.lock();
            if s.slots[slot] == Slot::Held {
                s.slots[slot] = Slot::Free;
                self.changed.notify_all();
            }
            r
        };
        'pieces: for p in pieces {
            // Waiting for another caller's slot while holding some could
            // leave every caller waiting: wait for one's own first.
            let slot = loop {
                match self.take(flying.is_empty()) {
                    Ok(Some(slot)) => break slot,
                    Ok(None) => {
                        let oldest = flying.pop_front().expect("one is flying");
                        if let Err(e) = finish(oldest) {
                            result = Err(e);
                            break 'pieces;
                        }
                    }
                    Err(e) => {
                        result = Err(e);
                        break 'pieces;
                    }
                }
            };
            if let Err(e) = fill(slot, p) {
                result = Err(e);
                break;
            }
            flying.push_back((slot, p));
        }
        for f in flying {
            result = result.and(finish(f));
        }
        result
    }
}

impl Volume {
    pub fn open(socket: &Path, stall: Duration) -> io::Result<Volume> {
        let mut conn = Conn::connect(socket)?;
        let invalid = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
        conn.set_owner()?;
        let offered = conn.features()?;
        if offered & F_VERSION_1 == 0 || offered & F_PROTOCOL_FEATURES == 0 {
            return Err(invalid("the back end is too old (no virtio 1)"));
        }
        let protocol = conn.protocol_features()?;
        if protocol & PROTOCOL_CONFIG == 0 {
            return Err(invalid("the back end doesn't tell its configuration"));
        }
        conn.set_protocol_features(protocol & (PROTOCOL_CONFIG | PROTOCOL_REPLY_ACK))?;
        let wanted = F_SIZE_MAX
            | F_SEG_MAX
            | F_RO
            | F_FLUSH
            | F_WRITE_ZEROES
            | F_VERSION_1
            | F_PROTOCOL_FEATURES;
        let features = offered & wanted;
        conn.set_features(features)?;
        let limits = Limits::read(features, &conn.config(CONFIG)?)?;

        let mem = Memory::new()?;
        let user = mem.at.as_ptr() as u64;
        let (kick, call) = (event()?, event()?);
        conn.set_memory(
            &Region {
                guest: GUEST,
                len: MEMORY as u64,
                user,
            },
            mem.fd.as_fd(),
        )?;
        conn.start_ring(
            QUEUE,
            &RingAddr {
                desc: user + DESC as u64,
                avail: user + AVAIL as u64,
                used: user + USED as u64,
            },
            kick.as_fd(),
            call.as_fd(),
        )?;

        let shared = Arc::new(Shared {
            mem,
            limits,
            state: Mutex::new(State {
                slots: [Slot::Free; SLOTS as usize],
                avail: 0,
                used: 0,
                broken: None,
            }),
            changed: Condvar::new(),
            kick,
            call,
            quit: event()?,
            stall,
        });
        let conn = Arc::new(conn);
        let (s, c) = (shared.clone(), conn.clone());
        let watcher = std::thread::Builder::new()
            .name("volume-answers".into())
            .spawn(move || s.watch(&c))?;
        Ok(Volume {
            shared,
            conn,
            watcher: Mutex::new(Some(watcher)),
        })
    }

    pub fn size(&self) -> u64 {
        self.shared.limits.size
    }

    pub fn read_only(&self) -> bool {
        self.shared.limits.read_only
    }

    pub fn writes_zeroes(&self) -> bool {
        self.shared.limits.zeroes > 0
    }

    /// Why no request can be made any more.
    pub fn broken(&self) -> Option<String> {
        self.shared.lock().broken.clone()
    }

    /// Whole sectors within the volume.
    fn check(&self, off: u64, len: u64, past_end: Errno) -> Result<(), Errno> {
        if !off.is_multiple_of(SECTOR) || !len.is_multiple_of(SECTOR) {
            return Err(Errno::EINVAL);
        }
        match off.checked_add(len) {
            Some(end) if end <= self.size() => Ok(()),
            _ => Err(past_end),
        }
    }

    pub fn read(&self, off: u64, buf: &mut [u8]) -> Result<(), Errno> {
        self.check(off, buf.len() as u64, Errno::EINVAL)?;
        let s = &*self.shared;
        s.run(
            pieces(off, buf.len() as u64, s.limits.request as u64),
            |slot, p| s.submit(slot, T_IN, p.off, p.len as usize),
            |slot, p| {
                let at = (p.off - off) as usize;
                s.mem
                    .get(DATA + slot * SLOT_DATA, &mut buf[at..at + p.len as usize]);
            },
        )
    }

    pub fn write(&self, off: u64, buf: &[u8]) -> Result<(), Errno> {
        self.check(off, buf.len() as u64, Errno::ENOSPC)?;
        let s = &*self.shared;
        s.run(
            pieces(off, buf.len() as u64, s.limits.request as u64),
            |slot, p| {
                let at = (p.off - off) as usize;
                s.mem
                    .put(DATA + slot * SLOT_DATA, &buf[at..at + p.len as usize]);
                s.submit(slot, T_OUT, p.off, p.len as usize)
            },
            |_, _| {},
        )
    }

    /// Zeros there; `keep` asks for the space to stay taken.
    pub fn write_zeroes(&self, off: u64, len: u64, keep: bool) -> Result<(), Errno> {
        self.check(off, len, Errno::ENOSPC)?;
        let s = &*self.shared;
        if s.limits.zeroes == 0 {
            return Err(Errno::ENOTSUP);
        }
        let unmap = s.limits.unmap && !keep;
        s.run(
            pieces(off, len, s.limits.zeroes),
            |slot, p| {
                let mut r = [0u8; 16];
                r[..8].copy_from_slice(&(p.off / SECTOR).to_le_bytes());
                r[8..12].copy_from_slice(&((p.len / SECTOR) as u32).to_le_bytes());
                r[12..].copy_from_slice(&(unmap as u32).to_le_bytes());
                s.mem.put(HEADERS + slot * HEADER + RANGE_AT, &r);
                // The place is in the range; the header's sector is 0.
                s.submit(slot, T_WRITE_ZEROES, 0, 0)
            },
            |_, _| {},
        )
    }

    /// What was written and answered before this is on stable storage
    /// after it. A back end without flushes has it there already.
    pub fn flush(&self) -> Result<(), Errno> {
        let s = &*self.shared;
        if !s.limits.flush {
            return match s.lock().broken {
                Some(_) => Err(Errno::EIO),
                None => Ok(()),
            };
        }
        let slot = s.take(true)?.expect("waited for one");
        s.submit(slot, T_FLUSH, 0, 0)?;
        s.wait(slot).inspect(|()| s.release(slot)).inspect_err(|_| {
            if s.lock().slots[slot] == Slot::Held {
                s.release(slot);
            }
        })
    }

    /// Every caller waiting, and every later one, gets an error.
    pub fn refuse(&self) {
        self.shared.fail("the bridge was closed".into());
    }

    /// Stops the ring. `Ok` means the back end has nothing of ours left:
    /// no write of this volume's can land any more.
    pub fn stop(&self) -> Result<(), String> {
        self.refuse();
        let _ = self.shared.quit.write(1);
        if let Some(w) = self
            .watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = w.join();
        }
        let stopped = self.conn.stop_ring();
        let mut s = self.shared.lock();
        // The answer to the stop isn't enough: a back end may give up on
        // a request and answer all the same.
        self.shared.harvest(&mut s);
        let left = s
            .slots
            .iter()
            .filter(|s| matches!(s, Slot::Flying(_)))
            .count();
        match (left, stopped) {
            (0, _) => Ok(()),
            (n, Ok(())) => Err(format!("the back end left {n} requests unanswered")),
            (n, Err(e)) => Err(format!("{n} requests unanswered, and stopping: {e}")),
        }
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        self.refuse();
        let _ = self.shared.quit.write(1);
        if let Some(w) = self
            .watcher
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_cover_a_range_once_and_end_at_multiples() {
        for (off, len, max) in [
            (0, 0, 8),
            (0, 8, 8),
            (3, 2, 8),
            (3, 30, 8),
            (8, 16, 8),
            (7, 2, 8),
        ] {
            let mut at = off;
            for p in pieces(off, len, max) {
                assert_eq!(p.off, at);
                assert!(p.len > 0 && p.len <= max);
                at += p.len;
                assert!(at == off + len || at % max == 0);
            }
            assert_eq!(at, off + len);
        }
    }

    fn config(sectors: u64, size_max: u32, seg_max: u32) -> Vec<u8> {
        let mut c = vec![0u8; CONFIG];
        c[..8].copy_from_slice(&sectors.to_le_bytes());
        c[8..12].copy_from_slice(&size_max.to_le_bytes());
        c[12..16].copy_from_slice(&seg_max.to_le_bytes());
        c
    }

    #[test]
    fn requests_keep_to_what_the_back_end_takes() {
        let both = F_SIZE_MAX | F_SEG_MAX;
        let l = Limits::read(both, &config(8, 64 << 10, 128)).unwrap();
        assert_eq!((l.segment, l.request), (64 << 10, 1 << 20));
        let l = Limits::read(both, &config(8, 5000, 3)).unwrap();
        assert_eq!((l.segment, l.request), (4608, 3 * 4608));
        // Without the features the fields mean nothing.
        let l = Limits::read(0, &config(8, 0, 0)).unwrap();
        assert_eq!((l.segment, l.request), (64 << 10, 64 << 10));
        let l = Limits::read(both, &config(8, 0, 126)).unwrap();
        assert_eq!((l.segment, l.request), (64 << 10, 1 << 20));
        assert!(Limits::read(both, &config(8, 100, 1)).is_err());
        assert!(Limits::read(both, &config(0, 4096, 1)).is_err());
        assert!(Limits::read(both, &config(u64::MAX, 4096, 1)).is_err());
    }
}
