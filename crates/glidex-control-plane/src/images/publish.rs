//! Publishing a project image as a cluster image (spec/36-image-service.md
//! §4): a new image, everyone's, with the same bytes. Its files are hard
//! links of the project image's, made on each node that has those, so
//! nothing is copied; deleting either image removes only its own links.

use super::{Image, ImageError, ImageManager, ImageSource, ImageStatus, validate_name};
use std::path::Path;

impl ImageManager {
    /// Record `src` (a ready project image) as cluster image `name`, with
    /// its files linked here when this node has them. Every other node
    /// that has them links them as it reconciles the new image
    /// ([`link_published`](Self::link_published)).
    pub fn publish_image(&self, src: &str, name: &str) -> Result<Image, ImageError> {
        let from = self.get_image(src)?;
        let Some(project) = from.project.clone() else {
            return Err(ImageError::InvalidImage(format!(
                "{} is a cluster image already",
                from.name
            )));
        };
        if from.deletion_requested_at.is_some() || !matches!(from.status, ImageStatus::Ready) {
            return Err(ImageError::NotReady(format!(
                "{} is not ready: only a ready image is published",
                from.name
            )));
        }
        validate_name("image", name)?;
        // No image may have the name, a project's included (I2): a bare
        // name never means two images.
        if let Some(other) = glidex_raftstore::wait::read(&self.images)
            .unwrap()
            .values()
            .find(|i| i.name == name)
        {
            return Err(ImageError::AlreadyExists(match &other.project {
                Some(_) => format!("a project image is named {name}: publish under another name"),
                None => format!("a cluster image is named {name}"),
            }));
        }
        let img = Image {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            source: ImageSource::Published {
                image_id: from.id.clone(),
                project,
                verified: from.verified(),
            },
            created_at: super::now(),
            download: Default::default(),
            retry_seq: 0,
            applied_retry_seq: 0,
            deletion_requested_at: None,
            pinned: Vec::new(),
            release: Vec::new(),
            linked_disks: Vec::new(),
            linked_disk_datastores: Default::default(),
            keep_server_copy: true,
            for_image: None,
            owner: None,
            extract_node: None,
            operation: None,
            project: None,
            shared_with: Vec::new(),
            upload: None,
            ..from
        };
        self.link_published(&img)?;
        if let Err(e) = self.insert_image(&img) {
            for (_, f) in self.image_files(&img) {
                let _ = std::fs::remove_file(f);
            }
            return Err(e);
        }
        Ok(img)
    }

    /// For a published image: link its files to its project image's, when
    /// this node has those and not yet its own. `true` once its main file
    /// is here.
    pub fn link_published(&self, img: &Image) -> Result<bool, ImageError> {
        let ImageSource::Published { image_id, .. } = &img.source else {
            return Ok(false);
        };
        let ours = self.image_files(img);
        if ours.iter().all(|(_, f)| f.exists()) {
            return Ok(true);
        }
        let Ok(from) = self.get_image(image_id) else {
            return Ok(false);
        };
        let theirs = self.image_files(&from);
        if !theirs.iter().any(|(p, f)| *p == "main" && f.exists()) {
            return Ok(false);
        }
        for (part, dest) in &ours {
            let Some((_, src)) = theirs.iter().find(|(p, _)| p == part) else {
                continue;
            };
            if src.exists() && !dest.exists() {
                link_or_copy(src, dest)?;
            }
        }
        Ok(true)
    }
}

/// `dest` as a hard link of `src`, or a copy where a link can't be made,
/// put in place whole.
fn link_or_copy(src: &Path, dest: &Path) -> Result<(), ImageError> {
    let tmp = dest.with_extension("publish.part");
    let _ = std::fs::remove_file(&tmp);
    std::fs::hard_link(src, &tmp)
        .or_else(|_| std::fs::copy(src, &tmp).map(|_| ()))
        .and_then(|()| std::fs::rename(&tmp, dest))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            ImageError::Io(format!(
                "linking {} to {}: {e}",
                src.display(),
                dest.display()
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::ImageSettings;
    use crate::store::Db;
    use std::os::unix::fs::MetadataExt as _;
    use std::sync::Arc;

    /// A ready project image published: a cluster image of its bytes, the
    /// file a link of the project image's; refused for a name any image
    /// has, for a cluster image and for an image not ready.
    #[test]
    fn a_published_image_links_the_project_images_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("t.db")).unwrap());
        let mgr = ImageManager::new(db, ImageSettings::from_env(dir.path())).unwrap();
        let record = |id: &str, name: &str, project: Option<&str>, state: &str| -> Image {
            serde_json::from_value(serde_json::json!({
                "id": id, "name": name, "project": project,
                "source": {"kind": "upload", "declared_sha256": "ab"},
                "status": {"state": state}, "format": "qcow2",
                "virtual_size_bytes": 4, "file_size_bytes": 4, "sha256": "ab",
                "arch": "x86_64", "created_at": 1,
            }))
            .unwrap()
        };
        mgr.insert_image(&record("c1", "base", None, "ready"))
            .unwrap();
        mgr.insert_image(&record("a1", "mine", Some("pa"), "ready"))
            .unwrap();
        mgr.insert_image(&record("u1", "coming", Some("pa"), "uploading"))
            .unwrap();
        let src = mgr.image_path("a1");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, b"qcow").unwrap();

        for (from, name) in [("a1", "mine"), ("a1", "base"), ("c1", "other"), ("u1", "x")] {
            assert!(mgr.publish_image(from, name).is_err(), "{from} as {name}");
        }
        assert!(matches!(
            mgr.publish_image("a1", "mine"),
            Err(ImageError::AlreadyExists(_))
        ));

        let img = mgr.publish_image("a1", "shared-base").unwrap();
        assert_eq!(img.project, None);
        assert_eq!((img.sha256.as_str(), img.file_size_bytes), ("ab", 4));
        assert!(img.verified(), "as verified as the project image");
        assert!(
            matches!(&img.source, ImageSource::Published { image_id, project, .. } if image_id == "a1" && project == "pa")
        );
        let dest = mgr.image_file(&img);
        assert_eq!(
            std::fs::metadata(&dest).unwrap().ino(),
            std::fs::metadata(&src).unwrap().ino(),
            "a link, not a copy"
        );
        assert_eq!(mgr.get_image("shared-base").unwrap().id, img.id);

        // A node without the link makes it; deleting the project image's
        // file leaves the cluster image's.
        std::fs::remove_file(&dest).unwrap();
        assert!(mgr.link_published(&img).unwrap());
        std::fs::remove_file(&src).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"qcow");
        std::fs::remove_file(&dest).unwrap();
        assert!(!mgr.link_published(&img).unwrap(), "nothing to link from");
    }
}
