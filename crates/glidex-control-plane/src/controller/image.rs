//! The image controller (spec/12-reconciliation.md §10.2): supervises
//! downloads (resuming one whose task is gone), downloads a failed image
//! again once asked to (`retry_seq`), and notices a missing file. A ready
//! image whose file disappears is never downloaded again: catalog URLs
//! point at "current/latest", and a different file would sit under the
//! linked disks written against the old one.

use crate::controller::queue::Key;
use crate::images::{DiskPhase, ImageStatus};
use crate::state::{VmManager, VmManagerError};
use crate::store::{Event, EventKind, event_key};
use std::time::Duration;

type Next = Result<Option<Duration>, VmManagerError>;

/// How long a VM-owned kernel image is kept before it may go unused.
const OWNED_KERNEL_GRACE_SECS: u64 = 300;

impl VmManager {
    pub(crate) fn image_event(
        &self,
        id: &str,
        kind: EventKind,
        reason: &str,
        message: impl Into<String>,
    ) {
        let _ = self.store.push_event(
            &event_key("image", id),
            Event::new("controller", kind, reason, message),
        );
    }

    /// Before image `img`'s files go from this node: each ready image
    /// published from it is linked here, where this node has the files, and
    /// in a cluster its copy recorded, so it doesn't go missing with them.
    async fn keep_published_from(&self, img: &crate::images::Image) -> Result<(), VmManagerError> {
        for p in self.images.list_images() {
            let from_it = matches!(
                &p.source,
                crate::images::ImageSource::Published { image_id, .. } if *image_id == img.id
            );
            if !from_it || p.deletion_requested_at.is_some() || p.status != ImageStatus::Ready {
                continue;
            }
            if self.images.link_published(&p)? && self.cluster().is_some() {
                self.reconcile_image_cache(&p).await?;
            }
        }
        Ok(())
    }

