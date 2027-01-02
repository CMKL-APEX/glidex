//! Thin wrappers around the host disk tools (`qemu-img`, `qemu-io`,
//! `sgdisk`, `growpart`, `cp`), plus image format detection.
//!
//! Every call is a `Command` with an explicit argv, never a shell string.
//! All functions block; callers run them on `spawn_blocking`.

use super::ImageError;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Format of a managed disk or image file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DiskFormat {
    #[default]
    Qcow2,
    Raw,
}

impl DiskFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            DiskFormat::Qcow2 => "qcow2",
            DiskFormat::Raw => "raw",
        }
    }

    pub fn extension(&self) -> &'static str {
        match self {
            DiskFormat::Qcow2 => "qcow2",
            DiskFormat::Raw => "raw",
        }
    }
}

/// Disk image formats a hypervisor can open; names match Cloud-Hypervisor's
/// `ImageType` API enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ImageType {
    FixedVhd,
    Qcow2,
    Raw,
    Vhdx,
}

impl ImageType {
    /// QEMU's `-drive format=` name.
    pub fn qemu_format(&self) -> &'static str {
        match self {
            ImageType::FixedVhd => "vpc",
            ImageType::Qcow2 => "qcow2",
            ImageType::Raw => "raw",
            ImageType::Vhdx => "vhdx",
        }
    }
}

impl From<DiskFormat> for ImageType {
    fn from(f: DiskFormat) -> Self {
        match f {
            DiskFormat::Qcow2 => ImageType::Qcow2,
            DiskFormat::Raw => ImageType::Raw,
        }
    }
}

/// Identify a disk image by the same magic bytes CH's own probe used.
/// Anything without a recognised header is a raw image.
///
/// Only for user-supplied paths: managed disks carry their format in the
/// database and are never probed, so a guest that writes a qcow2 header
/// into a raw disk cannot change how it is opened next time.
pub fn detect_image_type(path: &str) -> Option<ImageType> {
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 8];
    let n = file.read(&mut header).ok()?;
    if n >= 4 && header[..4] == *b"QFI\xfb" {
        return Some(ImageType::Qcow2);
    }
    if n == 8 && header == *b"vhdxfile" {
        return Some(ImageType::Vhdx);
    }
    // VHD keeps a 512-byte footer at the end: "conectix" cookie, then the
    // big-endian disk type at offset 60 (2 = fixed, the only kind CH runs).
    let mut footer = [0u8; 512];
    if file.seek(SeekFrom::End(-512)).is_ok()
        && file.read_exact(&mut footer).is_ok()
        && footer[..8] == *b"conectix"
        && footer[60..64] == 2u32.to_be_bytes()
    {
        return Some(ImageType::FixedVhd);
    }
    Some(ImageType::Raw)
}

/// A host tool and the package that provides it, per package manager.
#[derive(Debug, Clone, Copy)]
pub struct Tool {
    pub name: &'static str,
    /// apt / dnf / pacman package names.
    pub packages: (&'static str, &'static str, &'static str),
}

pub const QEMU_IMG: Tool = Tool {
    name: "qemu-img",
    packages: ("qemu-utils", "qemu-img", "qemu-img"),
};
pub const QEMU_IO: Tool = Tool {
    name: "qemu-io",
    packages: ("qemu-utils", "qemu-img", "qemu-img"),
};
pub const SGDISK: Tool = Tool {
    name: "sgdisk",
    packages: ("gdisk", "gdisk", "gptfdisk"),
};
pub const GROWPART: Tool = Tool {
    name: "growpart",
    packages: (
        "cloud-guest-utils",
        "cloud-utils-growpart",
        "cloud-guest-utils",
    ),
};
pub const CP: Tool = Tool {
    name: "cp",
    packages: ("coreutils", "coreutils", "coreutils"),
};

pub const ALL_TOOLS: &[Tool] = &[QEMU_IMG, QEMU_IO, SGDISK, GROWPART];

impl Tool {
    /// Absolute path of the tool on `PATH` (plus the sbin dirs, where
    /// `sgdisk` lives on some distros but which are not on every user's PATH).
    pub fn find(&self) -> Option<PathBuf> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&path)
            .chain(["/usr/local/sbin", "/usr/sbin", "/sbin"].map(PathBuf::from))
            .map(|dir| dir.join(self.name))
            .find(|p| is_executable(p))
    }

    pub fn require(&self) -> Result<PathBuf, ImageError> {
        self.find().ok_or_else(|| ImageError::ToolMissing {
            tool: self.name.to_string(),
            package: format!(
                "{} (apt) / {} (dnf) / {} (pacman)",
                self.packages.0, self.packages.1, self.packages.2
            ),
        })
    }

    pub fn available(&self) -> bool {
        self.find().is_some()
    }

    fn command(&self) -> Result<Command, ImageError> {
        let mut cmd = Command::new(self.require()?);
        // Tool output is parsed in places; keep it in English.
        cmd.env("LC_ALL", "C");
        Ok(cmd)
    }
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// A stop that a long run of tools can be asked for from another thread: a
/// disk move's cancel (spec/34-operations.md D26). While [`stoppable`] has
/// it in force on a thread, each tool that thread runs is killed once it is
/// asked, and no new one starts.
#[derive(Debug, Clone, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn ask(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn asked(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

