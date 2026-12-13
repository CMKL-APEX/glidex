//! Copies of images in shared datastores (spec/24-storage.md S8, S9): a linked
//! disk on a shared datastore overlays the datastore's own copy of its
//! image, `<path>/images/<image-id>.qcow2`, which every node reaching the
//! datastore sees. `image_caches/<image>/ds:<datastore>` says where one is,
//! beside the per-node rows (`image_cache.rs`).
//!
//! The copy is made by a worker that needs it (a node making a linked disk
//! there), under the datastore's lock for that image, from this node's own
//! copy when it has one, else from a node that does; it is checked against
//! the image's digest before it is used.
//!
//! With the images' home set to a shared datastore
//! (spec/36-image-service.md I6, §7), every ready disk image has a copy
//! there too, made by a node that holds its file and reaches the home, at
//! most `GLIDEX_MAX_DOWNLOADS` at a time. It is kept while the datastore is
//! the home; once another is, it goes when no linked disk there uses it.
//!
//! A hyperstor home's copy is the image's volume (I12), raw, made by the
//! leader and recorded with its raw content's sha256 (I13).

use super::image_cache::{CachePhase, CacheRow};
use crate::datastore::record::{self, Datastore};
use crate::images::{CloneMode, DiskOrigin, DiskPhase, Image, ImageError, ImageKind, ImageStatus};
use crate::state::{VmManager, VmManagerError};
use crate::store::{Origin, TableId};
use redb::ReadableTable as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The key part that names a datastore rather than a node.
pub const DS_PREFIX: &str = "ds:";

/// `make_store_copy`'s answer when another node holds the lock.
const BUSY: &str = "another node is copying it";

type Next = Result<Option<Duration>, VmManagerError>;

fn persistence(e: impl std::fmt::Display) -> VmManagerError {
    VmManagerError::PersistenceError(e.to_string())
}

impl VmManager {
    /// The shared datastores holding a copy of `image`: `(datastore, row)`.
    pub fn store_copies(&self, image: &str) -> Vec<(String, CacheRow)> {
        let db = self.store.database();
        let Ok(txn) = db.begin_read() else {
            return Vec::new();
        };
        let Ok(t) = txn.open_table(TableId::ImageCaches.definition()) else {
            return Vec::new();
        };
        let prefix = format!("{image}/{DS_PREFIX}");
        let mut out = Vec::new();
        if let Ok(it) = t.range(prefix.as_str()..format!("{prefix}~").as_str()) {
            for r in it.flatten() {
                if let Ok(row) = serde_json::from_slice::<CacheRow>(r.1.value()) {
                    out.push((r.0.value()[prefix.len()..].to_string(), row));
                }
            }
        }
        out
    }

    /// Write (or, with `None`, remove) the row of `ds`'s copy of `image`.
    /// A node writes it as status, which the leader takes from a node that
    /// reaches `ds` (`check_status_write`).
    fn put_store_row(
        &self,
        image: &str,
        ds: &str,
        row: Option<&CacheRow>,
    ) -> Result<(), VmManagerError> {
        let key = format!("{image}/{DS_PREFIX}{ds}");
        self.store
            .database()
            .write(Origin::Controller, |tx| -> Result<(), VmManagerError> {
                let mut t = tx
                    .open_table(TableId::ImageCaches.definition())
                    .map_err(persistence)?;
                match row {
                    Some(r) => t
                        .insert(
                            key.as_str(),
                            serde_json::to_vec(r).map_err(persistence)?.as_slice(),
                        )
                        .map_err(persistence)?,
                    None => {
                        t.remove(key.as_str()).map_err(persistence)?;
                    }
                }
                Ok(())
            })
    }

    /// This node's path to `ds`'s copy of image `id`.
    pub(crate) fn store_image_path(&self, ds: &Datastore, id: &str) -> PathBuf {
        ds.image_copy_path(&self.local_node_id(), id)
    }

