//! The file driver: volumes are qcow2 or raw files named by disk id in one
//! directory (spec/10-images.md §2). Every change is made on a dot-file
//! temporary in the same directory and renamed into place, so a crash
//! leaves either the old file or the new one.

use super::{Caps, Prepare, StorageDriver, VolumeBinding, VolumeSource};
use crate::images::qemu_img::{self, DiskFormat};
use crate::images::{Disk, ImageError};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct FileDriver {
    dir: PathBuf,
    /// A shared datastore's lock directory (S16); `None`: node-local.
    locks: Option<PathBuf>,
}

impl FileDriver {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, locks: None }
    }

    /// Volumes in `dir` that other nodes see too, with their lock files in
    /// `locks`.
    pub fn shared(dir: PathBuf, locks: PathBuf) -> Self {
        Self {
            dir,
            locks: Some(locks),
        }
    }

    fn lock_path(&self, disk: &Disk) -> Option<String> {
        self.locks.as_ref().map(|l| {
            crate::paths::file_in(l, &format!("{}.lock", crate::images::safe_stem(&disk.id)))
                .to_string_lossy()
                .into_owned()
        })
    }

    /// `<dir>/<disk-id>.<qcow2|raw>`.
    pub fn path(&self, disk: &Disk) -> PathBuf {
        crate::paths::file_in(
            &self.dir,
            &format!(
                "{}.{}",
                crate::images::safe_stem(&disk.id),
                disk.format.extension()
            ),
        )
    }

    /// Where `disk`'s temporary file for `what` is.
    fn temp_path(&self, disk: &Disk, what: &str) -> PathBuf {
        crate::paths::file_in(
            &self.dir,
            &format!(
                ".{}.{}.{}",
                crate::images::safe_stem(&disk.id),
                what,
                disk.format.extension()
            ),
        )
    }

    fn temp(&self, disk: &Disk, what: &str) -> TempFile {
        let p = self.temp_path(disk, what);
        let _ = std::fs::remove_file(&p);
        TempFile(Some(p))
    }

    fn file(&self, path: &Path, disk: &Disk) -> VolumeBinding {
        VolumeBinding::File {
            path: path.to_string_lossy().into_owned(),
            format: disk.format,
            backing_files: disk.is_linked(),
            lock: self.lock_path(disk),
        }
    }
}

impl StorageDriver for FileDriver {
    fn capabilities(&self) -> Caps {
        Caps {
            linked_clones: true,
            shrink: true,
        }
    }

    fn binding(&self, disk: &Disk) -> VolumeBinding {
        self.file(&self.path(disk), disk)
    }

    fn exists(&self, disk: &Disk) -> Result<bool, ImageError> {
        Ok(self.path(disk).exists())
    }

    fn create_volume(
        &self,
        disk: &Disk,
        size: u64,
        source: VolumeSource<'_>,
        prepare: Prepare<'_>,
    ) -> Result<(), ImageError> {
        let tmp = self.temp(disk, "create");
        match source {
            VolumeSource::Blank => qemu_img::create(tmp.path(), disk.format, size, None)?,
            VolumeSource::Snapshot { .. } => {
                return Err(ImageError::invalid_disk(format!(
                    "disk {} is a fork's, which only a hyperstor datastore makes",
                    disk.name
                )));
            }
            VolumeSource::Image {
                path, linked: true, ..
            } => {
                // Named relative to this directory, where the overlay
                // lives, so it never depends on where that is mounted
                // (spec/24-storage.md S8).
                let backing = crate::paths::relative_to(path, &self.dir)
                    .unwrap_or_else(|| path.to_path_buf());
                qemu_img::create(tmp.path(), disk.format, size, Some(&backing))?
            }
            VolumeSource::Image {
                path, size_bytes, ..
            } => {
                qemu_img::convert(path, DiskFormat::Qcow2, tmp.path(), disk.format)?;
                if size > size_bytes {
                    qemu_img::resize(tmp.path(), disk.format, size, false)?;
                }
            }
        }
        set_mode(tmp.path(), 0o600)?;
        prepare(&self.file(tmp.path(), disk))?;
        std::fs::rename(tmp.keep(), self.path(disk)).map_err(|e| ImageError::Io(e.to_string()))
    }