thread_local! {
    static STOP: RefCell<Option<Stop>> = const { RefCell::new(None) };
}

/// How often a stoppable tool's run looks at its stop.
const STOP_LOOK: Duration = Duration::from_millis(100);

/// Runs `f` with `stop` in force on this thread (see [`Stop`]).
pub fn stoppable<T>(stop: &Stop, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Stop>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let before = self.0.take();
            STOP.with(|s| *s.borrow_mut() = before);
        }
    }
    let _restore = Restore(STOP.with(|s| s.borrow_mut().replace(stop.clone())));
    f()
}

/// How long a tool may stay half-ended, its main thread gone but the
/// process not, before it is killed. A normal exit takes milliseconds.
const LINGER_LIMIT: Duration = Duration::from_secs(2);

/// How many times a tool that keeps half-ending is run in all. Two in a row
/// has been seen on a busy machine (#1034).
const TOOL_RUNS: u32 = 5;

/// The pause before a half-ended tool's second run; it doubles before each
/// later one, in case what made the tool crash is the load of the moment.
const RERUN_PAUSE: Duration = Duration::from_millis(100);

/// Run a command and turn a non-zero exit into `ImageError::Tool`; under a
/// [`Stop`], `ImageError::Stopped` once it is asked.
///
/// A tool that half-ends is killed and run again, [`TOOL_RUNS`] times in
/// all. `qemu-img` sometimes dies of a crash in its main thread while
/// another of its threads lives on (#782). The process then never exits,
/// and that thread keeps its output pipes open. Waiting for it, or for the
/// end of its output, would block for ever. Every tool run here can be run
/// again with the same result.
fn run(tool: &Tool, mut cmd: Command) -> Result<Output, ImageError> {
    run_named(tool.name, &mut cmd, None)
}

/// Told how far a tool is, as a share of its work from 0 to 1. A run that
/// is made again starts again from 0.
pub type Progress = Arc<dyn Fn(f64) + Send + Sync>;

/// [`run`], for a command line built elsewhere (the tests' own `qemu-img`
/// and `sgdisk` calls), named by its program.
pub fn run_command(cmd: &mut Command) -> Result<Output, ImageError> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    run_named(&name, cmd, None)
}

fn run_named(
    name: &str,
    cmd: &mut Command,
    progress: Option<&Progress>,
) -> Result<Output, ImageError> {
    let stop = STOP.with(|s| s.borrow().clone()).unwrap_or_default();
    let mut pause = RERUN_PAUSE;
    let mut attempt = 1;
    let out = loop {
        if let Some(out) = run_once(name, cmd, &stop, progress)? {
            break out;
        }
        tracing::warn!(
            tool = name,
            attempt,
            of = TOOL_RUNS,
            "the tool's main thread ended but the tool did not; killed it"
        );
        if attempt == TOOL_RUNS {
            return Err(ImageError::Tool {
                tool: name.to_string(),
                stderr: format!(
                    "its main thread ended without the tool exiting, {TOOL_RUNS} times in a row; \
                     killed"
                ),
            });
        }
        // Once a stop is asked, the next run_once says so without a run.
        let until = Instant::now() + pause;
        while !stop.asked() && Instant::now() < until {
            std::thread::sleep(STOP_LOOK.min(until.saturating_duration_since(Instant::now())));
        }
        pause *= 2;
        attempt += 1;
    };
    if !out.status.success() {
        return Err(failure(name, &out));
    }
    Ok(out)
}