    /// The images' home: a datastore holding image files (`shared-dir`),
    /// or a hyperstor one holding image volumes (I12).
    pub(crate) fn images_home(&self) -> Option<Datastore> {
        let db = self.store.database();
        let home = crate::image_settings::read(&db).home?;
        record::find(&db, &home)
            .ok()
            .flatten()
            .filter(|d| d.holds_image_files() || d.driver.is_hyperstor())
    }

    /// The images' home when it holds a ready copy of image `id`.
    pub(crate) fn ready_home_copy(&self, id: &str) -> Option<Datastore> {
        let home = self.images_home()?;
        self.store_copies(id)
            .iter()
            .any(|(d, r)| *d == home.id && r.phase == CachePhase::Ready)
            .then_some(home)
    }

    /// The shared datastores holding a ready copy of image `id`, the
    /// images' home first: each is the image's checked bytes.
    fn ready_store_copies(&self, id: &str) -> Vec<Datastore> {
        let db = self.store.database();
        let home = crate::image_settings::read(&db).home;
        let mut out: Vec<Datastore> = self
            .store_copies(id)
            .into_iter()
            .filter(|(_, r)| r.phase == CachePhase::Ready)
            .filter_map(|(d, _)| record::find(&db, &d).ok().flatten())
            .filter(|d| d.holds_image_files())
            .collect();
        out.sort_by_key(|d| home.as_deref() != Some(d.id.as_str()));
        out
    }

    /// A ready copy of image `id` in a shared datastore this node reaches,
    /// the home's first: what it fills its own copies from before asking
    /// another node (spec/36-image-service.md §7).
    pub(crate) fn shared_file_here(&self, id: &str) -> Option<PathBuf> {
        self.ready_store_copies(id)
            .into_iter()
            .filter(|ds| self.reaches(ds))
            .map(|ds| self.store_image_path(&ds, id))
            .find(|p| p.exists())
    }

    /// The nodes other than this one that reach a ready copy of image `id`
    /// in a shared datastore: each serves it (`image_file`).
    pub(crate) fn others_reaching_a_copy(&self, id: &str) -> Vec<String> {
        let me = self.local_node_id();
        let db = self.store.database();
        let mut out: Vec<String> = Vec::new();
        for ds in self.ready_store_copies(id) {
            for (n, r) in record::rows(&db, &ds.id).unwrap_or_default() {
                if r.reachable && n != me && !out.contains(&n) {
                    out.push(n);
                }
            }
        }
        out
    }

    /// Whether image `id` has a ready copy in a shared datastore, a file
    /// or a hyperstor volume.
    pub(crate) fn in_a_shared_store(&self, id: &str) -> bool {
        let db = self.store.database();
        self.store_copies(id).iter().any(|(d, r)| {
            r.phase == CachePhase::Ready && record::find(&db, d).ok().flatten().is_some()
        })
    }

    /// A ready raw copy of image `id` (a hyperstor home's volume, I12) this
    /// node reaches, the home's first: `(datastore, volume, raw sha256)`.
    pub(crate) fn raw_copy_here(&self, id: &str) -> Option<(Datastore, String, String)> {
        let db = self.store.database();
        let home = crate::image_settings::read(&db).home;
        let mut out: Vec<(Datastore, String, String)> = self
            .store_copies(id)
            .into_iter()
            .filter(|(_, r)| r.phase == CachePhase::Ready)
            .filter_map(|(d, r)| {
                let ds = record::find(&db, &d).ok().flatten()?;
                (ds.driver.is_hyperstor() && self.reaches(&ds)).then_some((
                    ds,
                    r.volume?,
                    r.raw_sha256?,
                ))
            })
            .collect();
        out.sort_by_key(|(d, _, _)| home.as_deref() != Some(d.id.as_str()));
        out.into_iter().next()
    }

    /// Whether this node reaches shared datastore `ds` (its last check).
    fn reaches(&self, ds: &Datastore) -> bool {
        record::rows(&self.store.database(), &ds.id)
            .unwrap_or_default()
            .get(&self.local_node_id())
            .is_some_and(|r| r.reachable)
    }