    fn copy_in(
        &self,
        disk: &Disk,
        from: &Path,
        from_format: DiskFormat,
        flatten: bool,
        prepare: Prepare<'_>,
    ) -> Result<(), ImageError> {
        let tmp = self.temp(disk, "move");
        if flatten {
            qemu_img::convert(from, from_format, tmp.path(), disk.format)?;
        } else {
            qemu_img::copy_sparse(from, tmp.path())?;
        }
        prepare(&self.file(tmp.path(), disk))?;
        if disk.format == DiskFormat::Qcow2 {
            qemu_img::check(tmp.path(), disk.format)?;
        }
        set_mode(tmp.path(), 0o600)?;
        std::fs::rename(tmp.keep(), self.path(disk)).map_err(|e| ImageError::Io(e.to_string()))
    }

    fn discard_copy(&self, disk: &Disk) -> Result<(), ImageError> {
        // Making the temporary file's guard removes what is there.
        drop(self.temp(disk, "move"));
        Ok(())
    }

    fn copy_written(&self, disk: &Disk) -> Option<u64> {
        // What the copy has allocated, not its length: `qemu-img convert`
        // to a raw file sets the full length first, and a sparse copy skips
        // the holes.
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(self.temp_path(disk, "move")).ok()?;
        Some(m.blocks().saturating_mul(512))
    }

    fn delete_volume(&self, disk: &Disk) -> Result<(), ImageError> {
        let path = self.path(disk);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            // Gone already; but without its directory, which the datastore's
            // filesystem not being mounted looks like, that can't be told.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.dir.is_dir() {
                    Ok(())
                } else {
                    Err(ImageError::NotReady(format!(
                        "{} is not there: is the datastore mounted on this node?",
                        self.dir.display()
                    )))
                }
            }
            Err(e) => Err(ImageError::Io(format!("{}: {}", path.display(), e))),
        }
    }

    fn expand_volume(&self, disk: &Disk, size: u64) -> Result<(), ImageError> {
        // In place: growing only adds space at the end.
        qemu_img::resize(&self.path(disk), disk.format, size, false)
    }

    fn shrink_volume(
        &self,
        disk: &Disk,
        size: u64,
        prepare: Prepare<'_>,
    ) -> Result<(), ImageError> {
        // Work on a copy: `qemu-img resize --shrink` discards data without
        // asking, and a crash part way must leave the original intact.
        let path = self.path(disk);
        let tmp = self.temp(disk, "shrink");
        qemu_img::copy_sparse(&path, tmp.path())?;
        qemu_img::resize(tmp.path(), disk.format, size, true)?;
        prepare(&self.file(tmp.path(), disk))?;
        qemu_img::check(tmp.path(), disk.format)?;
        set_mode(tmp.path(), 0o600)?;
        std::fs::rename(tmp.keep(), &path).map_err(|e| ImageError::Io(e.to_string()))
    }
}

fn set_mode(path: &Path, mode: u32) -> Result<(), ImageError> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| ImageError::Io(format!("{}: {}", path.display(), e)))
}

/// Removes a temporary file unless disarmed.
struct TempFile(Option<PathBuf>);

impl TempFile {
    fn path(&self) -> &Path {
        self.0.as_deref().unwrap()
    }