/// One run of `cmd`, waited for in steps: killed when `stop` is asked
/// (`ImageError::Stopped`), or when it half-ends (`None`, see [`run`]).
/// Its output is read on threads of their own, so a child that writes much
/// never blocks on a full pipe.
fn run_once(
    name: &str,
    cmd: &mut Command,
    stop: &Stop,
    progress: Option<&Progress>,
) -> Result<Option<Output>, ImageError> {
    let stopped = || ImageError::Stopped(format!("{name} was stopped"));
    if stop.asked() {
        return Err(stopped());
    }
    let io = |e: std::io::Error| ImageError::Io(format!("{name}: {e}"));
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(io)?;
    let drain = |p: Option<Box<dyn Read + Send>>, progress: Option<Progress>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let Some(mut p) = p else { return b };
            let Some(progress) = progress else {
                let _ = p.read_to_end(&mut b);
                return b;
            };
            let mut part = [0u8; 4096];
            while let Ok(n) = p.read(&mut part)
                && n > 0
            {
                b.extend_from_slice(&part[..n]);
                if let Some(share) = last_progress(&b) {
                    progress(share);
                }
                // What it has said of its progress is done with.
                if let Some(i) = b.iter().rposition(|c| *c == b'\r') {
                    b.drain(..=i);
                }
            }
            b
        })
    };
    let out = drain(
        child.stdout.take().map(|p| Box::new(p) as _),
        progress.cloned(),
    );
    let err = drain(child.stderr.take().map(|p| Box::new(p) as _), None);
    // Short naps first: most tools end in milliseconds.
    let mut nap = Duration::from_millis(1);
    let mut half_ended_at = None;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(io)? {
            break s;
        }
        let half_ended = main_thread_ended(child.id())
            && half_ended_at.get_or_insert_with(Instant::now).elapsed() >= LINGER_LIMIT;
        if stop.asked() || half_ended {
            let _ = child.kill();
            let _ = child.wait();
            let _ = (out.join(), err.join());
            return if half_ended { Ok(None) } else { Err(stopped()) };
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(STOP_LOOK);
    };
    Ok(Some(Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    }))
}

/// The last whole `(12.34/100%)` of what `qemu-img -p` has written, as a
/// share from 0 to 1: it ends each with a carriage return.
fn last_progress(out: &[u8]) -> Option<f64> {
    let end = out.iter().rposition(|c| *c == b'\r')?;
    let line = std::str::from_utf8(&out[..end]).ok()?;
    let line = line.rsplit('\r').next()?;
    let (_, rest) = line.rsplit_once('(')?;
    let share: f64 = rest.strip_suffix("/100%)")?.parse().ok()?;
    (0.0..=100.0).contains(&share).then_some(share / 100.0)
}

/// Whether child `pid`'s main thread has ended (it is a zombie) though the
/// child, not yet reaped by us, has not: another of its threads lives on.
fn main_thread_ended(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            // `pid (comm) state …`; comm may hold spaces and parentheses.
            let rest = &s[s.rfind(')')? + 1..];
            rest.split_whitespace().next().map(|st| st == "Z")
        })
        .unwrap_or(false)
}

pub fn tool_failure(tool: &Tool, out: &Output) -> ImageError {
    failure(tool.name, out)
}

fn failure(name: &str, out: &Output) -> ImageError {
    let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if msg.is_empty() {
        msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
    }
    ImageError::Tool {
        tool: name.to_string(),
        stderr: msg,
    }
}