    /// Whether a linked disk on datastore `ds` comes from image `img`.
    fn linked_disks_on(&self, img: &str, ds: &str) -> bool {
        self.images.list_disks().iter().any(|d| {
            let linked = matches!(&d.origin, DiskOrigin::Image { image_id, mode: CloneMode::Linked } if image_id == img);
            linked && (d.datastore == ds || d.moving.as_ref().is_some_and(|m| m.datastore == ds))
        })
    }

    /// The shared datastores this node must put `img` in now: those where
    /// it makes a linked disk from it (its worker) and no ready copy is,
    /// and the images' home when this node holds the file and reaches it.
    fn stores_needing(&self, img: &Image) -> Vec<Datastore> {
        let db = self.store.database();
        let ready: Vec<String> = self
            .store_copies(&img.id)
            .into_iter()
            .filter(|(_, r)| r.phase == CachePhase::Ready)
            .map(|(d, _)| d)
            .collect();
        let mut out: Vec<Datastore> = Vec::new();
        for d in self.images.list_disks() {
            let linked = matches!(&d.origin, DiskOrigin::Image { image_id, mode: CloneMode::Linked } if *image_id == img.id);
            // Being made there, or moved there as an overlay (§8.3).
            let target = match &d.moving {
                Some(m) if !m.flatten => m.datastore.clone(),
                Some(_) => continue,
                None if matches!(d.phase, DiskPhase::Pending | DiskPhase::Creating) => {
                    d.datastore.clone()
                }
                None => continue,
            };
            if !linked
                || ready.contains(&target)
                || out.iter().any(|o| o.id == target)
                || !self.is_local_disk(&d)
            {
                continue;
            }
            if let Ok(Some(ds)) = record::find(&db, &target)
                && ds.holds_image_files()
            {
                out.push(ds);
            }
        }
        // A node holding the file makes the home's copy; once no node
        // does (they let theirs go, §7), one that reaches another shared
        // copy (a former home's) makes it from that.
        if let Some(home) = self.images_home()
            && home.holds_image_files()
            && !ready.contains(&home.id)
            && !out.iter().any(|o| o.id == home.id)
            && (self.images.image_path(&img.id).exists()
                || (!self.held_by_a_node(&img.id) && self.shared_file_here(&img.id).is_some()))
            && self.reaches(&home)
        {
            out.push(home);
        }
        out
    }

    /// The home's copy of `img` marked as such (one made for a linked disk
    /// before the home was set), and copies made for a home that no longer
    /// is one let go once no linked disk there uses them and the bytes are
    /// kept elsewhere: in the new home, or on a node.
    fn tend_home_copies(&self, img: &Image) -> Result<(), VmManagerError> {
        let db = self.store.database();
        let home = self.images_home().map(|d| d.id);
        for (ds_id, mut row) in self.store_copies(&img.id) {
            let is_home = home.as_deref() == Some(ds_id.as_str());
            if is_home && !row.home && row.phase == CachePhase::Ready {
                row.home = true;
                self.put_store_row(&img.id, &ds_id, Some(&row))?;
                continue;
            }
            if is_home || !row.home || self.linked_disks_on(&img.id, &ds_id) {
                continue;
            }
            if self.ready_home_copy(&img.id).is_none() && !self.held_by_any_node(&img.id) {
                continue;
            }
            let Some(ds) = record::find(&db, &ds_id).ok().flatten() else {
                continue;
            };
            if !self.reaches(&ds) {
                continue;
            }
            // A hyperstor home's copy is its image volume: deleted by the
            // leader, a server with the datastore's identity.
            if ds.driver.is_hyperstor() {
                if !db.can_write() {
                    continue;
                }
                let Some(d) = self
                    .images
                    .hyperstor_identity(&ds)
                    .and_then(|i| crate::datastore::hyperstor::HyperstorDriver::of(&ds, Some(i)))
                else {
                    continue;
                };
                // Deleted linked disks' clones, in the trash, hold it: purged
                // now that it is to go (I15).
                let trashed = self.trashed_clones(img);
                if let Err(e) = purge_clones(&d, &trashed) {
                    tracing::info!(image = %img.name, datastore = %ds.name, "purging the image volume's deleted clones: {}", e);
                }
                match d.delete_image_volume(&img.id) {
                    Ok(()) => {
                        tracing::info!(image = %img.name, datastore = %ds.name, "letting go of a former home's image volume");
                        self.put_store_row(&img.id, &ds_id, None)?;
                        self.forget_linked_disks(&img.id, &trashed)?;
                    }
                    // Clones still use it (S24).
                    Err(ImageError::Busy(e)) => {
                        tracing::info!(image = %img.name, datastore = %ds.name, "keeping a former home's image volume: {}", e);
                    }
                    Err(e) => {
                        tracing::warn!(image = %img.name, datastore = %ds.name, "removing a former home's image volume: {}", e);
                    }
                }
                continue;
            }
            tracing::info!(image = %img.name, datastore = %ds.name, "letting go of a former home's copy");
            let _ = std::fs::remove_file(self.store_image_path(&ds, &img.id));
            self.put_store_row(&img.id, &ds_id, None)?;
        }
        Ok(())
    }

