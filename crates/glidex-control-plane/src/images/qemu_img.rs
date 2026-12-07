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
use std::time::Duration;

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

/// Run a command and turn a non-zero exit into `ImageError::Tool`; under a
/// [`Stop`], `ImageError::Stopped` once it is asked.
fn run(tool: &Tool, mut cmd: Command) -> Result<Output, ImageError> {
    let out = match STOP.with(|s| s.borrow().clone()) {
        None => cmd.output(),
        Some(stop) => return run_stoppable(tool, cmd, &stop),
    }
    .map_err(|e| ImageError::Io(format!("{}: {}", tool.name, e)))?;
    if !out.status.success() {
        return Err(tool_failure(tool, &out));
    }
    Ok(out)
}

/// [`run`] under `stop`: the child is waited for in steps, and killed when
/// the stop is asked. Its output is read on threads of their own, so a
/// child that writes much never blocks on a full pipe.
fn run_stoppable(tool: &Tool, mut cmd: Command, stop: &Stop) -> Result<Output, ImageError> {
    let stopped = || ImageError::Stopped(format!("{} was stopped", tool.name));
    if stop.asked() {
        return Err(stopped());
    }
    let io = |e: std::io::Error| ImageError::Io(format!("{}: {}", tool.name, e));
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(io)?;
    let drain = |p: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            if let Some(mut p) = p {
                let _ = p.read_to_end(&mut b);
            }
            b
        })
    };
    let out = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let status = loop {
        if let Some(s) = child.try_wait().map_err(io)? {
            break s;
        }
        if stop.asked() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = (out.join(), err.join());
            return Err(stopped());
        }
        std::thread::sleep(STOP_LOOK);
    };
    let out = Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    };
    if !out.status.success() {
        return Err(tool_failure(tool, &out));
    }
    Ok(out)
}

pub fn tool_failure(tool: &Tool, out: &Output) -> ImageError {
    let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if msg.is_empty() {
        msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
    }
    ImageError::Tool {
        tool: tool.name.to_string(),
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