/// The parts of `qemu-img info --output=json` glidex uses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImgInfo {
    pub format: String,
    #[serde(rename = "virtual-size")]
    pub virtual_size: u64,
    #[serde(rename = "actual-size", default)]
    pub actual_size: u64,
    #[serde(
        rename = "backing-filename",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub backing_filename: Option<String>,
    #[serde(
        rename = "backing-filename-format",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub backing_format: Option<String>,
    /// The format's own details; for qcow2, `data.data-file` names an
    /// external data file (see [`ImgInfo::data_file`]). Read only: not
    /// part of what the API shows of a disk.
    #[serde(rename = "format-specific", default, skip_serializing)]
    pub format_specific: Option<serde_json::Value>,
    /// The image is encrypted (qcow2 or LUKS): glidex refuses those
    /// downloads (spec/36-image-service.md I5). Read only, like
    /// `format_specific`.
    #[serde(default, skip_serializing)]
    pub encrypted: bool,
}

impl ImgInfo {
    /// A qcow2 image's external data file: like a backing file, a path on
    /// the host that QEMU opens and reads the guest's data from.
    pub fn data_file(&self) -> Option<&str> {
        self.format_specific.as_ref()?["data"]["data-file"].as_str()
    }
}

/// `qemu-img info`. `format: None` lets qemu-img probe, which is only done
/// for downloads being verified; the backing chain is never opened.
pub fn info(path: &Path, format: Option<DiskFormat>) -> Result<ImgInfo, ImageError> {
    let mut cmd = QEMU_IMG.command()?;
    cmd.arg("info").arg("--output=json").arg("-U");
    if let Some(f) = format {
        cmd.arg("-f").arg(f.as_str());
    }
    cmd.arg(path);
    let out = run(&QEMU_IMG, cmd)?;
    serde_json::from_slice(&out.stdout)
        .map_err(|e| ImageError::Io(format!("qemu-img info output: {}", e)))
}

/// `qemu-img create`, optionally as an overlay on a qcow2 backing file.
pub fn create(
    path: &Path,
    format: DiskFormat,
    size_bytes: u64,
    backing: Option<&Path>,
) -> Result<(), ImageError> {
    let mut cmd = QEMU_IMG.command()?;
    cmd.arg("create").arg("-q").arg("-f").arg(format.as_str());
    if let Some(b) = backing {
        cmd.arg("-b").arg(b).arg("-F").arg("qcow2");
    }
    cmd.arg(path).arg(size_bytes.to_string());
    run(&QEMU_IMG, cmd).map(|_| ())
}

/// `qemu-img convert` (sparse output, no backing file in the result).
pub fn convert(
    src: &Path,
    src_format: DiskFormat,
    dst: &Path,
    dst_format: DiskFormat,
) -> Result<(), ImageError> {
    let mut cmd = QEMU_IMG.command()?;
    cmd.arg("convert")
        .arg("-q")
        .arg("-f")
        .arg(src_format.as_str())
        .arg("-O")
        .arg(dst_format.as_str())
        .arg(src)
        .arg(dst);
    run(&QEMU_IMG, cmd).map(|_| ())
}

/// `qemu-img convert` into an existing, freshly made block device (a new
/// thin volume reads as zeros, so zeros aren't written: spec/24-storage.md
/// §19, H4). `src_format` `None`: probed (only for files glidex made).
pub fn convert_to_device(
    src: &Path,
    src_format: Option<DiskFormat>,
    dev: &Path,
) -> Result<(), ImageError> {
    let mut cmd = QEMU_IMG.command()?;
    cmd.arg("convert")
        .arg("-q")
        .arg("-n")
        .arg("--target-is-zero");
    if let Some(f) = src_format {
        cmd.arg("-f").arg(f.as_str());
    }
    cmd.arg("-O").arg("raw").arg(src).arg(dev);
    run(&QEMU_IMG, cmd).map(|_| ())
}

/// `qemu-img convert` into the volume `image` names, which is made and
/// empty: an attached hyperstor volume's [`glidex_volume_nbd::Bridge::image`].
/// Through `src`'s backing file, if it has one. What it writes isn't on
/// stable storage until the bridge flushes.
pub fn convert_onto_volume(
    src: &Path,
    src_format: DiskFormat,
    image: &str,
    progress: &Progress,
) -> Result<(), ImageError> {
    let mut cmd = QEMU_IMG.command()?;
    cmd.args(["convert", "-p", "-n", "--target-is-zero", "-f"])
        .arg(src_format.as_str())
        .args(["-O", "raw"])
        .arg(src)
        .arg(image);
    run_named(QEMU_IMG.name, &mut cmd, Some(progress)).map(|_| ())
}

