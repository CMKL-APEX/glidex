//! Uploads into a project (spec/36-image-service.md I4, §5): the bytes of
//! an upload session, staged on one node.
//!
//! The session is the image's record ([`Image::upload`]), written when it
//! starts and when it ends (I11). Its bytes go to `<image dir>/uploads/<id>.part`
//! on the node it names, a range at a time, and the ranges received to
//! `<id>.ranges` beside it, never to the replicated store. Finishing checks
//! that every byte came, computes the sha256 over the whole file, and gives
//! it to the confined check (I5) as a download is.

use super::qemu_img::DiskFormat;
use super::{FileMeta, Image, ImageError, ImageManager, ImageStatus, safe_stem};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::Arc;

/// The most one `PUT` may carry: well under what a server forwards to the
/// leader whole (32 MiB).
pub const MAX_RANGE: u64 = 16 << 20;
/// A session not finished by then is ended, with its image (§5).
pub const EXPIRY_SECS: u64 = 24 * 3600;

/// What finishing an upload made of it: what the image's record takes
/// (sent from the staging node to the leader when they differ).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Finished {
    pub virtual_size: u64,
    pub file_size: u64,
    pub sha256: String,
    pub format: DiskFormat,
    #[serde(default)]
    pub kernel_release: Option<String>,
    #[serde(default)]
    pub initrd: Option<FileMeta>,
}

impl Finished {
    /// `img` as it is once finished: `Ready`, its session ended.
    pub fn apply(self, img: &mut Image) {
        img.virtual_size_bytes = self.virtual_size;
        img.file_size_bytes = self.file_size;
        img.sha256 = self.sha256;
        img.format = self.format;
        if img.is_kernel() {
            img.kernel_release = self.kernel_release;
            img.initrd = self.initrd;
        }
        img.status = ImageStatus::Ready;
        img.upload = None;
    }
}

/// What an upload has received so far.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UploadState {
    /// Half-open byte ranges `[start, end)`, merged and in order.
    pub received: Vec<(u64, u64)>,
    pub received_bytes: u64,
    pub size_bytes: u64,
}