    fn keep(mut self) -> PathBuf {
        self.0.take().unwrap()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::{DiskOrigin, DiskPhase};

    fn disk(id: &str, format: DiskFormat) -> Disk {
        let mut d = Disk::new(
            id.into(),
            id.into(),
            String::new(),
            format,
            0,
            DiskOrigin::Blank,
        );
        d.phase = DiskPhase::Pending;
        d
    }

    /// Only the disk's own file, never a temporary, is left in the directory.
    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_failed_prepare_leaves_nothing_behind() {
        if qemu_img::QEMU_IMG.require().is_err() {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let drv = FileDriver::new(tmp.path().to_path_buf());
        let d = disk("d1", DiskFormat::Raw);
        let mut seen = None;
        let r = drv.create_volume(&d, 1 << 20, VolumeSource::Blank, &mut |b| {
            seen = Some(b.clone());
            Err(ImageError::invalid_disk("no"))
        });
        assert!(r.is_err());
        // `prepare` saw a temporary, not the disk's own file.
        let seen = seen.unwrap();
        assert_ne!(seen.path(), drv.path(&d));
        assert!(!drv.exists(&d).unwrap());
        assert!(names(tmp.path()).is_empty());

        drv.create_volume(&d, 2 << 20, VolumeSource::Blank, &mut |_| Ok(()))
            .unwrap();
        assert!(drv.exists(&d).unwrap());
        let mode = std::fs::metadata(drv.path(&d))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        // A shrink whose `prepare` fails keeps the volume as it was.
        let r = drv.shrink_volume(&d, 1 << 20, &mut |_| Err(ImageError::invalid_disk("no")));
        assert!(r.is_err());
        assert_eq!(std::fs::metadata(drv.path(&d)).unwrap().len(), 2 << 20);
        assert_eq!(names(tmp.path()), vec!["d1.raw".to_string()]);

        drv.delete_volume(&d).unwrap();
        drv.delete_volume(&d).unwrap();
        assert!(names(tmp.path()).is_empty());
    }

    /// A move's copy stopped part way (spec/34-operations.md D26): the
    /// running `cp` is killed, and its temporary copy removed; with the stop
    /// asked, no tool starts; without one, a copy is made as ever. A copy a
    /// restarted mover left behind is removed by `discard_copy`, the volume
    /// kept. The slow copy is a real `cp` reading a FIFO that a writer
    /// keeps open.
    #[test]
    fn a_stopped_copy_is_killed_and_leaves_nothing_behind() {
        use std::io::Write as _;
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        if qemu_img::CP.require().is_err() {
            return;
        }
        let src = tempfile::TempDir::new().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let fifo = src.path().join("src.raw");
        if !std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            eprintln!("skipping: no mkfifo");
            return;
        }
        // 1 MiB, then a byte now and then, until the reader is gone.
        let f = fifo.clone();
        let writer = std::thread::spawn(move || {
            let mut w = std::fs::OpenOptions::new().write(true).open(&f).unwrap();
            let _ = w.write_all(&[7u8; 1 << 20]);
            for _ in 0..600 {
                std::thread::sleep(Duration::from_millis(50));
                if w.write_all(&[7u8]).is_err() {
                    return true;
                }
            }
            false
        });
        let drv = Arc::new(FileDriver::new(tmp.path().to_path_buf()));
        let d = disk("d1", DiskFormat::Raw);
        let stop = qemu_img::Stop::default();
        let copy = {
            let (drv, d, s, fifo) = (drv.clone(), d.clone(), stop.clone(), fifo.clone());
            std::thread::spawn(move || {
                qemu_img::stoppable(&s, || {
                    drv.copy_in(&d, &fifo, DiskFormat::Raw, false, &mut |_| Ok(()))
                })
            })
        };
        let part = tmp.path().join(".d1.move.raw");
        let t = Instant::now();
        while std::fs::metadata(&part).map_or(0, |m| m.len()) < 1 << 20 {
            assert!(t.elapsed() < Duration::from_secs(20), "cp never copied");
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.ask();
        let t = Instant::now();
        let r = copy.join().unwrap();
        assert!(matches!(r, Err(ImageError::Stopped(_))), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(5), "killed at once");
        assert!(names(tmp.path()).is_empty(), "{:?}", names(tmp.path()));
        assert!(writer.join().unwrap(), "the reader was gone");

        // Asked before: nothing starts.
        let file = src.path().join("plain.raw");
        std::fs::write(&file, [1u8; 4096]).unwrap();
        let r = qemu_img::stoppable(&stop, || {
            drv.copy_in(&d, &file, DiskFormat::Raw, false, &mut |_| Ok(()))
        });
        assert!(matches!(r, Err(ImageError::Stopped(_))), "{r:?}");
        assert!(names(tmp.path()).is_empty());
        // Not asked: copied, with the output of its tools as before.
        let go = qemu_img::Stop::default();
        qemu_img::stoppable(&go, || {
            drv.copy_in(&d, &file, DiskFormat::Raw, false, &mut |_| Ok(()))
        })
        .unwrap();
        assert_eq!(names(tmp.path()), vec!["d1.raw".to_string()]);
        let failed = qemu_img::stoppable(&go, || {
            drv.copy_in(
                &disk("d2", DiskFormat::Raw),
                &src.path().join("missing"),
                DiskFormat::Raw,
                false,
                &mut |_| Ok(()),
            )
        });
        assert!(
            matches!(&failed, Err(ImageError::Tool { stderr, .. }) if stderr.contains("missing")),
            "{failed:?}"
        );

        // A copy a restarted mover left: removed, the volume kept.
        std::fs::write(tmp.path().join(".d1.move.raw"), [1u8; 10]).unwrap();
        drv.discard_copy(&d).unwrap();
        drv.discard_copy(&d).unwrap();
        assert_eq!(names(tmp.path()), vec!["d1.raw".to_string()]);
    }

    /// A move's progress (spec/34-operations.md D27): while a copy runs,
    /// what its temporary copy has written is read, and it advances; with
    /// no copy there (not begun, or renamed into place), nothing is. The
    /// slow copy is a real `cp` reading a FIFO that a writer feeds bit by
    /// bit.
    #[test]
    fn a_copy_in_progress_shows_what_it_has_written() {
        use std::io::Write as _;
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        if qemu_img::CP.require().is_err() {
            return;
        }
        let src = tempfile::TempDir::new().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let fifo = src.path().join("src.raw");
        if !std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            eprintln!("skipping: no mkfifo");
            return;
        }
        let drv = Arc::new(FileDriver::new(tmp.path().to_path_buf()));
        let d = disk("d1", DiskFormat::Raw);
        assert_eq!(drv.copy_written(&d), None, "no copy yet");
        // 1 MiB at a time, until it is told to finish.
        let (f, (tx, rx)) = (fifo.clone(), std::sync::mpsc::channel::<()>());
        let writer = std::thread::spawn(move || {
            let mut w = std::fs::OpenOptions::new().write(true).open(&f).unwrap();
            for _ in 0..600 {
                w.write_all(&[7u8; 1 << 20]).unwrap();
                w.flush().unwrap();
                if rx.recv_timeout(Duration::from_millis(50)).is_ok() {
                    return;
                }
            }
        });
        let copy = {
            let (drv, d, fifo) = (drv.clone(), d.clone(), fifo.clone());
            std::thread::spawn(move || {
                drv.copy_in(&d, &fifo, DiskFormat::Raw, false, &mut |_| Ok(()))
            })
        };
        // Sampled as the mover does: each one at least the last, and more
        // after a while.
        let (mut seen, mut last) = (Vec::new(), 0);
        let t = Instant::now();
        while seen.len() < 3 {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "never advanced: {seen:?}"
            );
            if let Some(n) = drv.copy_written(&d).filter(|n| *n > last) {
                seen.push(n);
                last = n;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
        tx.send(()).unwrap();
        writer.join().unwrap();
        copy.join().unwrap().unwrap();
        assert_eq!(drv.copy_written(&d), None, "renamed into place");
        assert!(tmp.path().join("d1.raw").exists());
    }

    /// A file that is gone counts as removed; one whose directory isn't
    /// there (its filesystem isn't mounted) doesn't (S42).
    #[test]
    fn deleting_tells_a_gone_file_from_a_missing_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("disks");
        let drv = FileDriver::new(dir.clone());
        let d = disk("g1", DiskFormat::Raw);
        assert!(matches!(
            drv.delete_volume(&d),
            Err(ImageError::NotReady(_))
        ));
        std::fs::create_dir(&dir).unwrap();
        drv.delete_volume(&d).unwrap();
        std::fs::write(drv.path(&d), b"x").unwrap();
        drv.delete_volume(&d).unwrap();
        assert!(names(&dir).is_empty());
    }

    /// A shared volume's lock is taken once; a node-local one has none (S16).
    #[test]
    fn a_shared_volume_is_locked_once() {
        let tmp = tempfile::TempDir::new().unwrap();
        let locks = tmp.path().join(".locks");
        std::fs::create_dir(&locks).unwrap();
        let drv = FileDriver::shared(tmp.path().join("disks"), locks.clone());
        let d = disk("s1", DiskFormat::Qcow2);
        assert_eq!(
            drv.binding(&d).lock(),
            Some(locks.join("s1.lock").to_str().unwrap())
        );
        let held = drv.lock(&d).unwrap().expect("a shared volume has a lock");
        assert!(matches!(drv.lock(&d), Err(ImageError::Busy(_))));
        drop(held);
        // A child another test forks may hold a copy of the descriptor until
        // it execs (close-on-exec acts only then): the lock goes with it.
        let mut again = None;
        for _ in 0..100 {
            if let Ok(Some(f)) = drv.lock(&d) {
                again = Some(f);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(again.is_some(), "released");
        let local = FileDriver::new(tmp.path().join("disks"));
        assert!(local.binding(&d).lock().is_none());
        assert!(local.lock(&d).unwrap().is_none());
    }

    #[test]
    fn staging_a_missing_volume_fails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let drv = FileDriver::new(tmp.path().to_path_buf());
        let d = disk("gone", DiskFormat::Qcow2);
        let e = drv.stage(&d).unwrap_err();
        assert!(e.to_string().contains("file is missing"), "{e}");
        assert_eq!(
            drv.binding(&d),
            VolumeBinding::File {
                path: tmp.path().join("gone.qcow2").to_string_lossy().into_owned(),
                format: DiskFormat::Qcow2,
                backing_files: false,
                lock: None,
            }
        );
    }
}