    /// Put `img` in the shared datastores that need it here (S9). Every node
    /// runs this for a ready image.
    pub(crate) async fn reconcile_store_copies(&self, img: &Image) -> Next {
        if img.kind != ImageKind::Disk || !matches!(img.status, ImageStatus::Ready) {
            return Ok(None);
        }
        self.tend_home_copies(img)?;
        let mut again = None;
        if let Some(home) = self.images_home()
            && home.driver.is_hyperstor()
            && let Err(e) = self.make_home_volume(img, &home).await
        {
            tracing::warn!(image = %img.name, datastore = %home.name, "making the image's home volume: {}", e);
            again = Some(Duration::from_secs(30));
        }
        for ds in self.stores_needing(img) {
            match self.make_store_copy(img, &ds).await {
                Ok(()) => {
                    // The disks waiting for it.
                    for d in self.images.list_disks() {
                        if d.datastore == ds.id
                            && matches!(&d.origin, DiskOrigin::Image { image_id, .. } if *image_id == img.id)
                        {
                            self.queue
                                .add(crate::controller::queue::Key::Disk(d.id.clone()));
                        }
                    }
                }
                // Another node that reaches it is making it.
                Err(e) if e == BUSY => again = Some(Duration::from_secs(10)),
                Err(e) => {
                    tracing::warn!(image = %img.name, datastore = %ds.name, "copying the image into the datastore: {}", e);
                    again = Some(Duration::from_secs(10));
                }
            }
        }
        Ok(again)
    }