    /// One round for image `id`.
    pub async fn reconcile_image(&self, id: &str) -> Next {
        let Ok(mut img) = self.images.get_image(id) else {
            return Ok(None);
        };
        let leads = self.store.database().can_write();
        if leads && self.cluster().is_some() {
            self.prune_departed_copies(&mut img)?;
        }
        if img.deletion_requested_at.is_some() {
            // Images published from it keep its bytes: linked here before
            // its files go (spec/36-image-service.md §4).
            self.keep_published_from(&img).await?;
            // Copies in shared datastores go too (24-storage.md S9), and this
            // node's image volumes in lvm datastores (§11.1): no linked disk
            // uses them any more.
            self.drop_store_copies(&img)?;
            let m = self.arc();
            let image = img.id.clone();
            // Every volume of the image goes: every recorded clone.
            let trashed = self.trashed_clones(&img, None);
            let _ =
                tokio::task::spawn_blocking(move || m.drop_image_volumes(&image, &trashed)).await;
            // Every node's copy goes first (§9.2); the record is the leader's to remove.
            if self.cluster().is_some() {
                self.drop_image_cache(&img)?;
                if !leads {
                    return Ok(None);
                }
                if self
                    .image_caches(&img.id)
                    .iter()
                    .any(|(n, _)| *n != self.local_node_id())
                    || !self.store_copies(&img.id).is_empty()
                {
                    return Ok(Some(Duration::from_secs(5)));
                }
            }
            // The `image.download` and `image.file` finalizers (§6.3).
            if self.images.finish_image_delete(&img.id)? {
                self.image_event(&img.id, EventKind::Normal, "Deleted", "");
            }
            return Ok(None);
        }
        // A node that doesn't write the catalog keeps only its copy, and
        // those of shared datastores it needs.
        if !leads {
            // A kernel the leader asked this node to extract (§10.2).
            if img.status == ImageStatus::Extracting
                && img.extract_node.as_deref() == Some(self.local_node_id().as_str())
            {
                return self.extract_for_leader(&img);
            }
            let own = self.reconcile_image_cache(&img).await?;
            let stores = self.reconcile_store_copies(&img).await?;
            return Ok(own.or(stores));
        }
        let extracted = matches!(img.source, crate::images::ImageSource::Extracted { .. });
        // A kernel extracted from a VM's disk goes once no VM boots it or
        // keeps it to go back to (spec/23-kernel-boot.md K12); not while young,
        // so a new one isn't lost before its VM records it.
        if img.owner.is_some()
            && !matches!(img.status, ImageStatus::Extracting)
            && crate::images::now().saturating_sub(img.created_at) > OWNED_KERNEL_GRACE_SECS
            && !self
                .vms
                .read()
                .await
                .values()
                .any(|v| v.uses_boot_image(&img.id))
        {
            self.images.request_image_delete(&img.id)?;
            self.image_event(
                &img.id,
                EventKind::Normal,
                "Unused",
                "no VM boots this kernel any more",
            );
            return Ok(Some(Duration::from_secs(1)));
        }
        match img.status.clone() {
            // A kernel extraction (spec/23-kernel-boot.md §10), resumed if its
            // task is gone (a restart).
            ImageStatus::Extracting => self.lead_extraction(&mut img),
            // An upload ends when it is finished, or 24 h after it started
            // (spec/36-image-service.md §5): then it goes with its record.
            ImageStatus::Uploading => {
                let age = crate::images::now().saturating_sub(img.created_at);
                if age < crate::images::upload::EXPIRY_SECS {
                    return Ok(Some(Duration::from_secs(
                        (crate::images::upload::EXPIRY_SECS - age).clamp(1, 600),
                    )));
                }
                self.images.request_image_delete(&img.id)?;
                self.image_event(
                    &img.id,
                    EventKind::Warning,
                    "UploadExpired",
                    "the upload wasn't finished within 24 hours",
                );
                Ok(Some(Duration::from_secs(1)))
            }
            ImageStatus::Downloading { .. } | ImageStatus::Verifying => {
                if !self.images.download_running(&img.id) {
                    tracing::info!(image = %img.name, "resuming image download");
                    self.images.spawn_download(img.id.clone());
                }
                Ok(Some(Duration::from_secs(10)))
            }
            ImageStatus::Failed { .. } if img.retry_seq > img.applied_retry_seq => {
                img.applied_retry_seq = img.retry_seq;
                img.status = if extracted {
                    ImageStatus::Extracting
                } else {
                    ImageStatus::Downloading {
                        received_bytes: 0,
                        total_bytes: None,
                    }
                };
                let _ = std::fs::remove_file(self.images.part_path(&img.id));
                let _ = std::fs::remove_file(self.images.initrd_part_path(&img.id));
                // Placed again (§10.2): the node that tried forgets its result.
                // One from a VM's disk runs where the disk is, again.
                if let Some(node) = img.extract_node.clone() {
                    self.put_cache_row_of(&img.id, &node, None)?;
                    if !img.extracted_from_disk() {
                        img.extract_node = None;
                    }
                }
                self.images.put_image(&img)?;
                self.image_event(
                    &img.id,
                    EventKind::Normal,
                    "Retrying",
                    format!(
                        "{} {}",
                        if extracted { "extraction" } else { "download" },
                        img.retry_seq
                    ),
                );
                if extracted {
                    return Ok(Some(Duration::from_secs(1)));
                }
                self.images.spawn_download(img.id.clone());
                Ok(Some(Duration::from_secs(10)))
            }
            ImageStatus::Failed { .. } => Ok(None),
            ImageStatus::Ready => {
                // Linked disks on a hyperstor datastore, whose clones are
                // purged with the volume (spec/36-image-service.md I15).
                if self.note_linked_disks(&mut img) {
                    self.images.put_image(&img)?;
                }
                // Copies on chosen nodes, copies let go (§9.2.2).
                let tending = if self.cluster().is_some() {
                    self.tend_image_copies(&mut img).await?
                } else {
                    false
                };
                let again =
                    |n: Next| -> Next { n.map(|d| d.or(tending.then(|| Duration::from_secs(10)))) };
                if self.cluster().is_some()
                    && !self.images.image_file(&img).exists()
                    && self.held_elsewhere(&img.id)
                {
                    // Another node, or the images' home, has the file: this
                    // leader fetches it only if it needs it.
                    let own = self.reconcile_image_cache(&img).await?;
                    let stores = self.reconcile_store_copies(&img).await?;
                    return again(Ok(own.or(stores)));
                }
                // A published image's files are linked where its project
                // image's are: here, or by the nodes that have them;
                // missing once the project image is gone and no node linked them.
                if let crate::images::ImageSource::Published { image_id, .. } = &img.source
                    && !self.images.image_file(&img).exists()
                {
                    match self.images.link_published(&img) {
                        Ok(true) => {}
                        Err(e) => return Err(e.into()),
                        Ok(false)
                            if self.cluster().is_some()
                                && self.images.get_image(image_id).is_ok() =>
                        {
                            return Ok(Some(Duration::from_secs(5)));
                        }
                        Ok(false) => {}
                    }
                }
                if !self.images.image_file(&img).exists() {
                    img.status = ImageStatus::Missing;
                    self.images.put_image(&img)?;
                    self.image_event(
                        &img.id,
                        EventKind::Warning,
                        "FileMissing",
                        "the image's file is gone; it is not downloaded again",
                    );
                    return Ok(None);
                }
                if self.cluster().is_some() {
                    self.reconcile_image_cache(&img).await?;
                }
                let stores = self.reconcile_store_copies(&img).await?;
                let again = |n: Next| again(n.map(|d| d.or(stores)));
                // Disks waiting for it.
                for d in self.images.list_disks() {
                    if d.phase == DiskPhase::Pending
                        && matches!(&d.origin, crate::images::DiskOrigin::Image { image_id, .. } if *image_id == img.id)
                    {
                        self.queue.add(Key::Disk(d.id.clone()));
                    }
                }
                again(Ok(None))
            }
            ImageStatus::Missing => {
                if self.images.image_file(&img).exists() {
                    img.status = ImageStatus::Ready;
                    self.images.put_image(&img)?;
                    self.image_event(
                        &img.id,
                        EventKind::Normal,
                        "FileFound",
                        "the image's file is back",
                    );
                } else if self.cluster().is_some() && self.held_elsewhere(&img.id) {
                    // Another node, or the images' home, has it (§9.2.2).
                    img.status = ImageStatus::Ready;
                    self.images.put_image(&img)?;
                    self.image_event(
                        &img.id,
                        EventKind::Normal,
                        "FileFound",
                        "another node has a copy",
                    );
                    return Ok(Some(Duration::from_secs(1)));
                }
                Ok(None)
            }
        }
    }