/// `ranges` with `[start, end)` added, merged and in order.
pub fn merge(mut ranges: Vec<(u64, u64)>, start: u64, end: u64) -> Vec<(u64, u64)> {
    if start < end {
        ranges.push((start, end));
    }
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// The first gap in `ranges` below `size`, if any.
pub fn first_gap(ranges: &[(u64, u64)], size: u64) -> Option<(u64, u64)> {
    let mut at = 0;
    for &(s, e) in ranges {
        if s > at {
            return Some((at, s.min(size)));
        }
        at = at.max(e);
    }
    (at < size).then_some((at, size))
}

impl ImageManager {
    fn upload_dir(&self) -> PathBuf {
        self.settings.image_dir.join("uploads")
    }

    fn upload_part(&self, id: &str) -> PathBuf {
        crate::paths::file_in(&self.upload_dir(), &format!("{}.part", safe_stem(id)))
    }

    fn upload_ranges(&self, id: &str) -> PathBuf {
        crate::paths::file_in(&self.upload_dir(), &format!("{}.ranges", safe_stem(id)))
    }

    fn read_ranges(&self, id: &str) -> Vec<(u64, u64)> {
        std::fs::read(self.upload_ranges(id))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// What image `img`'s upload has received, on its staging node.
    pub fn upload_state(&self, img: &Image) -> Result<UploadState, ImageError> {
        let size = uploading(img)?;
        let received = self.read_ranges(&img.id);
        Ok(UploadState {
            received_bytes: received.iter().map(|(s, e)| e - s).sum(),
            received,
            size_bytes: size,
        })
    }

    /// Writes `bytes` at `offset` of image `img`'s upload, on its staging
    /// node, and notes the range. A range received before is written again
    /// (a retry).
    pub fn upload_range(
        &self,
        img: &Image,
        offset: u64,
        bytes: &[u8],
    ) -> Result<UploadState, ImageError> {
        let size = uploading(img)?;
        let len = bytes.len() as u64;
        if len == 0 || len > MAX_RANGE {
            return Err(ImageError::InvalidImage(format!(
                "a range is 1 byte to {} MiB",
                MAX_RANGE >> 20
            )));
        }
        let end = offset
            .checked_add(len)
            .filter(|e| *e <= size)
            .ok_or_else(|| {
                ImageError::InvalidImage(format!(
                    "bytes {offset}–{} are past the upload's {size} bytes",
                    offset.saturating_add(len)
                ))
            })?;
        let _one = self.upload_lock(&img.id);
        let dir = self.upload_dir();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| ImageError::Io(format!("{}: {}", dir.display(), e)))?;
        let part = self.upload_part(&img.id);
        let io = |e: std::io::Error| ImageError::Io(format!("{}: {}", part.display(), e));
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&part)
            .map_err(io)?;
        f.write_all_at(bytes, offset).map_err(io)?;
        f.sync_data().map_err(io)?;
        // The data first, then the note that it came.
        let ranges = merge(self.read_ranges(&img.id), offset, end);
        let list = self.upload_ranges(&img.id);
        let tmp = list.with_extension("ranges.tmp");
        let body = serde_json::to_vec(&ranges).map_err(|e| ImageError::Io(e.to_string()))?;
        let mut t = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(io)?;
        t.write_all(&body).map_err(io)?;
        t.sync_all().map_err(io)?;
        std::fs::rename(&tmp, &list).map_err(io)?;
        Ok(UploadState {
            received_bytes: ranges.iter().map(|(s, e)| e - s).sum(),
            received: ranges,
            size_bytes: size,
        })
    }

    /// Ends image `img`'s upload on its staging node: every byte must have
    /// come; the sha256 is computed over the whole file and compared with
    /// the declared one; then the confined check (I5) takes it, as a
    /// download. The image's `qemu-img info` and sha256.
    pub async fn finish_upload_files(
        self: &Arc<Self>,
        img: &Image,
    ) -> Result<Finished, ImageError> {
        let size = uploading(img)?;
        let declared = match &img.source {
            super::ImageSource::Upload { declared_sha256 } => declared_sha256.clone(),
            _ => None,
        };
        let ranges = {
            let _one = self.upload_lock(&img.id);
            self.read_ranges(&img.id)
        };
        if let Some((s, e)) = first_gap(&ranges, size) {
            return Err(ImageError::InvalidImage(format!(
                "bytes {s}–{e} of the {size} haven't come: send them, then finish"
            )));
        }
        let part = self.upload_part(&img.id);
        let p = part.clone();
        let sha = tokio::task::spawn_blocking(move || super::download::sha256_of(&p))
            .await
            .map_err(|e| ImageError::Io(e.to_string()))??;
        let kernel = img.upload.as_ref().and_then(|u| u.kernel_bytes).is_some();
        if let Some(want) = declared
            && !kernel
            && !want.eq_ignore_ascii_case(&sha)
        {
            return Err(ImageError::InvalidImage(format!(
                "the upload's sha256 is {sha}, not the {want} declared"
            )));
        }
        if let Some(kernel_bytes) = img.upload.as_ref().and_then(|u| u.kernel_bytes) {
            return self.finish_kernel_upload(img, kernel_bytes, sha).await;
        }
        // From here the download's steps take it: its `.part`, its check.
        std::fs::rename(&part, self.part_path(&img.id))
            .map_err(|e| ImageError::Io(format!("{}: {}", part.display(), e)))?;
        let _ = std::fs::remove_file(self.upload_ranges(&img.id));
        let (info, sha) = self
            .verify_and_install(&img.id, sha, self.settings.max_image_size)
            .await?;
        Ok(Finished {
            virtual_size: info.virtual_size,
            file_size: info.actual_size,
            sha256: sha,
            format: DiskFormat::Qcow2,
            kernel_release: None,
            initrd: None,
        })
    }

    /// A kernel upload's end (spec/36-image-service.md §4): the kernel and
    /// the initramfs after it are split into the files a pulled kernel
    /// image has, each checked against the digest declared for it, then
    /// installed with a pulled kernel's checks (its header and
    /// architecture, the size limits; 23-kernel-boot.md K8).
    async fn finish_kernel_upload(
        self: &Arc<Self>,
        img: &Image,
        kernel_bytes: u64,
        whole_sha: String,
    ) -> Result<Finished, ImageError> {
        let mgr = self.clone();
        let img = img.clone();
        tokio::task::spawn_blocking(move || {
            let part = mgr.upload_part(&img.id);
            let io = |p: &std::path::Path, e: std::io::Error| {
                ImageError::Io(format!("{}: {}", p.display(), e))
            };
            let size = std::fs::metadata(&part).map_err(|e| io(&part, e))?.len();
            let initrd_len = size.saturating_sub(kernel_bytes);
            // The initramfs's bytes go to its own file; the kernel's stay.
            let initrd = if initrd_len > 0 {
                let to = mgr.initrd_part_path(&img.id);
                let mut from = std::fs::File::open(&part).map_err(|e| io(&part, e))?;
                std::io::Seek::seek(&mut from, std::io::SeekFrom::Start(kernel_bytes))
                    .map_err(|e| io(&part, e))?;
                let mut out = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&to)
                    .map_err(|e| io(&to, e))?;
                std::io::copy(&mut from, &mut out).map_err(|e| io(&to, e))?;
                out.sync_all().map_err(|e| io(&to, e))?;
                let sha = super::download::sha256_of(&to)?;
                if let Some(want) = &img.download.initrd_sha256
                    && !want.eq_ignore_ascii_case(&sha)
                {
                    return Err(ImageError::InvalidImage(format!(
                        "the initramfs's sha256 is {sha}, not the {want} declared"
                    )));
                }
                Some(FileMeta {
                    sha256: sha,
                    size_bytes: initrd_len,
                })
            } else {
                None
            };
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&part)
                .map_err(|e| io(&part, e))?;
            f.set_len(kernel_bytes).map_err(|e| io(&part, e))?;
            f.sync_all().map_err(|e| io(&part, e))?;
            drop(f);
            let ksha = if initrd.is_some() {
                super::download::sha256_of(&part)?
            } else {
                whole_sha
            };
            if let super::ImageSource::Upload {
                declared_sha256: Some(want),
            } = &img.source
                && !want.eq_ignore_ascii_case(&ksha)
            {
                return Err(ImageError::InvalidImage(format!(
                    "the kernel's sha256 is {ksha}, not the {want} declared"
                )));
            }
            std::fs::rename(&part, mgr.part_path(&img.id)).map_err(|e| io(&part, e))?;
            let _ = std::fs::remove_file(mgr.upload_ranges(&img.id));
            let k = mgr.install_kernel(&img.id, img.arch, ksha, initrd)?;
            Ok(Finished {
                virtual_size: k.size,
                file_size: k.size + k.initrd.as_ref().map_or(0, |i| i.size_bytes),
                sha256: k.sha256,
                format: DiskFormat::Raw,
                kernel_release: k.release,
                initrd: k.initrd,
            })
        })
        .await
        .map_err(|e| ImageError::Io(e.to_string()))?
    }

    /// Removes the staged files of uploads that have ended (finished,
    /// cancelled, expired or deleted).
    pub fn sweep_uploads(&self) {
        let Ok(entries) = std::fs::read_dir(self.upload_dir()) else {
            return;
        };
        let images = glidex_raftstore::wait::read(&self.images).unwrap();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.split('.').next().unwrap_or_default();
            let live = images
                .get(id)
                .is_some_and(|i| i.status == ImageStatus::Uploading && i.upload.is_some());
            if !live {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    fn upload_lock(&self, id: &str) -> UploadGuard<'_> {
        let m = &self.upload_locks;
        loop {
            let mut held = m.lock().unwrap();
            if held.insert(id.to_string()) {
                return UploadGuard {
                    set: m,
                    id: id.to_string(),
                };
            }
            drop(held);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// One writer of an upload's files at a time.
struct UploadGuard<'a> {
    set: &'a std::sync::Mutex<std::collections::HashSet<String>>,
    id: String,
}

impl Drop for UploadGuard<'_> {
    fn drop(&mut self) {
        self.set.lock().unwrap().remove(&self.id);
    }
}

/// The upload's declared size, if `img` is being uploaded.
fn uploading(img: &Image) -> Result<u64, ImageError> {
    match (&img.status, &img.upload) {
        (ImageStatus::Uploading, Some(u)) => Ok(u.size_bytes),
        _ => Err(ImageError::NotReady(format!(
            "image {} isn't being uploaded",
            img.name
        ))),
    }
}

use std::os::unix::fs::DirBuilderExt;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_merge_and_gaps_are_found() {
        let r = merge(vec![], 10, 20);
        let r = merge(r, 0, 5);
        let r = merge(r, 5, 10);
        assert_eq!(r, [(0, 20)]);
        let r = merge(r, 30, 40);
        assert_eq!(r, [(0, 20), (30, 40)]);
        assert_eq!(first_gap(&r, 40), Some((20, 30)));
        let r = merge(r, 15, 35);
        assert_eq!(r, [(0, 40)]);
        assert_eq!(first_gap(&r, 40), None);
        assert_eq!(first_gap(&r, 50), Some((40, 50)));
        assert_eq!(first_gap(&[], 8), Some((0, 8)));
        assert_eq!(
            merge(vec![(0, 4)], 2, 2),
            [(0, 4)],
            "an empty range adds nothing"
        );
    }
}