    /// Copy `img` into shared datastore `ds` and record it, unless another
    /// node is doing so (the lock), or did (the file, checked).
    async fn make_store_copy(&self, img: &Image, ds: &Datastore) -> Result<(), String> {
        let root = PathBuf::from(ds.path_for(&self.local_node_id()));
        let lock = crate::paths::file_in(
            &root.join(".locks"),
            &format!("image-{}.lock", crate::images::safe_stem(&img.id)),
        );
        let _held = match glidex_vm_shim::util::try_lock_file(&lock) {
            Ok(Some(f)) => f,
            Ok(None) => return Err(BUSY.into()),
            Err(e) => return Err(format!("{}: {e}", lock.display())),
        };
        let home = self.images_home().is_some_and(|h| h.id == ds.id);
        // Home copies of every image at once would be a storm of copies:
        // they take the download slots.
        let _slot = if home {
            Some(self.images.download_slot().await)
        } else {
            None
        };
        let dest = self.store_image_path(ds, &img.id);
        let dir = dest.parent().expect("a file in images/").to_path_buf();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let have = dest.exists() && digest_ok(&dest, &img.sha256).await;
        if !have {
            let tmp = dir.join(format!(".{}.part", crate::images::safe_stem(&img.id)));
            let _ = std::fs::remove_file(&tmp);
            self.put_store_row(
                &img.id,
                &ds.id,
                Some(&CacheRow {
                    phase: CachePhase::Downloading,
                    bytes: 0,
                    verified_at: 0,
                    error: String::new(),
                    extracted: None,
                    home,
                    raw_sha256: None,
                    volume: None,
                    derived: false,
                }),
            )
            .map_err(|e| e.to_string())?;
            let fetched = self.fetch_into(img, &tmp).await;
            let checked = match fetched {
                Ok(()) if digest_ok(&tmp, &img.sha256).await => Ok(()),
                Ok(()) => Err("the copy does not match the image's digest".to_string()),
                Err(e) => Err(e),
            };
            let placed = checked.and_then(|()| {
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444))
                    .and_then(|()| std::fs::rename(&tmp, &dest))
                    .map_err(|e| format!("{}: {e}", dest.display()))
            });
            if let Err(e) = placed {
                let _ = std::fs::remove_file(&tmp);
                let _ = self.put_store_row(
                    &img.id,
                    &ds.id,
                    Some(&CacheRow {
                        phase: CachePhase::Failed,
                        bytes: 0,
                        verified_at: 0,
                        error: e.clone(),
                        extracted: None,
                        home,
                        raw_sha256: None,
                        volume: None,
                        derived: false,
                    }),
                );
                return Err(e);
            }
            tracing::info!(image = %img.name, datastore = %ds.name, "image copied into the datastore");
        }
        let bytes = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        self.put_store_row(
            &img.id,
            &ds.id,
            Some(&CacheRow {
                phase: CachePhase::Ready,
                bytes,
                verified_at: crate::tenancy::now(),
                error: String::new(),
                extracted: None,
                home,
                raw_sha256: None,
                volume: None,
                derived: false,
            }),
        )
        .map_err(|e| e.to_string())
    }

    /// A hyperstor home's copy of `img` (I12, I13): its image volume, made
    /// by the leader (a server, with the datastore's identity) from a copy
    /// of the image's bytes, and recorded with its raw content's sha256.
    async fn make_home_volume(&self, img: &Image, home: &Datastore) -> Result<(), String> {
        let db = self.store.database();
        if !db.can_write()
            || self
                .store_copies(&img.id)
                .iter()
                .any(|(d, r)| *d == home.id && r.phase == CachePhase::Ready)
        {
            return Ok(());
        }
        let Some(identity) = self.images.hyperstor_identity(home) else {
            return Err("this server can't open the datastore's identity".into());
        };
        let driver = crate::datastore::hyperstor::HyperstorDriver::of(home, Some(identity))
            .ok_or("not a hyperstor datastore")?
            .on_node(&self.local_node_id());
        let _slot = self.images.download_slot().await;
        let row = |phase, error: String, sums: Option<(String, String)>| {
            let (volume, raw_sha256) = sums.map_or((None, None), |(v, s)| (Some(v), Some(s)));
            CacheRow {
                phase,
                bytes: if volume.is_some() {
                    img.virtual_size_bytes
                } else {
                    0
                },
                verified_at: if volume.is_some() {
                    crate::tenancy::now()
                } else {
                    0
                },
                error,
                extracted: None,
                home: true,
                raw_sha256,
                volume,
                derived: false,
            }
        };
        self.put_store_row(
            &img.id,
            &home.id,
            Some(&row(CachePhase::Downloading, String::new(), None)),
        )
        .map_err(|e| e.to_string())?;
        // The image's own bytes: this node's copy (not one converted from a
        // raw copy), a shared datastore's, or one fetched and checked.
        let own = self.images.image_path(&img.id);
        let (file, fetched) = if own.exists() && !self.own_copy_derived(&img.id) {
            (own, false)
        } else if let Some(f) = self.shared_file_here(&img.id) {
            (f, false)
        } else {
            let dir = own
                .parent()
                .expect("a file in the image directory")
                .to_path_buf();
            let tmp = dir.join(format!(".{}.home.part", crate::images::safe_stem(&img.id)));
            let _ = std::fs::remove_file(&tmp);
            let got = match self.fetch_into(img, &tmp).await {
                Ok(()) if digest_ok(&tmp, &img.sha256).await => Ok(()),
                Ok(()) => Err("the copy does not match the image's digest".to_string()),
                Err(e) => Err(e),
            };
            if let Err(e) = got {
                let _ = std::fs::remove_file(&tmp);
                let _ = self.put_store_row(
                    &img.id,
                    &home.id,
                    Some(&row(CachePhase::Failed, e.clone(), None)),
                );
                return Err(e);
            }
            (tmp, true)
        };
        let (id, size, f) = (img.id.clone(), img.virtual_size_bytes, file.clone());
        let made = tokio::task::spawn_blocking(move || driver.home_volume(&id, &f, size))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
        if fetched {
            let _ = std::fs::remove_file(&file);
        }
        match made {
            Ok(sums) => {
                tracing::info!(image = %img.name, datastore = %home.name, "image volume made as the images' home copy");
                self.put_store_row(
                    &img.id,
                    &home.id,
                    Some(&row(CachePhase::Ready, String::new(), Some(sums))),
                )
                .map_err(|e| e.to_string())
            }
            Err(e) => {
                let _ = self.put_store_row(
                    &img.id,
                    &home.id,
                    Some(&row(CachePhase::Failed, e.clone(), None)),
                );
                Err(e)
            }
        }
    }

    /// `img`'s bytes into `tmp`: from this node's copy, else from a shared
    /// datastore's (the home's first), else from a node with a ready one.
    async fn fetch_into(&self, img: &Image, tmp: &Path) -> Result<(), String> {
        let local = self.images.image_path(&img.id);
        let from = if local.exists() && !self.own_copy_derived(&img.id) {
            Some(local)
        } else {
            self.shared_file_here(&img.id)
        };
        if let Some(from) = from {
            let to = tmp.to_path_buf();
            return tokio::task::spawn_blocking(move || {
                std::fs::copy(&from, &to)
                    .map(|_| ())
                    .map_err(|e| format!("{}: {e}", from.display()))
            })
            .await
            .map_err(|e| e.to_string())?;
        }
        let holder = self
            .holder_of(img)
            .ok_or("no node has a ready copy to copy from")?;
        let cluster = self.cluster().ok_or("no node has a copy")?;
        let path = format!("/cluster/v1/images/{}/file?part=main", img.id);
        match cluster.client.get_to_file(&holder, &path, tmp).await {
            Ok(200) => Ok(()),
            Ok(code) => Err(format!("{holder} answered {code}")),
            Err(e) => Err(e.to_string()),
        }
    }

    /// A deleted image: this node removes the copies in shared datastores
    /// it reaches, and their rows. Linked disks on them kept the image from
    /// being deleted until they went (10-images.md §3).
    pub(crate) fn drop_store_copies(&self, img: &Image) -> Result<(), VmManagerError> {
        let db = self.store.database();
        let me = self.local_node_id();
        for (ds_id, _) in self.store_copies(&img.id) {
            let ds = record::find(&db, &ds_id).ok().flatten();
            let reaches = ds.as_ref().is_some_and(|ds| {
                record::rows(&db, &ds.id)
                    .unwrap_or_default()
                    .get(&me)
                    .is_some_and(|r| r.reachable)
            });
            match ds {
                // A hyperstor datastore's copy is its image volume, which
                // `drop_image_volumes` removes.
                Some(ds) if reaches => {
                    if ds.holds_image_files() {
                        let _ = std::fs::remove_file(self.store_image_path(&ds, &img.id));
                    }
                    self.put_store_row(&img.id, &ds_id, None)?;
                }
                // A datastore that is gone took its files with it; the
                // leader forgets the row.
                None if db.can_write() => self.put_store_row(&img.id, &ds_id, None)?,
                _ => {}
            }
        }
        Ok(())
    }
}

