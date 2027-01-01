//! The freeze around a checkpoint (spec/33-agent-sandboxes.md D29).
//!
//! The host asks (`freeze`, in an answer to `wait`) just before it pauses
//! the VM: each mounted, writable local filesystem is flushed and frozen
//! (`FIFREEZE`, the root last), and the agent reports it. Once the VM runs
//! again the host says `thaw`. Whatever happens, the agent thaws by itself
//! `SELF_THAW` after freezing, so a lost answer never leaves the guest's
//! disks stuck. A fork wakes up frozen, as its parent was: its hook thaws
//! first.
//!
//! Nothing is held open on a frozen filesystem: each mount point is opened
//! for its ioctl and closed again.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long the guest's filesystems stay frozen at most (D29).
pub const SELF_THAW: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 30_000 });

/// `FIFREEZE` and `FITHAW` (linux/fs.h: `_IOWR('X', 119, int)` and
/// `_IOWR('X', 120, int)`), the same on x86_64 and aarch64.
const FIFREEZE: libc::c_ulong = 0xC004_5877;
const FITHAW: libc::c_ulong = 0xC004_5878;

/// The filesystems frozen: on the guest's own block devices, and able to.
const LOCAL: &[&str] = &["ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs"];

/// Freezing and thawing one filesystem, by a path on it.
pub trait Fs: Send + Sync {
    fn freeze(&self, at: &Path) -> std::io::Result<()>;
    fn thaw(&self, at: &Path) -> std::io::Result<()>;
}

/// The kernel's `FIFREEZE` and `FITHAW`.
pub struct Kernel;

