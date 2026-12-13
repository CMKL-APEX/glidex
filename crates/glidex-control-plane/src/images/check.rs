//! The confined check of an image glidex didn't make
//! (spec/36-image-service.md I5, §6).
//!
//! `qemu-img` reads a downloaded image's header and converts raw images
//! only inside `glidex-image-check`: under systemd, the oneshot unit
//! `glidex-image-check@<image id>.service`, as its own system user
//! `glidex-check`, with no network and the image's work directory as the
//! only place it can write. The control plane reads back one small JSON
//! answer.
//!
//! The work directory, `<image dir>/check/<id>/`, is the control plane's
//! and group `glidex-check`'s (0770). In it: `in` (the download, 0640),
//! `out.qcow2` (made empty by the control plane, 0660, so it stays the
//! control plane's file when the check converts into it), `request.json`
//! and the check's `result.json`.
//!
//! Without systemd (dev runs, tests: the detached runner) the same check
//! runs in the control plane's process, as before this module.

use super::ImageError;
use super::qemu_img::{self, DiskFormat, ImgInfo};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const INPUT: &str = "in";
pub const OUTPUT: &str = "out.qcow2";
pub const REQUEST: &str = "request.json";
pub const RESULT: &str = "result.json";
/// The group (and user) the check runs as; the control plane is in it.
pub const GROUP: &str = "glidex-check";
/// `request.json` and `result.json` are small: anything larger is refused.
const MAX_JSON: u64 = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CheckRequest {
    /// `GLIDEX_MAX_IMAGE_SIZE`: the largest virtual size accepted.
    pub max_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CheckResult {
    /// A qcow2 image to install: `in` as it is, or `out.qcow2` when the
    /// download was raw and was converted.
    Ready { info: ImgInfo, converted: bool },
    /// Not an image glidex takes, and why.
    Refused { reason: String },
}

/// Why an image is refused, from its probed `qemu-img info`; `None` if it
/// may go on.
pub fn refusal(info: &ImgInfo, max_size: u64) -> Option<String> {
    if info.backing_filename.is_some() {
        return Some(
            "image has a backing file; refusing a downloaded image that points at host paths"
                .into(),
        );
    }
    if info.data_file().is_some() {
        return Some(
            "image has an external data file; refusing a downloaded image that points at host paths"
                .into(),
        );
    }
    if info.encrypted {
        return Some("image is encrypted; glidex can't boot an encrypted image".into());
    }
    if info.virtual_size > max_size {
        return Some(format!(
            "virtual size {} is over GLIDEX_MAX_IMAGE_SIZE ({})",
            info.virtual_size, max_size
        ));
    }
    match info.format.as_str() {
        "qcow2" | "raw" => None,
        other => Some(format!(
            "unsupported image format {} (want qcow2 or raw)",
            other
        )),
    }
}

/// The check itself, on a work directory (what `glidex-image-check`
/// runs). A tool that fails is an error; an image glidex won't take is
/// `Refused`.
pub fn inspect(dir: &Path) -> Result<CheckResult, ImageError> {
    let req: CheckRequest = read_json(&dir.join(REQUEST))?;
    let input = dir.join(INPUT);
    let info = qemu_img::info(&input, None)?;
    if let Some(reason) = refusal(&info, req.max_size) {
        return Ok(CheckResult::Refused { reason });
    }
    if info.format == "qcow2" {
        // Re-read with the format given: a header that only looks like
        // qcow2 fails here rather than at the first boot. Then check the
        // metadata (refcounts, L1/L2 tables).
        let info = qemu_img::info(&input, Some(DiskFormat::Qcow2))?;
        if let Err(e) = qemu_img::check(&input, DiskFormat::Qcow2) {
            return Ok(CheckResult::Refused {
                reason: format!("the qcow2 image is damaged: {}", e),
            });
        }
        return Ok(CheckResult::Ready {
            info,
            converted: false,
        });
    }
    let output = dir.join(OUTPUT);
    qemu_img::convert(&input, DiskFormat::Raw, &output, DiskFormat::Qcow2)?;
    let info = qemu_img::info(&output, Some(DiskFormat::Qcow2))?;
    Ok(CheckResult::Ready {
        info,
        converted: true,
    })
}

/// `glidex-image-check <dir>`: limits itself, runs [`inspect`] and writes
/// `result.json`. A tool's failure is written as a refusal too, so the
/// control plane always gets an answer when the check ran to its end.
pub fn main_in(dir: &Path) -> Result<(), String> {
    let req: CheckRequest = read_json(&dir.join(REQUEST)).map_err(|e| e.to_string())?;
    limit_self(req.max_size)?;
    let result = match inspect(dir) {
        Ok(r) => r,
        Err(e) => CheckResult::Refused {
            reason: e.to_string(),
        },
    };
    let tmp = dir.join(".result.json");
    let body = serde_json::to_vec(&result).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).map_err(|e| format!("{}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, dir.join(RESULT)).map_err(|e| e.to_string())
}

/// Limits the check and the tools it runs inherit, on top of its unit's:
/// files it writes no larger than a converted image can be, CPU time, and
/// a handful of open files.
fn limit_self(max_size: u64) -> Result<(), String> {
    use nix::sys::resource::{Resource, setrlimit};
    // qcow2 metadata on top of the data: well under 1/64 of the size.
    let fsize = max_size
        .saturating_add(max_size / 64)
        .saturating_add(64 << 20);
    let limits = [
        (Resource::RLIMIT_FSIZE, fsize),
        (Resource::RLIMIT_CPU, 2 * 3600),
        (Resource::RLIMIT_NOFILE, 256),
        (Resource::RLIMIT_CORE, 0),
    ];
    for (r, v) in limits {
        setrlimit(r, v, v).map_err(|e| format!("setrlimit {:?}: {}", r, e))?;
    }
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, ImageError> {
    use std::io::Read;
    let f = std::fs::File::open(path)
        .map_err(|e| ImageError::Io(format!("{}: {}", path.display(), e)))?;
    let mut buf = Vec::new();
    f.take(MAX_JSON + 1)
        .read_to_end(&mut buf)
        .map_err(|e| ImageError::Io(format!("{}: {}", path.display(), e)))?;
    if buf.len() as u64 > MAX_JSON {
        return Err(ImageError::Io(format!("{} is too large", path.display())));
    }
    serde_json::from_slice(&buf).map_err(|e| ImageError::Io(format!("{}: {}", path.display(), e)))
}

/// A prepared work directory, removed when dropped.
pub struct WorkDir {
    pub dir: PathBuf,
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The group the check runs as, if it exists on this host.
fn check_gid() -> Option<nix::unistd::Gid> {
    nix::unistd::Group::from_name(GROUP)
        .ok()
        .flatten()
        .map(|g| g.gid)
}

/// Makes `<image dir>/check/<stem>/` with the download moved in as `in`,
/// an empty `out.qcow2` and `request.json`, readable (and `out.qcow2`
/// writable) by group `glidex-check` when `shared` is set.
pub fn prepare(
    image_dir: &Path,
    stem: &str,
    download: &Path,
    req: &CheckRequest,
    shared: bool,
) -> Result<WorkDir, ImageError> {
    let io = |p: &Path, e: std::io::Error| ImageError::Io(format!("{}: {}", p.display(), e));
    let gid = if shared {
        Some(check_gid().ok_or_else(|| {
            ImageError::Io(format!(
                "the group {} doesn't exist; run glidex-install again",
                GROUP
            ))
        })?)
    } else {
        None
    };
    // 0700: the unit binds the work directory itself, so nothing else
    // needs to pass through here.
    let base = image_dir.join("check");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&base)
        .map_err(|e| io(&base, e))?;
    let dir = crate::paths::file_in(&base, stem);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| io(&dir, e))?;
    let work = WorkDir { dir: dir.clone() };
    let (dir_mode, file_mode, out_mode) = if gid.is_some() {
        (0o770, 0o640, 0o660)
    } else {
        (0o700, 0o600, 0o600)
    };
    let input = dir.join(INPUT);
    std::fs::rename(download, &input).map_err(|e| io(&input, e))?;
    std::fs::set_permissions(&input, std::fs::Permissions::from_mode(file_mode))
        .map_err(|e| io(&input, e))?;
    chgrp(&input, gid)?;
    let output = dir.join(OUTPUT);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(out_mode)
        .open(&output)
        .map_err(|e| io(&output, e))?;
    std::fs::set_permissions(&output, std::fs::Permissions::from_mode(out_mode))
        .map_err(|e| io(&output, e))?;
    chgrp(&output, gid)?;
    let request = dir.join(REQUEST);
    let body = serde_json::to_vec(req).map_err(|e| ImageError::Io(e.to_string()))?;
    std::fs::write(&request, body).map_err(|e| io(&request, e))?;
    std::fs::set_permissions(&request, std::fs::Permissions::from_mode(file_mode))
        .map_err(|e| io(&request, e))?;
    chgrp(&request, gid)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(dir_mode))
        .map_err(|e| io(&dir, e))?;
    chgrp(&dir, gid)?;
    Ok(work)
}

fn chgrp(path: &Path, gid: Option<nix::unistd::Gid>) -> Result<(), ImageError> {
    if gid.is_none() {
        return Ok(());
    }
    nix::unistd::chown(path, None, gid)
        .map_err(|e| ImageError::Io(format!("chgrp {} {}: {}", GROUP, path.display(), e)))
}

/// The answer the unit left in `dir`.
pub fn read_result(dir: &Path) -> Result<CheckResult, ImageError> {
    read_json(&dir.join(RESULT))
}

/// The unit that checks image `stem`.
pub fn unit_name(stem: &str) -> String {
    format!("glidex-image-check@{}.service", stem)
}

/// The work directory the installed unit binds: `GLIDEX_IMAGE_CHECK_DIR`,
/// or `$HOME/.glidex/images/check` as the installer lays it out.
pub fn unit_base_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("GLIDEX_IMAGE_CHECK_DIR") {
        return Some(PathBuf::from(p));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".glidex/images/check"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn have_qemu_img() -> bool {
        qemu_img::QEMU_IMG.available()
    }

    fn qemu_img(args: &[&str]) {
        // Through run_command: a half-ended qemu-img would hang `output()`
        // (#835).
        if let Err(e) = qemu_img::run_command(Command::new("qemu-img").args(args)) {
            panic!("qemu-img {args:?}: {e}");
        }
    }

    /// A work directory with `make` building its input at the given path.
    fn work(make: impl FnOnce(&Path)) -> (tempfile::TempDir, WorkDir) {
        let tmp = tempfile::tempdir().unwrap();
        let download = tmp.path().join("dl.part");
        make(&download);
        let req = CheckRequest { max_size: 1 << 30 };
        let w = prepare(tmp.path(), "img", &download, &req, false).unwrap();
        (tmp, w)
    }

    fn refused(r: CheckResult) -> String {
        match r {
            CheckResult::Refused { reason } => reason,
            other => panic!("expected a refusal, got {:?}", other),
        }
    }

    #[test]
    fn a_qcow2_image_is_taken_as_it_is() {
        if !have_qemu_img() {
            return;
        }
        let (_t, w) =
            work(|p| qemu_img(&["create", "-q", "-f", "qcow2", p.to_str().unwrap(), "64M"]));
        match inspect(&w.dir).unwrap() {
            CheckResult::Ready { info, converted } => {
                assert!(!converted);
                assert_eq!(info.format, "qcow2");
                assert_eq!(info.virtual_size, 64 << 20);
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn a_raw_image_is_converted_into_the_prepared_output() {
        if !have_qemu_img() {
            return;
        }
        let (_t, w) = work(|p| std::fs::write(p, vec![0u8; 1 << 20]).unwrap());
        match inspect(&w.dir).unwrap() {
            CheckResult::Ready { info, converted } => {
                assert!(converted);
                assert_eq!(info.format, "qcow2");
                assert_eq!(info.virtual_size, 1 << 20);
            }
            other => panic!("{:?}", other),
        }
        let out = w.dir.join(OUTPUT);
        assert!(std::fs::metadata(&out).unwrap().len() > 0);
    }

    #[test]
    fn images_that_point_at_host_files_are_refused() {
        if !have_qemu_img() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base.qcow2");
        qemu_img(&["create", "-q", "-f", "qcow2", base.to_str().unwrap(), "16M"]);
        let (_t, w) = work(|p| {
            qemu_img(&[
                "create",
                "-q",
                "-f",
                "qcow2",
                "-F",
                "qcow2",
                "-b",
                base.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
        });
        assert!(refused(inspect(&w.dir).unwrap()).contains("backing file"));

        let data = tmp.path().join("data.raw");
        let (_t, w) = work(|p| {
            qemu_img(&[
                "create",
                "-q",
                "-f",
                "qcow2",
                "-o",
                &format!("data_file={}", data.display()),
                p.to_str().unwrap(),
                "16M",
            ])
        });
        assert!(refused(inspect(&w.dir).unwrap()).contains("external data file"));
    }

    #[test]
    fn encrypted_and_oversized_images_are_refused() {
        if !have_qemu_img() {
            return;
        }
        let (_t, w) = work(|p| {
            qemu_img(&[
                "create",
                "-q",
                "--object",
                "secret,id=s0,data=not-a-real-secret",
                "-f",
                "qcow2",
                "-o",
                "encrypt.format=luks,encrypt.key-secret=s0",
                p.to_str().unwrap(),
                "16M",
            ])
        });
        assert!(refused(inspect(&w.dir).unwrap()).contains("encrypted"));

        let (_t, w) =
            work(|p| qemu_img(&["create", "-q", "-f", "qcow2", p.to_str().unwrap(), "2G"]));
        assert!(refused(inspect(&w.dir).unwrap()).contains("GLIDEX_MAX_IMAGE_SIZE"));
    }

    #[test]
    fn a_damaged_qcow2_is_refused() {
        if !have_qemu_img() {
            return;
        }
        let (_t, w) = work(|p| {
            qemu_img(&["create", "-q", "-f", "qcow2", p.to_str().unwrap(), "16M"]);
            // Point the refcount table at a cluster past the end of the
            // file (the header's refcount_table_offset, at byte 48).
            use std::io::{Seek, SeekFrom, Write};
            let mut f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
            f.seek(SeekFrom::Start(48)).unwrap();
            f.write_all(&(1u64 << 40).to_be_bytes()).unwrap();
        });
        let r = inspect(&w.dir);
        // qemu-img refuses to open it at all, or its check finds it damaged.
        match r {
            Err(_) => {}
            Ok(r) => {
                let reason = refused(r);
                assert!(!reason.is_empty());
            }
        }
    }

    #[test]
    fn the_result_round_trips_and_a_large_one_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let r = CheckResult::Refused {
            reason: "no".into(),
        };
        std::fs::write(tmp.path().join(RESULT), serde_json::to_vec(&r).unwrap()).unwrap();
        assert_eq!(read_result(tmp.path()).unwrap(), r);
        std::fs::write(tmp.path().join(RESULT), vec![b' '; (MAX_JSON + 1) as usize]).unwrap();
        assert!(read_result(tmp.path()).is_err());
    }

    #[test]
    fn the_work_directory_goes_with_its_guard() {
        let (_t, w) = work(|p| std::fs::write(p, b"x").unwrap());
        let dir = w.dir.clone();
        assert!(dir.join(INPUT).exists() && dir.join(OUTPUT).exists());
        drop(w);
        assert!(!dir.exists());
    }
}