impl VmManager {
    /// Remove image `id`'s volume from every lvm datastore on this node
    /// (spec/24-storage.md §11.1). One a snapshot still uses stays (stord says
    /// busy); deleting the image waited for its linked disks. Blocks.
    pub(crate) fn drop_image_volumes(&self, id: &str, trashed: &[String]) {
        use crate::datastore::lvm;
        let me = self.local_node_id();
        let Ok(all) = record::list(&self.store.database()) else {
            return;
        };
        for ds in all.iter().filter(|d| d.on_node(&me)) {
            // A hyperstor datastore's image volume is one for the cluster:
            // a server removes it (the others find it gone).
            if ds.driver.is_hyperstor() {
                let Some(d) = self
                    .images
                    .hyperstor_identity(ds)
                    .and_then(|i| crate::datastore::hyperstor::HyperstorDriver::of(ds, Some(i)))
                else {
                    continue;
                };
                // Deleted linked disks' clones, in the trash, hold it (I15).
                if let Err(e) = purge_clones(&d, trashed) {
                    tracing::info!(image = %id, datastore = %ds.name, "purging the image volume's deleted clones: {}", e);
                }
                match d.delete_image_volume(id) {
                    Ok(()) => {}
                    // A deleted disk's clone, in hyperstor's trash, still
                    // needs it: the leader removes it later (S24).
                    Err(ImageError::Busy(e)) => {
                        tracing::info!(image = %id, datastore = %ds.name, "keeping the image volume until its clones are purged: {}", e);
                    }
                    Err(e) => {
                        tracing::warn!(image = %id, datastore = %ds.name, "removing the image volume: {}", e);
                    }
                }
                continue;
            }
            let record::DriverSpec::Lvm { thin_pool, .. } = &ds.driver else {
                continue;
            };
            let d = lvm::LvmDriver::new(
                ds.path_for(&me).to_string(),
                thin_pool.clone(),
                lvm::socket_path(),
            );
            if let Err(e) = d.delete_image_volume(id) {
                tracing::warn!(image = %id, datastore = %ds.name, "removing the image volume: {}", e);
            }
        }
    }
}

