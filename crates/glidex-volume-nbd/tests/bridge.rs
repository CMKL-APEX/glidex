//! The bridge with `qemu-img` on one side and a stand-in back end, or
//! QEMU's own, on the other.

mod standin;

use std::io::{Read, Write};
use std::os::unix::fs::{FileExt, PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use glidex_volume_nbd::{Bridge, Error, Options};
use standin::{Fault, Shape, serve};

const MIB: u64 = 1 << 20;
/// Longer than any run here takes: past it, something hangs.
const LIMIT: Duration = Duration::from_secs(60);

/// A small generator, so that a failure can be run again.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn fill(&mut self, b: &mut [u8]) {
        for c in b.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
}

fn start(cmd: &str, args: &[&str]) -> std::process::Child {
    Command::new(cmd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{cmd} (package qemu-utils): {e}"))
}

/// Whether a child's main thread has ended and the child hasn't. QEMU's
/// tools do that at times, with their work done or not (#782, #835): the
/// control plane kills such a one and runs it again, and so do these tests.
fn half_ended(c: &std::process::Child) -> bool {
    let stat = || std::fs::read_to_string(format!("/proc/{}/stat", c.id())).unwrap_or_default();
    let zombie = || stat().rsplit(')').next().unwrap().trim().starts_with('Z');
    zombie() && {
        std::thread::sleep(Duration::from_secs(1));
        zombie()
    }
}

/// `None` for a tool that half-ended.
fn finish(what: &str, mut c: std::process::Child) -> Option<Output> {
    let t = Instant::now();
    while c.try_wait().unwrap().is_none() {
        if half_ended(&c) && c.try_wait().unwrap().is_none() {
            eprintln!("{what} half-ended");
            c.kill().unwrap();
            c.wait().unwrap();
            return None;
        }
        if t.elapsed() > LIMIT {
            let _ = c.kill();
            panic!("{what} still running after {LIMIT:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Some(c.wait_with_output().unwrap())
}

fn run(cmd: &str, args: &[&str]) -> Output {
    (0..5)
        .find_map(|_| finish(&format!("{cmd} {args:?}"), start(cmd, args)))
        .expect("half-ended five times")
}

fn ok(cmd: &str, args: &[&str]) {
    let o = run(cmd, args);
    assert!(
        o.status.success(),
        "{cmd} {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// A qcow2 disk over a backing file, both with random parts and holes,
/// and its contents.
fn linked_disk(dir: &Path, size: u64, seed: u64) -> (PathBuf, Vec<u8>) {
    let mut rng = Rng(seed);
    let (raw, base, top) = (
        dir.join("base.raw"),
        dir.join("base.qcow2"),
        dir.join("top.qcow2"),
    );
    let mut contents = vec![0u8; size as usize];
    for _ in 0..12 {
        let at = rng.below(size) as usize;
        let len = rng.below(3 * MIB) as usize + 1;
        let end = (at + len).min(contents.len());
        rng.fill(&mut contents[at..end]);
    }
    std::fs::write(&raw, &contents).unwrap();
    ok(
        "qemu-img",
        &["convert", "-f", "raw", "-O", "qcow2", s(&raw), s(&base)],
    );
    for _ in 0..6 {
        let at = (rng.below(size / 512 - 2048) * 512) as usize;
        let len = (rng.below(2047) as usize + 1) * 512;
        let byte = rng.below(256) as u8;
        contents[at..at + len].fill(byte);
    }
    std::fs::write(&raw, &contents).unwrap();
    // Only what differs from the base goes into the top. Not by
    // `qemu-io`: 8.2.2's hangs as it ends, about once in 1000 runs.
    ok(
        "qemu-img",
        &[
            "convert",
            "-f",
            "raw",
            "-O",
            "qcow2",
            "-F",
            "qcow2",
            "-B",
            s(&base),
            s(&raw),
            s(&top),
        ],
    );
    (top, contents)
}

fn convert_onto(from: &Path, b: &Bridge) -> Output {
    run(
        "qemu-img",
        &[
            "convert",
            "-n",
            "--target-is-zero",
            "-f",
            "qcow2",
            "-O",
            "raw",
            s(from),
            &b.uri(),
        ],
    )
}

fn compare(a: &Path, b: &Bridge) -> Option<i32> {
    run(
        "qemu-img",
        &["compare", "-f", "qcow2", "-F", "raw", s(a), &b.uri()],
    )
    .status
    .code()
}

fn round_trip(shape: Shape, seed: u64) {
    let d = tempfile::tempdir().unwrap();
    // Not a multiple of 4 KiB or of a request; the volume is rounded up.
    let size = 20 * MIB + 512;
    let (disk, contents) = linked_disk(d.path(), size, seed);
    let volume = d.path().join("volume.raw");
    let back = serve(d.path(), &volume, size.next_multiple_of(4096), shape);
    let b = Bridge::start(&back.socket, &d.path().join("nbd"), Options::default()).unwrap();
    assert_eq!(b.size(), size.next_multiple_of(4096));

    let o = convert_onto(&disk, &b);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    b.flush().unwrap();
    assert!(*back.control.flushes.lock().unwrap() > 0);
    assert_eq!(compare(&disk, &b), Some(0));
    b.close().unwrap();
    let written = std::fs::read(&volume).unwrap();
    assert!(written[..size as usize] == contents[..], "seed {seed}");
    assert!(written[size as usize..].iter().all(|b| *b == 0));

    // And off it again, read only.
    let back = serve(d.path(), &volume, written.len() as u64, shape);
    let o = Options {
        read_only: true,
        ..Options::default()
    };
    let b = Bridge::start(&back.socket, &d.path().join("nbd"), o).unwrap();
    let copy = d.path().join("copy.raw");
    ok(
        "qemu-img",
        &["convert", "-f", "raw", "-O", "raw", &b.uri(), s(&copy)],
    );
    assert!(std::fs::read(&copy).unwrap() == written);
    assert!(!convert_onto(&disk, &b).status.success());
    b.close().unwrap();
    assert!(std::fs::read(&volume).unwrap() == written);
}

#[test]
fn qemu_img_copies_a_linked_disk_on_and_off_and_compares() {
    round_trip(Shape::default(), 0x5eed_0001);
}

#[test]
fn a_back_end_that_takes_little_at_once_gets_little() {
    let shape = Shape {
        size_max: 4096,
        seg_max: 3,
        zeroes_max_sectors: 8,
    };
    round_trip(shape, 0x5eed_0002);
}

#[test]
fn compare_finds_one_wrong_byte() {
    let d = tempfile::tempdir().unwrap();
    let size = 8 * MIB;
    let (disk, contents) = linked_disk(d.path(), size, 0x5eed_0003);
    let volume = d.path().join("volume.raw");
    std::fs::write(&volume, &contents).unwrap();
    let f = std::fs::File::options().write(true).open(&volume).unwrap();
    f.write_all_at(&[!contents[5_000_001]], 5_000_001).unwrap();
    let back = serve(d.path(), &volume, size, Shape::default());
    let b = Bridge::start(&back.socket, &d.path().join("nbd"), Options::default()).unwrap();
    assert_eq!(compare(&disk, &b), Some(1));
}

/// Both ways with `qemu-storage-daemon`'s vhost-user-blk, which shares no
/// code with the stand-in.
#[test]
fn qemus_own_back_end_works_too() {
    let d = tempfile::tempdir().unwrap();
    let size = 16 * MIB;
    let (disk, contents) = linked_disk(d.path(), size, 0x5eed_0004);
    let volume = d.path().join("volume.raw");
    std::fs::File::create(&volume)
        .unwrap()
        .set_len(size)
        .unwrap();
    let socket = d.path().join("volume.sock");
    let file = format!("driver=file,node-name=f,filename={}", s(&volume));
    let export = format!(
        "type=vhost-user-blk,id=e,node-name=f,writable=on,addr.type=unix,addr.path={}",
        s(&socket)
    );
    let mut daemon = (0..5)
        .find_map(|_| {
            let args = ["--blockdev", &file, "--export", &export];
            let mut daemon = start("qemu-storage-daemon", &args);
            let t = Instant::now();
            while !socket.exists() {
                if daemon.try_wait().unwrap().is_some() {
                    let o = daemon.wait_with_output().unwrap();
                    panic!("{}: {}", o.status, String::from_utf8_lossy(&o.stderr));
                }
                if half_ended(&daemon) {
                    daemon.kill().unwrap();
                    daemon.wait().unwrap();
                    return None;
                }
                assert!(t.elapsed() < LIMIT, "no socket");
                std::thread::sleep(Duration::from_millis(5));
            }
            Some(daemon)
        })
        .expect("half-ended five times");
    let b = Bridge::start(&socket, &d.path().join("nbd"), Options::default()).unwrap();
    let o = convert_onto(&disk, &b);
    let same = compare(&disk, &b);
    let flushed = b.flush();
    let closed = b.close();
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(same, Some(0));
    flushed.unwrap();
    closed.unwrap();
    assert!(std::fs::read(&volume).unwrap() == contents);
}

/// A client of a few lines, for requests `qemu-img` doesn't make.
struct Client(UnixStream);

impl Client {
    fn connect(b: &Bridge) -> Client {
        let path = b.uri().split_once("socket=").unwrap().1.to_string();
        let mut s = UnixStream::connect(path).unwrap();
        s.set_read_timeout(Some(LIMIT)).unwrap();
        let mut hello = [0u8; 18];
        s.read_exact(&mut hello).unwrap();
        // Fixed newstyle, no zeroes; then the export by its empty name.
        s.write_all(&3u32.to_be_bytes()).unwrap();
        s.write_all(b"IHAVEOPT").unwrap();
        s.write_all(&1u32.to_be_bytes()).unwrap();
        s.write_all(&0u32.to_be_bytes()).unwrap();
        let mut export = [0u8; 10];
        s.read_exact(&mut export).unwrap();
        assert_eq!(export[..8], b.size().to_be_bytes());
        Client(s)
    }

    fn send(&mut self, kind: u16, cookie: u64, off: u64, len: u32, data: &[u8]) {
        let mut m = 0x2560_9513u32.to_be_bytes().to_vec();
        m.extend([0, 0]);
        m.extend(kind.to_be_bytes());
        m.extend(cookie.to_be_bytes());
        m.extend(off.to_be_bytes());
        m.extend(len.to_be_bytes());
        m.extend(data);
        self.0.write_all(&m).unwrap();
    }

    /// An answer's error and cookie.
    fn answer(&mut self) -> (u32, u64) {
        let mut h = [0u8; 16];
        self.0.read_exact(&mut h).unwrap();
        assert_eq!(h[..4], 0x6744_6698u32.to_be_bytes());
        (
            u32::from_be_bytes(h[4..8].try_into().unwrap()),
            u64::from_be_bytes(h[8..].try_into().unwrap()),
        )
    }

    fn call(&mut self, kind: u16, off: u64, len: u32, data: &[u8]) -> Result<Vec<u8>, u32> {
        self.send(kind, 7, off, len, data);
        match self.answer() {
            (0, 7) => {
                let mut b = vec![0u8; if kind == 0 { len as usize } else { 0 }];
                self.0.read_exact(&mut b).unwrap();
                Ok(b)
            }
            (e, 7) => Err(e),
            (_, c) => panic!("an answer to {c}"),
        }
    }
}

const READ: u16 = 0;
const WRITE: u16 = 1;
const FLUSH: u16 = 3;
const ZERO: u16 = 6;

/// Four clients at once, each in its own part of the volume, more
/// requests than there are slots, all checked against a model.
#[test]
fn random_requests_against_a_model() {
    let d = tempfile::tempdir().unwrap();
    let part = 8 * MIB;
    let volume = d.path().join("volume.raw");
    let shape = Shape {
        zeroes_max_sectors: 2048,
        ..Shape::default()
    };
    let back = serve(d.path(), &volume, 4 * part, shape);
    let b = Bridge::start(&back.socket, &d.path().join("nbd"), Options::default()).unwrap();
    let models: Vec<Vec<u8>> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..4u64)
            .map(|i| {
                let b = &b;
                scope.spawn(move || {
                    let mut rng = Rng(0x5eed_1000 + i);
                    let mut c = Client::connect(b);
                    let mut model = vec![0u8; part as usize];
                    for step in 0..300 {
                        let at = rng.below(part / 512);
                        let most = (part / 512 - at).min(4096);
                        let len = match rng.below(3) {
                            0 => 1 + rng.below(most.min(9)),
                            _ => 1 + rng.below(most),
                        };
                        let (off, len) = (at * 512, len * 512);
                        let range = off as usize..(off + len) as usize;
                        let on = i * part + off;
                        match rng.below(8) {
                            0..3 => {
                                rng.fill(&mut model[range.clone()]);
                                c.call(WRITE, on, len as u32, &model[range]).unwrap();
                            }
                            3 => {
                                model[range].fill(0);
                                c.call(ZERO, on, len as u32, &[]).unwrap();
                            }
                            4 => {
                                c.call(FLUSH, 0, 0, &[]).unwrap();
                            }
                            _ => {
                                let got = c.call(READ, on, len as u32, &[]).unwrap();
                                assert!(got == model[range], "client {i}, step {step}");
                            }
                        }
                    }
                    model
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    b.close().unwrap();
    assert!(std::fs::read(&volume).unwrap() == models.concat());
}

#[test]
fn requests_that_make_no_sense_are_refused_and_change_nothing() {
    let d = tempfile::tempdir().unwrap();
    let volume = d.path().join("volume.raw");
    let back = serve(d.path(), &volume, MIB, Shape::default());
    let b = Bridge::start(&back.socket, &d.path().join("nbd"), Options::default()).unwrap();
    let mut c = Client::connect(&b);
    const EINVAL: u32 = 22;
    const ENOSPC: u32 = 28;
    assert_eq!(c.call(WRITE, 100, 512, &[1; 512]), Err(EINVAL));
    assert_eq!(c.call(WRITE, 0, 100, &[1; 100]), Err(EINVAL));
    assert_eq!(c.call(READ, 0, 511, &[]), Err(EINVAL));
    assert_eq!(c.call(READ, MIB - 512, 1024, &[]), Err(EINVAL));
    assert_eq!(c.call(READ, u64::MAX - 511, 512, &[]), Err(EINVAL));
    assert_eq!(c.call(READ, 0, u32::MAX, &[]), Err(EINVAL));
    assert_eq!(c.call(WRITE, MIB, 512, &[1; 512]), Err(ENOSPC));
    assert_eq!(c.call(ZERO, MIB - 512, 1024, &[]), Err(ENOSPC));
    assert_eq!(c.call(4, 0, 512, &[]), Err(EINVAL)); // trim, not offered
    // Still in step, and nothing was written.
    assert_eq!(c.call(READ, 0, 0, &[]), Ok(vec![]));
    assert_eq!(c.call(READ, 0, MIB as u32, &[]), Ok(vec![0; MIB as usize]));
    drop(c);
    b.close().unwrap();
}

/// What a copy and the bridge say when the back end goes wrong part way.
fn part_way(
    fault: Fault,
    options: Options,
) -> (Output, Bridge, standin::StandIn, tempfile::TempDir) {
    let d = tempfile::tempdir().unwrap();
    let (disk, _) = linked_disk(d.path(), 32 * MIB, 0x5eed_0005);
    let volume = d.path().join("volume.raw");
    let back = serve(d.path(), &volume, 32 * MIB, Shape::default());
    back.control.fault(5, fault);
    let b = Bridge::start(&back.socket, &d.path().join("nbd"), options).unwrap();
    let o = convert_onto(&disk, &b);
    (o, b, back, d)
}

#[test]
fn a_back_end_that_goes_away_is_an_error_not_a_hang() {
    let (o, b, _back, _d) = part_way(Fault::Leave, Options::default());
    assert!(!o.status.success());
    let why = b.failure().unwrap();
    assert!(why.contains("closed the connection"), "{why}");
    assert!(matches!(b.flush(), Err(Error::Flush(_))));
    // What it had taken may still be written.
    assert!(matches!(b.close(), Err(Error::Close(_))));
}

#[test]
fn a_back_end_that_stops_answering_is_given_up() {
    let t = Instant::now();
    let options = Options {
        stall: Duration::from_secs(1),
        ..Options::default()
    };
    let (o, b, _back, _d) = part_way(Fault::Hold, options);
    assert!(!o.status.success());
    let why = b.failure().unwrap();
    assert!(why.contains("unanswered"), "{why}");
    let why = b.close().unwrap_err().to_string();
    assert!(why.contains("requests unanswered"), "{why}");
    assert!(t.elapsed() < LIMIT);
}

#[test]
fn an_answer_to_nothing_ends_the_volume() {
    let (o, b, _back, _d) = part_way(Fault::WrongAnswer, Options::default());
    assert!(!o.status.success());
    let why = b.failure().unwrap();
    assert!(why.contains("wasn't given"), "{why}");
}

#[test]
fn one_failed_request_fails_alone() {
    let d = tempfile::tempdir().unwrap();
    let volume = d.path().join("volume.raw");
    let back = serve(d.path(), &volume, 4 * MIB, Shape::default());
    let b = Bridge::start(&back.socket, &d.path().join("nbd"), Options::default()).unwrap();
    let mut c = Client::connect(&b);
    const EIO: u32 = 5;
    for (kind, data) in [(READ, &[][..]), (WRITE, &[7; 2 << 20][..]), (ZERO, &[][..])] {
        // The second of a request's two parts for a read and a write.
        back.control.fault((kind != ZERO) as u64, Fault::IoError);
        assert_eq!(c.call(kind, 0, 2 << 20, data), Err(EIO));
        assert_eq!(b.failure(), None);
    }
    b.flush().unwrap();
    c.call(WRITE, 0, 512, &[9; 512]).unwrap();
    assert_eq!(c.call(READ, 0, 512, &[]), Ok(vec![9; 512]));
    b.close().unwrap();
}

#[test]
fn closing_in_the_middle_ends_the_copy_and_every_write() {
    let d = tempfile::tempdir().unwrap();
    let size = 256 * MIB;
    let raw = d.path().join("big.raw");
    let mut contents = vec![0u8; size as usize];
    Rng(0x5eed_0006).fill(&mut contents);
    std::fs::write(&raw, &contents).unwrap();
    let volume = d.path().join("volume.raw");
    let back = serve(d.path(), &volume, size, Shape::default());
    let b = Bridge::start(&back.socket, &d.path().join("nbd"), Options::default()).unwrap();
    let uri = b.uri();
    let copy = start(
        "qemu-img",
        &["convert", "-n", "-f", "raw", "-O", "raw", s(&raw), &uri],
    );
    let t = Instant::now();
    while *back.control.served.lock().unwrap() < 20 {
        assert!(t.elapsed() < LIMIT);
        std::thread::sleep(Duration::from_millis(1));
    }
    b.close().unwrap();
    let served = *back.control.served.lock().unwrap();
    assert!(served < size / MIB, "the copy was over already");
    assert!(finish("the copy", copy).is_none_or(|o| !o.status.success()));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(*back.control.served.lock().unwrap(), served);
    assert!(!d.path().join("nbd").exists());
}

#[test]
fn only_the_owner_can_open_the_socket() {
    let d = tempfile::tempdir().unwrap();
    let volume = d.path().join("volume.raw");
    let dir = d.path().join("nbd, 100%");
    let open = |dir: &Path| {
        let back = serve(d.path(), &volume, MIB, Shape::default());
        Bridge::start(&back.socket, dir, Options::default())
    };
    let b = open(&dir).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&dir.join("nbd.sock")), 0o600);
    // A name qemu-img must be given escaped.
    ok("qemu-img", &["info", &b.uri()]);
    b.close().unwrap();

    // A directory others can open, or a link to one, is refused.
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
    assert!(matches!(open(&dir), Err(Error::Socket { .. })));
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let link = d.path().join("link");
    symlink(&dir, &link).unwrap();
    assert!(matches!(open(&link), Err(Error::Socket { .. })));

    // What a crash left behind is replaced.
    drop(UnixListener::bind(dir.join("nbd.sock")).unwrap());
    open(&dir).unwrap().close().unwrap();
}

#[test]
fn a_volume_that_cant_be_opened_is_an_error() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("nbd");
    let open = |p: &Path| Bridge::start(p, &dir, Options::default()).map(|_| ());
    let none = d.path().join("none.sock");
    assert!(matches!(open(&none), Err(Error::Volume { .. })));

    // One that takes the connection and says nothing.
    let silent = d.path().join("silent.sock");
    let _l = UnixListener::bind(&silent).unwrap();
    let t = Instant::now();
    let why = open(&silent).unwrap_err().to_string();
    assert!(why.contains("no answer in 10 s"), "{why}");
    assert!(t.elapsed() < Duration::from_secs(20));
}

/// On a real `hyperstor-vhost`: the socket it gave for an attached
/// scratch volume. **Everything on the volume is overwritten.**
///
/// ```text
/// GLIDEX_TEST_SCRATCH_VOLUME=<socket> cargo test -p glidex-volume-nbd \
///     --test bridge -- --ignored real_volume
/// ```
#[test]
#[ignore = "needs an attached scratch volume, which it overwrites"]
fn a_real_volume_takes_a_copy_and_gives_it_back() {
    let socket = PathBuf::from(
        std::env::var_os("GLIDEX_TEST_SCRATCH_VOLUME").expect("GLIDEX_TEST_SCRATCH_VOLUME"),
    );
    let d = tempfile::tempdir().unwrap();
    let b = Bridge::start(&socket, &d.path().join("nbd"), Options::default()).unwrap();
    let size = b.size().min(256 * MIB);
    let (disk, contents) = linked_disk(d.path(), size, 0x5eed_0007);
    // It may not be blank: zeros are written too.
    let t = Instant::now();
    ok(
        "qemu-img",
        &[
            "convert",
            "-n",
            "-f",
            "qcow2",
            "-O",
            "raw",
            s(&disk),
            &b.uri(),
        ],
    );
    b.flush().unwrap();
    println!("onto: {size} bytes in {:?}", t.elapsed());
    let t = Instant::now();
    let copy = d.path().join("copy.raw");
    ok(
        "qemu-img",
        &["convert", "-f", "raw", "-O", "raw", &b.uri(), s(&copy)],
    );
    println!("off: {} bytes in {:?}", b.size(), t.elapsed());
    b.close().unwrap();
    assert!(std::fs::read(&copy).unwrap()[..size as usize] == contents[..]);
}