    /// `POST /images/{id}/retry`: download a failed image again (D19). With
    /// import operations on, the retry is a new `import-image` operation,
    /// started as `actor`'s in the image's write that asks it
    /// (spec/34-operations.md D28, D29); a retry of an image whose pull is
    /// in flight answers that pull's operation (D6). Refused while the
    /// operation of the pull that failed hasn't ended yet (one per image).
    pub fn retry_image(
        &self,
        key: &str,
        actor: &str,
    ) -> Result<
        (
            crate::images::ImageResponse,
            Option<(crate::operations::Op, bool)>,
        ),
        VmManagerError,
    > {
        let mut img = self.images.get_image(key)?;
        if img.deletion_requested_at.is_some() {
            return Err(crate::images::ImageError::InvalidImage(format!(
                "image {} is being deleted",
                img.name
            ))
            .into());
        }
        let ops_on = self.import_operations_supported();
        let ops_err = |e: crate::operations::Error| VmManagerError::PersistenceError(e.to_string());
        let mut operation = None;
        if matches!(img.status, ImageStatus::Failed { .. }) {
            if img.retry_pending() {
                // Asked already: the same retry (D6).
                operation = self.running_pull(&img)?.map(|o| (o, false));
            } else {
                let target = crate::operations::image_target(&img.id);
                if ops_on
                    && let Some(op) = self.operations().running_on(&target).map_err(ops_err)?
                {
                    return Err(VmManagerError::ImagePulling {
                        message: format!(
                            "image {}'s last pull hasn't ended yet; retry in a moment",
                            img.name
                        ),
                        operation: Some(op.meta.id),
                    });
                }
                img.retry_seq = img.retry_seq.max(img.applied_retry_seq) + 1;
                let op = ops_on.then(|| {
                    crate::operations::new_op(
                        crate::operations::Work::ImportImage {
                            image: img.id.clone(),
                            kernel: None,
                        },
                        target,
                        actor.to_string(),
                        crate::operations::Scope::default(),
                        None,
                        glidex_ops::now_ms(),
                    )
                });
                img.operation = op.as_ref().map(|o| o.meta.id.clone());
                self.images.put_image_with(&img, op.as_ref())?;
                if op.is_some() {
                    self.operations().wake();
                }
                operation = op.map(|o| (o, true));
            }
            let _ = self.store.push_event(
                &event_key("image", &img.id),
                Event::new("api", EventKind::Normal, "RetryRequested", ""),
            );
            self.queue.add(Key::Image(img.id.clone()));
        } else if matches!(
            img.status,
            ImageStatus::Downloading { .. } | ImageStatus::Verifying
        ) {
            if ops_on {
                operation = self.running_pull(&img)?.map(|o| (o, false));
            }
        } else {
            return Err(crate::images::ImageError::InvalidImage(format!(
                "image {} has not failed ({:?})",
                img.name, img.status
            ))
            .into());
        }
        Ok((self.images.image_response(&img, false), operation))
    }
}
