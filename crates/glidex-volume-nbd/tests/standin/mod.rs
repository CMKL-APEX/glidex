//! A stand-in for `hyperstor-vhost`: a vhost-user-blk back end on a file,
//! made with rust-vmm's device side, as the real one is. It answers what
//! it finds on the ring last first, and can be told to go wrong.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vhost::vhost_user::Listener;
use vhost::vhost_user::message::VhostUserProtocolFeatures;
use vhost_user_backend::{
    ShutdownHandle, VhostUserBackendMut, VhostUserDaemon, VringRwLock, VringT,
};
use virtio_queue::{DescriptorChain, QueueOwnedT};
use vm_memory::{
    Bytes, GuestAddressSpace, GuestMemoryAtomic, GuestMemoryLoadGuard, GuestMemoryMmap,
};
use vmm_sys_util::epoll::EventSet;
use vmm_sys_util::event::{
    EventConsumer, EventFlag, EventNotifier, new_event_consumer_and_notifier,
};

type Mem = GuestMemoryAtomic<GuestMemoryMmap>;

// Each user of this module has faults it doesn't use.
#[allow(dead_code)]
/// What to do wrong, once `after` requests have been served.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Fault {
    /// Close the connection, leaving requests unanswered.
    Leave,
    /// Take requests and never answer.
    Hold,
    /// Answer one request with an I/O error, then go on.
    IoError,
    /// Answer a request that wasn't made.
    WrongAnswer,
    /// Store one byte of one write wrong, and answer that all is well.
    WrongByte,
}

#[derive(Clone, Copy)]
pub struct Shape {
    pub size_max: u32,
    pub seg_max: u32,
    pub zeroes_max_sectors: u32,
}

impl Default for Shape {
    /// As `hyperstor-vhost` has them.
    fn default() -> Shape {
        Shape {
            size_max: 64 << 10,
            seg_max: 128,
            zeroes_max_sectors: (16 << 20) / 512,
        }
    }
}

#[derive(Default)]
pub struct Control {
    /// Requests left until the fault.
    fault: Mutex<Option<(u64, Fault)>>,
    pub served: Mutex<u64>,
    pub flushes: Mutex<u64>,
    /// Waited before each request is served.
    pub pace: Mutex<Duration>,
    connection: Mutex<Option<ShutdownHandle>>,
}

impl Control {
    pub fn fault(&self, after: u64, f: Fault) {
        *self.fault.lock().unwrap() = Some((after, f));
    }

    /// Closes the connection, if there is one.
    pub fn hang_up(&self) {
        if let Some(c) = &*self.connection.lock().unwrap() {
            c.shutdown();
        }
    }

    fn due(&self) -> Option<Fault> {
        let mut f = self.fault.lock().unwrap();
        match &mut *f {
            Some((0, fault)) => {
                let fault = *fault;
                if fault == Fault::IoError {
                    *f = None;
                }
                Some(fault)
            }
            Some((n, _)) => {
                *n -= 1;
                None
            }
            None => None,
        }
    }
}

struct Disk {
    file: File,
    size: u64,
    shape: Shape,
    mem: Option<Mem>,
    control: Arc<Control>,
}

const F: u64 = 1 << 1 | 1 << 2 | 1 << 6 | 1 << 9 | 1 << 14 | 1 << 28 | 1 << 30 | 1 << 32;

impl Disk {
    fn serve(&self, chain: DescriptorChain<GuestMemoryLoadGuard<GuestMemoryMmap>>) -> u32 {
        let mem = chain.memory().clone();
        let d: Vec<_> = chain.collect();
        assert!(d.len() >= 2 && d.len() <= self.shape.seg_max as usize + 2);
        let (head, status) = (&d[0], &d[d.len() - 1]);
        let data = &d[1..d.len() - 1];
        assert!(!head.is_write_only() && head.len() == 16);
        assert!(status.is_write_only() && status.len() == 1);
        let mut h = [0u8; 16];
        mem.read_slice(&mut h, head.addr()).unwrap();
        let kind = u32::from_le_bytes(h[..4].try_into().unwrap());
        let mut off = u64::from_le_bytes(h[8..].try_into().unwrap()) * 512;
        let mut written = 1;
        let pace = *self.control.pace.lock().unwrap();
        std::thread::sleep(pace);
        let due = self.control.due();
        let mut wrong = due == Some(Fault::WrongByte);
        let mut ok = due != Some(Fault::IoError);
        match kind {
            0 | 1 if ok => {
                for s in data {
                    assert!(s.len() > 0 && s.len() <= self.shape.size_max);
                    assert_eq!(s.is_write_only(), kind == 0);
                    assert!(off + s.len() as u64 <= self.size);
                    let mut b = vec![0u8; s.len() as usize];
                    if kind == 0 {
                        self.file.read_exact_at(&mut b, off).unwrap();
                        mem.write_slice(&b, s.addr()).unwrap();
                        written += s.len();
                    } else {
                        mem.read_slice(&mut b, s.addr()).unwrap();
                        if std::mem::take(&mut wrong) {
                            b[0] ^= 1;
                            *self.control.fault.lock().unwrap() = None;
                        }
                        self.file.write_all_at(&b, off).unwrap();
                    }
                    off += s.len() as u64;
                }
            }
            4 => *self.control.flushes.lock().unwrap() += 1,
            13 if ok => {
                assert!(data.len() == 1 && data[0].len() == 16);
                let mut r = [0u8; 16];
                mem.read_slice(&mut r, data[0].addr()).unwrap();
                let off = u64::from_le_bytes(r[..8].try_into().unwrap()) * 512;
                let n = u32::from_le_bytes(r[8..12].try_into().unwrap());
                assert!(n > 0 && n <= self.shape.zeroes_max_sectors);
                assert!(off + n as u64 * 512 <= self.size);
                self.file
                    .write_all_at(&vec![0u8; n as usize * 512], off)
                    .unwrap();
            }
            0 | 1 | 13 => {}
            k => panic!("a request of kind {k}"),
        }
        if kind == 4 {
            ok = true;
        }
        mem.write_slice(&[if ok { 0 } else { 1 }], status.addr())
            .unwrap();
        *self.control.served.lock().unwrap() += 1;
        written
    }
}

