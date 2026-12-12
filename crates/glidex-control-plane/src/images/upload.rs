//! Uploads into a project (spec/36-image-service.md I4, §5): the bytes of
//! an upload session, staged on one node.
//!
//! The session is the image's record ([`Image::upload`]), written when it
//! starts and when it ends (I11). Its bytes go to `<image dir>/uploads/<id>.part`
//! on the node it names, a range at a time, and the ranges received to
//! `<id>.ranges` beside it, never to the replicated store. Finishing checks
//! that every byte came, computes the sha256 over the whole file, and gives
//! it to the confined check (I5) as a download is.

use super::{Image, ImageError, ImageManager, ImageStatus, qemu_img::ImgInfo, safe_stem};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::Arc;

/// The most one `PUT` may carry: well under what a server forwards to the
/// leader whole (32 MiB).
pub const MAX_RANGE: u64 = 16 << 20;
/// A session not finished by then is ended, with its image (§5).
pub const EXPIRY_SECS: u64 = 24 * 3600;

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
    ) -> Result<(ImgInfo, String), ImageError> {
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
        if let Some(want) = declared
            && !want.eq_ignore_ascii_case(&sha)
        {
            return Err(ImageError::InvalidImage(format!(
                "the upload's sha256 is {sha}, not the {want} declared"
            )));
        }
        // From here the download's steps take it: its `.part`, its check.
        std::fs::rename(&part, self.part_path(&img.id))
            .map_err(|e| ImageError::Io(format!("{}: {}", part.display(), e)))?;
        let _ = std::fs::remove_file(self.upload_ranges(&img.id));
        self.verify_and_install(&img.id, sha, self.settings.max_image_size)
            .await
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