/// `qemu-img compare`: an error when what a guest would read of `src`, or of
/// its backing file, differs anywhere from the volume `image` names.
pub fn compare_with_volume(
    src: &Path,
    src_format: DiskFormat,
    image: &str,
) -> Result<(), ImageError> {
    let mut cmd = QEMU_IMG.command()?;
    cmd.args(["compare", "-f", src_format.as_str(), "-F", "raw"])
        .arg(src)
        .arg(image);
    run(&QEMU_IMG, cmd).map(|_| ())
}

/// `qemu-img resize`. `shrink` must be set to make the file smaller;
/// qemu-img then discards everything past the new end without asking.
pub fn resize(
    path: &Path,
    format: DiskFormat,
    size_bytes: u64,
    shrink: bool,
) -> Result<(), ImageError> {
    let mut cmd = QEMU_IMG.command()?;
    cmd.arg("resize").arg("-q").arg("-f").arg(format.as_str());
    if shrink {
        cmd.arg("--shrink");
    }
    cmd.arg(path).arg(size_bytes.to_string());
    run(&QEMU_IMG, cmd).map(|_| ())
}

/// `qemu-img check` (qcow2 only; raw has no metadata to check).
pub fn check(path: &Path, format: DiskFormat) -> Result<(), ImageError> {
    if format == DiskFormat::Raw {
        return Ok(());
    }
    let mut cmd = QEMU_IMG.command()?;
    cmd.arg("check")
        .arg("-q")
        .arg("-f")
        .arg(format.as_str())
        .arg(path);
    run(&QEMU_IMG, cmd).map(|_| ())
}