/// Whether the file at `p` has digest `want` (any, when the image has none).
async fn digest_ok(p: &Path, want: &str) -> bool {
    if want.is_empty() {
        return true;
    }
    let p = p.to_path_buf();
    tokio::task::spawn_blocking(move || crate::images::download::sha256_path(&p))
        .await
        .ok()
        .and_then(|r| r.ok())
        .is_some_and(|d| d == want)
}

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

impl VmManager {
    /// The linked disks made from image `img`'s volume whose disks are gone:
    /// their clones wait in hyperstor's trash (I15).
    pub(crate) fn trashed_clones(&self, img: &Image) -> Vec<String> {
        img.linked_disks
            .iter()
            .filter(|d| self.images.get_disk(d).is_err())
            .cloned()
            .collect()
    }

    /// The leader records image `img`'s linked disks on a hyperstor
    /// datastore (I15). Whether it added any.
    pub(crate) fn note_linked_disks(&self, img: &mut Image) -> bool {
        let mut added = false;
        for d in self.images.list_disks() {
            let linked = matches!(&d.origin, DiskOrigin::Image { image_id, mode: CloneMode::Linked } if *image_id == img.id);
            if linked
                && !img.linked_disks.contains(&d.id)
                && self.images.datastore_is_hyperstor(&d.datastore)
            {
                img.linked_disks.push(d.id);
                added = true;
            }
        }
        added
    }

    /// Image `id`'s purged clones, off its record.
    fn forget_linked_disks(&self, id: &str, purged: &[String]) -> Result<(), VmManagerError> {
        if purged.is_empty() {
            return Ok(());
        }
        let Ok(mut img) = self.images.get_image(id) else {
            return Ok(());
        };
        img.linked_disks.retain(|d| !purged.contains(d));
        self.images.put_image(&img)?;
        Ok(())
    }
}

/// Purges deleted disks' clones from hyperstor's trash; hyperstor lets
/// them go in the background, and the volume once they are.
fn purge_clones(
    d: &crate::datastore::hyperstor::HyperstorDriver,
    disks: &[String],
) -> Result<(), ImageError> {
    use crate::datastore::StorageDriver as _;
    for id in disks {
        d.purge_from_trash(id)?;
    }
    Ok(())
}