impl VhostUserBackendMut for Disk {
    type Bitmap = ();
    type Vring = VringRwLock;

    fn num_queues(&self) -> usize {
        1
    }
    fn max_queue_size(&self) -> usize {
        1024
    }
    fn features(&self) -> u64 {
        F
    }
    fn protocol_features(&self) -> VhostUserProtocolFeatures {
        VhostUserProtocolFeatures::CONFIG | VhostUserProtocolFeatures::REPLY_ACK
    }
    fn set_event_idx(&mut self, enabled: bool) {
        assert!(!enabled);
    }
    fn get_config(&self, offset: u32, size: u32) -> Vec<u8> {
        let mut c = [0u8; 60];
        c[..8].copy_from_slice(&(self.size / 512).to_le_bytes());
        c[8..12].copy_from_slice(&self.shape.size_max.to_le_bytes());
        c[12..16].copy_from_slice(&self.shape.seg_max.to_le_bytes());
        c[20..24].copy_from_slice(&512u32.to_le_bytes());
        c[48..52].copy_from_slice(&self.shape.zeroes_max_sectors.to_le_bytes());
        c[52..56].copy_from_slice(&1u32.to_le_bytes());
        c[56] = 1;
        c[offset as usize..(offset + size) as usize].to_vec()
    }
    fn update_memory(&mut self, mem: Mem) -> io::Result<()> {
        self.mem = Some(mem);
        Ok(())
    }
    fn exit_event(&self, _: usize) -> Option<(EventConsumer, EventNotifier)> {
        new_event_consumer_and_notifier(EventFlag::NONBLOCK).ok()
    }

    fn handle_event(
        &mut self,
        _device: u16,
        _events: EventSet,
        vrings: &[VringRwLock],
        _thread: usize,
    ) -> io::Result<()> {
        let mem = self.mem.as_ref().unwrap().memory();
        loop {
            // Stopped meanwhile, by a client that went.
            let chains: Vec<_> = match vrings[0].get_mut().get_queue_mut().iter(mem.clone()) {
                Ok(chains) => chains.collect(),
                Err(_) => return Ok(()),
            };
            if chains.is_empty() {
                return Ok(());
            }
            let fault = *self.control.fault.lock().unwrap();
            match fault {
                Some((0, Fault::Hold)) => return Ok(()),
                Some((0, Fault::Leave)) => {
                    self.control.hang_up();
                    return Ok(());
                }
                Some((0, Fault::WrongAnswer)) => {
                    let head = chains[0].head_index();
                    vrings[0].add_used(head + 1, 0).unwrap();
                    vrings[0].signal_used_queue()?;
                    return Ok(());
                }
                _ => {}
            }
            for chain in chains.into_iter().rev() {
                // Due part way through what was found together, too.
                let fault = *self.control.fault.lock().unwrap();
                match fault {
                    Some((0, Fault::Hold)) => break,
                    Some((0, Fault::Leave)) => {
                        self.control.hang_up();
                        return Ok(());
                    }
                    _ => {}
                }
                let head = chain.head_index();
                let n = self.serve(chain);
                vrings[0].add_used(head, n).unwrap();
            }
            vrings[0].signal_used_queue()?;
        }
    }
}

/// A running stand-in, for one connection.
pub struct StandIn {
    pub socket: PathBuf,
    pub control: Arc<Control>,
}

/// Serves `file`, of `size` bytes, on a socket in `dir`.
pub fn serve(dir: &Path, file: &Path, size: u64, shape: Shape) -> StandIn {
    let f = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(file)
        .unwrap();
    f.set_len(size).unwrap();
    let control = Arc::new(Control::default());
    let disk = Arc::new(Mutex::new(Disk {
        file: f,
        size,
        shape,
        mem: None,
        control: control.clone(),
    }));
    // Its own path each time: an earlier one removes its socket as it
    // ends, whenever that is.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let socket = dir.join(format!(
        "volume-{}.sock",
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut listener = Listener::new(&socket, true).unwrap();
    let c = control.clone();
    std::thread::spawn(move || {
        let mem = GuestMemoryAtomic::new(GuestMemoryMmap::new());
        let mut d = VhostUserDaemon::new("stand-in".into(), disk, mem).unwrap();
        d.start(&mut listener).unwrap();
        *c.connection.lock().unwrap() = d.shutdown_handle();
        let _ = d.wait();
    });
    StandIn { socket, control }
}