/// Read `len` bytes at `offset` of the guest-visible disk into `out`.
/// Both must be multiples of 512.
pub fn read_region(
    path: &Path,
    format: DiskFormat,
    offset: u64,
    len: u64,
    out: &Path,
) -> Result<(), ImageError> {
    debug_assert!(offset.is_multiple_of(512) && len.is_multiple_of(512));
    let _ = std::fs::remove_file(out);
    // A hyperstor volume (spec/24-storage.md §11.2).
    if crate::datastore::hyperstor::parse_tool_path(path).is_some() {
        return crate::datastore::hyperstor::read_region(path, offset, len, out);
    }
    let mut cmd = QEMU_IMG.command()?;
    // qemu-img dd counts `count` from the start of the input, skipped
    // blocks included (unlike dd(1)), so it is the end block here.
    cmd.arg("dd")
        .arg("-f")
        .arg(format.as_str())
        .arg("-O")
        .arg("raw")
        .arg("bs=512")
        .arg(format!("skip={}", offset / 512))
        .arg(format!("count={}", (offset + len) / 512))
        .arg(format!("if={}", path.display()))
        .arg(format!("of={}", out.display()));
    let output = run(&QEMU_IMG, cmd)?;
    // It also exits 0 on some errors ("cannot skip to specified offset")
    // with an empty output file, so check what actually arrived.
    let got = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    if got != len {
        return Err(ImageError::Tool {
            tool: "qemu-img dd".into(),
            stderr: format!(
                "read {} of {} bytes at offset {}: {}",
                got,
                len,
                offset,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    Ok(())
}

/// Write the contents of `src` (in directory `dir`) at `offset` of the
/// guest-visible disk. `src` is a bare file name: qemu-io splits its `-c`
/// argument on spaces, so the path must not contain any.
pub fn write_region(
    path: &Path,
    format: DiskFormat,
    dir: &Path,
    src: &str,
    offset: u64,
    len: u64,
) -> Result<(), ImageError> {
    debug_assert!(!src.contains(' ') && !src.contains('/'));
    // A hyperstor volume (spec/24-storage.md §11.2).
    if crate::datastore::hyperstor::parse_tool_path(path).is_some() {
        let _ = (format, len);
        return crate::datastore::hyperstor::write_region(path, &dir.join(src), offset, false);
    }
    let mut cmd = QEMU_IO.command()?;
    cmd.current_dir(dir)
        .arg("-f")
        .arg(format.as_str())
        .arg("-c")
        .arg(format!("write -s {} {} {}", src, offset, len))
        .arg(path);
    let out = run(&QEMU_IO, cmd)?;
    // qemu-io reports command errors on stdout with a zero exit status.
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !stdout.contains("wrote ") {
        return Err(ImageError::Tool {
            tool: "qemu-io".into(),
            stderr: stdout.trim().to_string(),
        });
    }
    Ok(())
}

/// Copy a file, keeping holes and sharing extents where the filesystem can.
pub fn copy_sparse(src: &Path, dst: &Path) -> Result<(), ImageError> {
    let mut cmd = CP.command()?;
    cmd.arg("--reflink=auto")
        .arg("--sparse=always")
        .arg("--")
        .arg(src)
        .arg(dst);
    run(&CP, cmd).map(|_| ())
}

/// `qemu-img rebase -u`: name another file, with the same content, as the
/// qcow2 overlay's backing file. Unsafe mode writes only the header; right
/// only when the new backing file is a copy of the old (a disk moved with
/// its image, spec/24-storage.md §8.3).
pub fn rebase_unsafe(path: &Path, backing: &Path) -> Result<(), ImageError> {
    let mut cmd = QEMU_IMG.command()?;
    cmd.args(["rebase", "-q", "-u", "-f", "qcow2", "-F", "qcow2", "-b"])
        .arg(backing)
        .arg(path);
    run(&QEMU_IMG, cmd).map(|_| ())
}

/// `sgdisk -e`: move the GPT backup header to the end of the disk.
pub fn sgdisk_relocate_backup(path: &Path) -> Result<(), ImageError> {
    let mut cmd = SGDISK.command()?;
    cmd.arg("-e").arg(path);
    run(&SGDISK, cmd).map(|_| ())
}

/// Result of `growpart`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrowOutcome {
    Changed,
    /// The partition already fills the space after it.
    NoChange,
}

pub fn growpart(path: &Path, partition: u32) -> Result<GrowOutcome, ImageError> {
    let mut cmd = GROWPART.command()?;
    cmd.arg(path).arg(partition.to_string());
    let out = cmd
        .output()
        .map_err(|e| ImageError::Io(format!("growpart: {}", e)))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    match out.status.code() {
        Some(0) => Ok(GrowOutcome::Changed),
        // Exit 1 + NOCHANGE is growpart's "nothing to do".
        Some(1) if stdout.contains("NOCHANGE") => Ok(GrowOutcome::NoChange),
        _ => Err(tool_failure(&GROWPART, &out)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PYTHON: &str = "/usr/bin/python3";

    /// What `qemu-img -p` says of its progress, however it is cut up.
    #[test]
    fn progress_is_read_as_it_comes() {
        for (out, share) in [
            ("", None),
            ("    (0.00/100%)", None),
            ("    (0.00/100%)\r", Some(0.0)),
            ("    (0.00/100%)\r    (50.00/100%)\r    (51.0", Some(0.5)),
            ("    (100.00/100%)\r", Some(1.0)),
            ("    (nan/100%)\r", None),
            ("    (250.00/100%)\r", None),
            ("something else\r", None),
        ] {
            assert_eq!(last_progress(out.as_bytes()), share, "{out:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, vec![7u8; 8 << 20]).unwrap();
        std::fs::write(&b, vec![0u8; 8 << 20]).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = seen.clone();
        let told: Progress = Arc::new(move |x| s.lock().unwrap().push(x));
        convert_onto_volume(&a, DiskFormat::Raw, b.to_str().unwrap(), &told).unwrap();
        assert_eq!(seen.lock().unwrap().last(), Some(&1.0));
        compare_with_volume(&a, DiskFormat::Raw, b.to_str().unwrap()).unwrap();
        std::fs::write(&b, vec![7u8; (8 << 20) - 1]).unwrap();
        assert!(compare_with_volume(&a, DiskFormat::Raw, b.to_str().unwrap()).is_err());
    }

    /// This crate's own `qemu-img` and `qemu-io` command lines, in its
    /// tests too, run through [`run_command`] (or a test's `run_ok`, which
    /// does): waiting on a half-ended tool directly hangs for ever (#835).
    #[test]
    fn every_qemu_img_call_in_this_crate_is_through_run_command() {
        fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    rust_files(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        rust_files(&root.join("src"), &mut files);
        rust_files(&root.join("tests"), &mut files);
        let mut direct = Vec::new();
        for f in &files {
            let text = std::fs::read_to_string(f).unwrap();
            for tool in ["img", "io"] {
                let call = format!("Command::new(\"qemu-{tool}\")");
                for (at, _) in text.match_indices(&call) {
                    // The statement the call is in, up to the call.
                    let start = text[..at].rfind([';', '{']).map_or(0, |i| i + 1);
                    let before = &text[start..at];
                    if !before.contains("run_command(") && !before.contains("run_ok(") {
                        let line = text[..at].lines().count();
                        direct.push(format!(
                            "{}:{line}",
                            f.strip_prefix(root).unwrap().display()
                        ));
                    }
                }
            }
        }
        assert!(direct.is_empty(), "qemu-img run directly at {direct:?}");
    }

    /// A tool that, for its first `n` runs, half-ends as `qemu-img` did in
    /// #782: its main thread exits on its own while another thread, with
    /// the output pipes open, sleeps on. Later runs end normally. Each run
    /// adds its pid to `runs`.
    fn half_ending_tool(runs: &Path, n: u32) -> Command {
        let script = r#"
import ctypes, os, sys, threading, time
runs, n, sys_exit = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
with open(runs, "a") as f:
    f.write(f"{os.getpid()}\n")
with open(runs) as f:
    run = len(f.read().split())
if run > n:
    print("whole")
    sys.exit(0)
threading.Thread(target=time.sleep, args=(600,)).start()
print("half", flush=True)
ctypes.CDLL(None).syscall(sys_exit, 0)
"#;
        let mut cmd = Command::new(PYTHON);
        cmd.args(["-c", script])
            .arg(runs)
            .arg(n.to_string())
            .arg(libc::SYS_exit.to_string());
        cmd
    }

    const FAKE: Tool = Tool {
        name: "fake-tool",
        packages: ("", "", ""),
    };

    /// `run` on a thread of its own, so that a hang fails the test.
    fn run_within(cmd: Command, limit: Duration) -> Result<Output, ImageError> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(run(&FAKE, cmd)));
        rx.recv_timeout(limit)
            .expect("the run never returned: it waits on a half-ended tool")
    }

    fn pids(runs: &Path) -> Vec<u32> {
        std::fs::read_to_string(runs)
            .unwrap()
            .split_whitespace()
            .map(|p| p.parse().unwrap())
            .collect()
    }

    #[test]
    fn a_tool_that_half_ends_is_killed_and_run_again() {
        if !Path::new(PYTHON).exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let runs = tmp.path().join("runs");
        // Twice in a row, as #1034 saw.
        let out = run_within(half_ending_tool(&runs, 2), Duration::from_secs(60)).unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "whole\n");
        let pids = pids(&runs);
        assert_eq!(pids.len(), 3, "{pids:?}");
        for pid in &pids[..2] {
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "{pid} lives on"
            );
        }
    }

    #[test]
    fn a_tool_that_half_ends_every_time_fails() {
        if !Path::new(PYTHON).exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let runs = tmp.path().join("runs");
        let err =
            run_within(half_ending_tool(&runs, u32::MAX), Duration::from_secs(60)).unwrap_err();
        assert!(
            matches!(&err, ImageError::Tool { tool, .. } if tool == "fake-tool"),
            "{err:?}"
        );
        let pids = pids(&runs);
        assert_eq!(pids.len(), TOOL_RUNS as usize, "{pids:?}");
        for pid in pids {
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "{pid} lives on"
            );
        }
    }

    #[test]
    fn a_tool_that_fails_or_succeeds_is_reported_as_before() {
        let mut ok = Command::new("sh");
        ok.args(["-c", "echo out; echo err >&2"]);
        let out = run(&FAKE, ok).unwrap();
        assert_eq!(
            (&out.stdout[..], &out.stderr[..]),
            (&b"out\n"[..], &b"err\n"[..])
        );
        let mut bad = Command::new("sh");
        bad.args(["-c", "echo broken >&2; exit 3"]);
        let err = run(&FAKE, bad).unwrap_err();
        assert!(
            matches!(&err, ImageError::Tool { stderr, .. } if stderr == "broken"),
            "{err:?}"
        );
    }
}