fn ioctl(at: &Path, req: libc::c_ulong) -> std::io::Result<()> {
    let f = File::open(at)?;
    let mut arg: libc::c_int = 0;
    // SAFETY: FIFREEZE and FITHAW take an int argument, which outlives
    // the call, on a descriptor `f` owns.
    let r = unsafe { libc::ioctl(f.as_raw_fd(), req as _, &mut arg) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

impl Fs for Kernel {
    fn freeze(&self, at: &Path) -> std::io::Result<()> {
        ioctl(at, FIFREEZE)
    }
    fn thaw(&self, at: &Path) -> std::io::Result<()> {
        ioctl(at, FITHAW)
    }
}

/// One mount point per filesystem to freeze, in the order to freeze them:
/// as `/proc/self/mountinfo` lists them, the root last.
pub fn mounts(mountinfo: &str) -> Vec<PathBuf> {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for line in mountinfo.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        let Some(dash) = f.iter().position(|x| *x == "-") else {
            continue;
        };
        if dash < 6 || f.len() < dash + 4 {
            continue;
        }
        let (dev, at, opts) = (f[2], unescape(f[4]), f[5]);
        let (kind, sopts) = (f[dash + 1], f[dash + 3]);
        let rw = |o: &str| o.split(',').any(|x| x == "rw");
        if !LOCAL.contains(&kind) || !rw(opts) || !rw(sopts) {
            continue;
        }
        // One path per filesystem (a bind mount shows it again), the root
        // if it is one of them.
        match found.iter_mut().find(|(d, _)| d == dev) {
            Some((_, p)) if at == Path::new("/") => *p = at,
            Some(_) => {}
            None => found.push((dev.to_string(), at)),
        }
    }
    let (mut rest, root): (Vec<_>, Vec<_>) = found
        .into_iter()
        .map(|(_, p)| p)
        .partition(|p| p != Path::new("/"));
    rest.extend(root);
    rest
}

/// mountinfo's octal escapes (`\040` for a space).
fn unescape(s: &str) -> PathBuf {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let oct = b
            .get(i + 1..i + 4)
            .filter(|d| d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match (b[i], oct) {
            (b'\\', Some(d)) => {
                out.push(d.iter().fold(0u8, |n, c| n.wrapping_mul(8) + (c - b'0')));
                i += 4;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

#[derive(Default)]
struct State {
    /// The checkpoint frozen for, and the filesystems frozen.
    frozen: Option<(String, Vec<PathBuf>)>,
    /// Counts freezes, so a self-thaw leaves a later one alone.
    freezes: u64,
}

/// The guest's filesystems, frozen or not.
pub struct Freezer {
    fs: Arc<dyn Fs>,
    mountinfo: PathBuf,
    state: Arc<Mutex<State>>,
}

impl Freezer {
    pub fn new(fs: Arc<dyn Fs>, mountinfo: PathBuf) -> Self {
        Freezer {
            fs,
            mountinfo,
            state: Arc::default(),
        }
    }

    /// Freeze the guest's filesystems for `checkpoint`, how many; on a
    /// failure none stays frozen.
    pub fn freeze(&self, checkpoint: &str) -> Result<usize, String> {
        let text = std::fs::read_to_string(&self.mountinfo)
            .map_err(|e| format!("{}: {e}", self.mountinfo.display()))?;
        let mut st = lock(&self.state);
        if let Some((old, done)) = st.frozen.take() {
            eprintln!("glidex-agent: freeze: still frozen for {old}; thawing first");
            thaw_all(&*self.fs, &done);
        }
        let mut done = Vec::new();
        for at in mounts(&text) {
            if let Err(e) = self.fs.freeze(&at) {
                thaw_all(&*self.fs, &done);
                return Err(format!("{}: {e}", at.display()));
            }
            done.push(at);
        }
        let n = done.len();
        st.frozen = Some((checkpoint.to_string(), done));
        st.freezes += 1;
        let (state, fs, this) = (self.state.clone(), self.fs.clone(), st.freezes);
        std::thread::spawn(move || {
            std::thread::sleep(SELF_THAW);
            let mut st = lock(&state);
            if st.freezes == this
                && let Some((c, done)) = st.frozen.take()
            {
                eprintln!(
                    "glidex-agent: thaw: no thaw from the host within {}s of the freeze for {c}; thawing",
                    SELF_THAW.as_secs()
                );
                thaw_all(&*fs, &done);
            }
        });
        Ok(n)
    }

    /// Thaw what is frozen: the checkpoint it was for and how many.
    pub fn thaw(&self) -> Option<(String, usize)> {
        let (c, done) = lock(&self.state).frozen.take()?;
        thaw_all(&*self.fs, &done);
        Some((c, done.len()))
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Thaw in the reverse order, the root first, each whatever the others do.
fn thaw_all(fs: &dyn Fs, done: &[PathBuf]) {
    for at in done.iter().rev() {
        if let Err(e) = fs.thaw(at) {
            eprintln!("glidex-agent: thaw: {}: {e}", at.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTINFO: &str = "\
22 1 252:1 / / rw,relatime shared:1 - ext4 /dev/vda1 rw
23 22 0:5 / /dev rw,nosuid shared:2 - devtmpfs udev rw,size=1g
24 22 0:22 / /run rw,nosuid,nodev shared:5 - tmpfs tmpfs rw
30 22 252:15 / /boot/efi rw,relatime shared:9 - vfat /dev/vda15 rw
31 22 252:16 / /data rw,noatime shared:10 - xfs /dev/vdb rw,attr2
32 22 252:16 /sub /srv/my\\040data rw,noatime shared:10 - xfs /dev/vdb rw,attr2
33 22 252:17 / /mnt/ro ro,relatime shared:11 - ext4 /dev/vdc ro
34 22 252:18 / /mnt/seed rw,relatime shared:12 - iso9660 /dev/vdd ro
35 22 252:19 / /var/lib rw,relatime shared:13 - btrfs /dev/vde rw,space_cache=v2
";

    #[test]
    fn writable_local_filesystems_are_frozen_once_the_root_last() {
        assert_eq!(
            mounts(MOUNTINFO),
            ["/data", "/var/lib", "/"].map(PathBuf::from)
        );
        // A bind mount of the root's device: the root itself is frozen,
        // last.
        let bind = "40 1 8:1 /x /x rw - ext4 /dev/sda1 rw\n41 1 8:1 / / rw - ext4 /dev/sda1 rw\n42 1 8:2 / /b rw - ext4 /dev/sda2 rw\n";
        assert_eq!(mounts(bind), ["/b", "/"].map(PathBuf::from));
        assert_eq!(unescape("/srv/my\\040data"), PathBuf::from("/srv/my data"));
        assert_eq!(unescape("/a\\b"), PathBuf::from("/a\\b"));
    }

    /// What was frozen and thawed, in order; fails freezing `fail`.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
        fail: Option<PathBuf>,
    }

    impl Fs for Fake {
        fn freeze(&self, at: &Path) -> std::io::Result<()> {
            if self.fail.as_deref() == Some(at) {
                return Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP));
            }
            lock(&self.calls).push(format!("freeze {}", at.display()));
            Ok(())
        }
        fn thaw(&self, at: &Path) -> std::io::Result<()> {
            lock(&self.calls).push(format!("thaw {}", at.display()));
            Ok(())
        }
    }

    fn freezer(fake: Arc<Fake>, name: &str) -> (Freezer, PathBuf) {
        let p = std::env::temp_dir().join(format!(
            "glidex-agent-mountinfo-{name}-{}",
            std::process::id()
        ));
        std::fs::write(&p, MOUNTINFO).unwrap();
        (Freezer::new(fake, p.clone()), p)
    }

    #[test]
    fn a_freeze_is_thawed_by_the_host_or_by_itself() {
        let fake = Arc::new(Fake::default());
        let (f, p) = freezer(fake.clone(), "thaw");
        assert_eq!(f.freeze("c1"), Ok(3));
        assert_eq!(f.thaw(), Some(("c1".into(), 3)));
        assert_eq!(f.thaw(), None, "nothing left frozen");
        assert_eq!(
            *lock(&fake.calls),
            [
                "freeze /data",
                "freeze /var/lib",
                "freeze /",
                "thaw /",
                "thaw /var/lib",
                "thaw /data"
            ]
        );

        // No thaw from the host: thawed all the same, once.
        lock(&fake.calls).clear();
        assert_eq!(f.freeze("c2"), Ok(3));
        std::thread::sleep(SELF_THAW * 3);
        assert_eq!(f.thaw(), None);
        assert_eq!(lock(&fake.calls).len(), 6);

        // A later freeze isn't thawed by an earlier one's timer, and a
        // freeze while frozen thaws first.
        lock(&fake.calls).clear();
        assert_eq!(f.freeze("c3"), Ok(3));
        assert_eq!(f.freeze("c4"), Ok(3));
        assert_eq!(lock(&fake.calls).len(), 9);
        assert_eq!(f.thaw(), Some(("c4".into(), 3)));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_filesystem_that_wont_freeze_leaves_none_frozen() {
        let fake = Arc::new(Fake {
            fail: Some(PathBuf::from("/")),
            ..Default::default()
        });
        let (f, p) = freezer(fake.clone(), "fail");
        let e = f.freeze("c1").unwrap_err();
        assert!(e.starts_with("/: "), "{e}");
        assert_eq!(f.thaw(), None);
        assert_eq!(
            *lock(&fake.calls),
            [
                "freeze /data",
                "freeze /var/lib",
                "thaw /var/lib",
                "thaw /data"
            ]
        );
        let _ = std::fs::remove_file(p);
    }
}
