//! Per-node image caches (spec/14-clustering.md §9.2): the catalog record of an
//! image is cluster-wide, its files are a copy on each node that needs one.
//! `image_caches/<image>/<node>` says where a copy is.
//!
//! A node gets its copy from a shared datastore's copy it reaches, the
//! images' home first (spec/36-image-service.md §7), else from a node that
//! has one, over the node API, and checks it against the digest in the
//! record before using it. From a hyperstor home's raw volume (I12, I13)
//! it reads, checks the raw digest and converts: that copy is derived,
//! and serves no other node. (The plan
//! has each node download from the source; copying from a holder keeps one
//! pull per image and the same check.)

use crate::images::{Image, ImageStatus};
use crate::state::{VmManager, VmManagerError};
use crate::store::{Origin, TableId};
use redb::ReadableTable as _;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CachePhase {
    Downloading,
    Ready,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheRow {
    pub phase: CachePhase,
    pub bytes: u64,
    pub verified_at: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// A kernel this node extracted for the leader (spec/23-kernel-boot.md
    /// §10.2): what the leader records on the image once the row is Ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extracted: Option<crate::images::extract::ExtractedKernel>,
    /// A shared datastore's copy made as the images' home
    /// (spec/36-image-service.md §7): kept while the datastore is the
    /// home, let go once it isn't and no linked disk there uses it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub home: bool,
    /// A raw copy's content sha256 (a hyperstor home's image volume,
    /// spec/36-image-service.md I12, I13): what a node reading it checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_sha256: Option<String>,
    /// The hyperstor volume a block datastore's copy is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// A node's copy converted from a raw copy (I13): not the image's
    /// bytes, so never a source for another node.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub derived: bool,
    /// A node's copy nothing on the node has needed for the images'
    /// `cache_idle_days` (I17): the leader lets it go while the bytes are
    /// kept elsewhere.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub idle: bool,
}

fn cache_key(image: &str, node: &str) -> String {
    format!("{image}/{node}")
}

type Next = Result<Option<Duration>, VmManagerError>;

impl VmManager {
    /// The copies of `image` on nodes of the cluster: `(node, row)`. A node
    /// that left (a tombstone) took its files with it, so its row, until the
    /// leader prunes it, counts for nothing.
    pub fn image_caches(&self, image: &str) -> Vec<(String, CacheRow)> {
        let gone: std::collections::HashSet<String> = self
            .nodes()
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n.status.phase.is_tombstone())
            .map(|n| n.meta.id)
            .collect();
        self.image_cache_rows(image)
            .into_iter()
            .filter(|(n, _)| !gone.contains(n))
            .collect()
    }

    /// Every row of `image`'s copies, of nodes in the cluster or not; not
    /// those in shared datastores (`store_copies`).
    fn image_cache_rows(&self, image: &str) -> Vec<(String, CacheRow)> {
        let db = self.store.database();
        let Ok(txn) = db.begin_read() else {
            return Vec::new();
        };
        let Ok(t) = txn.open_table(TableId::ImageCaches.definition()) else {
            return Vec::new();
        };
        let prefix = format!("{image}/");
        let mut out = Vec::new();
        if let Ok(it) = t.range(prefix.as_str()..format!("{prefix}~").as_str()) {
            for r in it.flatten() {
                let node = &r.0.value()[prefix.len()..];
                if node.starts_with(super::store_copies::DS_PREFIX) {
                    continue;
                }
                if let Ok(row) = serde_json::from_slice::<CacheRow>(r.1.value()) {
                    out.push((node.to_string(), row));
                }
            }
        }
        out
    }

    /// The leader forgets the copies of nodes that left the cluster (or
    /// whose records are gone): their rows, and their place in `pinned` and
    /// `release`. Without this, deleting an image whose copy was on such a
    /// node would wait for that node forever. Returns whether `img` changed.
    pub(crate) fn prune_departed_copies(&self, img: &mut Image) -> Result<bool, VmManagerError> {
        let nodes = self.nodes().list().unwrap_or_default();
        if nodes.is_empty() {
            return Ok(false);
        }
        let in_cluster = |id: &str| {
            nodes
                .iter()
                .any(|n| n.meta.id == id && !n.status.phase.is_tombstone())
        };
        let stale: Vec<String> = self
            .image_cache_rows(&img.id)
            .into_iter()
            .map(|(n, _)| n)
            .filter(|n| !in_cluster(n))
            .collect();
        if !stale.is_empty() {
            let db = self.store.database();
            db.write(Origin::Controller, |tx| -> Result<(), VmManagerError> {
                let mut t = tx
                    .open_table(TableId::ImageCaches.definition())
                    .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
                for n in &stale {
                    t.remove(cache_key(&img.id, n).as_str())
                        .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
                }
                Ok(())
            })?;
            for n in &stale {
                let name = nodes
                    .iter()
                    .find(|x| x.meta.id == *n)
                    .map(|x| x.spec.name.clone())
                    .unwrap_or_else(|| n.clone());
                tracing::info!(image = %img.name, node = %name, "forgot the copy of a node that left the cluster");
            }
        }
        let (pinned, release) = (img.pinned.len(), img.release.len());
        img.pinned.retain(|n| in_cluster(n));
        img.release.retain(|n| in_cluster(n));
        let changed = img.pinned.len() != pinned || img.release.len() != release;
        if changed {
            self.images.put_image(img)?;
        }
        Ok(!stale.is_empty() || changed)
    }

    pub(crate) fn put_cache_row(
        &self,
        image: &str,
        row: Option<CacheRow>,
    ) -> Result<(), VmManagerError> {
        self.put_cache_row_of(image, &self.local_node_id(), row)
    }

    /// `node`'s row for `image`: a node writes its own; the leader may
    /// clear another's (a retried delegated extraction, §10.2).
    pub(crate) fn put_cache_row_of(
        &self,
        image: &str,
        node: &str,
        row: Option<CacheRow>,
    ) -> Result<(), VmManagerError> {
        let key = cache_key(image, node);
        let db = self.store.database();
        db.write(Origin::Controller, |tx| -> Result<(), VmManagerError> {
            let mut t = tx
                .open_table(TableId::ImageCaches.definition())
                .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
            match &row {
                Some(r) => {
                    t.insert(
                        key.as_str(),
                        serde_json::to_vec(r)
                            .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?
                            .as_slice(),
                    )
                    .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
                }
                None => {
                    t.remove(key.as_str())
                        .map_err(|e| VmManagerError::PersistenceError(e.to_string()))?;
                }
            }
            Ok(())
        })
    }

    /// A node a copy may go to or leave (§9.2.2): known and not a tombstone.
    pub(crate) fn copy_node(
        &self,
        key: &str,
    ) -> Result<crate::node::Node, crate::images::ImageError> {
        // A name may also be a tombstone's (a host that left and joined
        // again): the live node is the one meant.
        let matching: Vec<crate::node::Node> = self
            .nodes()
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n.meta.id == key || n.spec.name == key)
            .collect();
        if let Some(n) = matching.iter().find(|n| !n.status.phase.is_tombstone()) {
            return Ok(n.clone());
        }
        match matching.first() {
            Some(n) => Err(crate::images::ImageError::InUse(format!(
                "node {} is {:?}",
                n.spec.name, n.status.phase
            ))),
            None => Err(crate::images::ImageError::NotFound(format!("node {key}"))),
        }
    }

    /// What on `node` needs `img` (a disk from it, a VM booting through it).
    async fn users_on(&self, img: &Image, node: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .images
            .list_disks()
            .into_iter()
            .filter(|d| self.disk_needs_image_on(d, &img.id, node))
            .map(|d| format!("disk {}", d.name))
            .collect();
        out.extend(
            self.vms
                .read()
                .await
                .values()
                .filter(|v| {
                    v.status.placement.as_ref().map(|p| p.node.as_str()) == Some(node)
                        && boots(v, &img.id)
                })
                .map(|v| format!("VM {}", v.name)),
        );
        out
    }

    /// `POST /images/{id}/copies`: keep a copy on `node` ahead of need.
    pub async fn add_image_copy(
        &self,
        key: &str,
        node: &str,
    ) -> Result<crate::images::ImageResponse, VmManagerError> {
        use crate::images::ImageError;
        if self.cluster().is_none() {
            return Err(
                ImageError::InvalidImage("copies on nodes are for a cluster".into()).into(),
            );
        }
        let mut img = self.images.get_image(key)?;
        if img.deletion_requested_at.is_some() {
            return Err(ImageError::InUse(format!("image {} is being deleted", img.name)).into());
        }
        let n = self.copy_node(node)?;
        if !n.status.features.runs_arch(img.arch.as_str()) {
            return Err(ImageError::InUse(format!(
                "{} is {}, image {} is {}",
                n.spec.name,
                n.status.features.arch,
                img.name,
                img.arch.as_str()
            ))
            .into());
        }
        img.release.retain(|r| *r != n.meta.id);
        if !img.pinned.contains(&n.meta.id) {
            img.pinned.push(n.meta.id.clone());
        }
        self.images.put_image(&img)?;
        self.queue
            .add(crate::controller::queue::Key::Image(img.id.clone()));
        Ok(self.images.image_response(&img, false))
    }

    /// `DELETE /images/{id}/copies/{node}`: let `node`'s copy go. Refused
    /// while the node needs it, or when it is the last ready copy.
    pub async fn remove_image_copy(
        &self,
        key: &str,
        node: &str,
    ) -> Result<crate::images::ImageResponse, VmManagerError> {
        use crate::images::ImageError;
        let mut img = self.images.get_image(key)?;
        let nodes = self.nodes().list().unwrap_or_default();
        let id = nodes
            .iter()
            .find(|n| n.meta.id == node)
            .or_else(|| {
                nodes
                    .iter()
                    .find(|n| n.spec.name == node && !n.status.phase.is_tombstone())
            })
            .map(|n| n.meta.id.clone())
            .unwrap_or_else(|| node.to_string());
        let users = self.users_on(&img, &id).await;
        if !users.is_empty() {
            return Err(
                ImageError::InUse(format!("that node needs it: {}", users.join(", "))).into(),
            );
        }
        let caches = self.image_caches(&img.id);
        if !caches.iter().any(|(n, _)| *n == id) && !img.pinned.contains(&id) {
            return Err(ImageError::NotFound(format!("no copy of {} on {node}", img.name)).into());
        }
        if !caches
            .iter()
            .any(|(n, r)| *n != id && r.phase == CachePhase::Ready)
        {
            return Err(ImageError::InUse(format!(
                "it is the last ready copy of {}: delete the image instead",
                img.name
            ))
            .into());
        }
        img.pinned.retain(|p| *p != id);
        if !img.release.contains(&id) {
            img.release.push(id);
        }
        self.images.put_image(&img)?;
        self.queue
            .add(crate::controller::queue::Key::Image(img.id.clone()));
        Ok(self.images.image_response(&img, false))
    }

    /// Whether disk `d` needs image `id`'s file on `node`: a disk bound to
    /// it, whose file is made from it or overlays it; or a shared disk that
    /// node is still making from it. A made shared disk overlays the
    /// datastore's copy, or is a clone of its image volume, so it doesn't.
    /// The leader asking a copy to go and the node letting it go both ask
    /// this, so they agree.
    fn disk_needs_image_on(&self, d: &crate::images::Disk, id: &str, node: &str) -> bool {
        use crate::images::DiskPhase;
        if !matches!(&d.origin, crate::images::DiskOrigin::Image { image_id, .. } if image_id == id)
        {
            return false;
        }
        match &d.node {
            Some(n) => n == node,
            None => {
                self.images.is_shared(d)
                    && d.worker.as_deref() == Some(node)
                    && matches!(d.phase, DiskPhase::Pending | DiskPhase::Creating)
            }
        }
    }

    /// Whether anything on this node needs `img`'s file.
    async fn needs_image_here(&self, img: &Image) -> bool {
        let me = self.local_node_id();
        let disks = self
            .images
            .list_disks()
            .iter()
            .any(|d| self.disk_needs_image_on(d, &img.id, &me));
        if disks {
            return true;
        }
        self.vms
            .read()
            .await
            .values()
            .any(|v| self.is_local(v) && boots(v, &img.id))
    }

    fn image_files(&self, img: &Image) -> Vec<(&'static str, std::path::PathBuf)> {
        self.images.image_files(img)
    }

    /// The node-API address of a node (other than this one) with a ready
    /// copy; else of one reaching a shared datastore's ready copy (the
    /// home's first), which it serves (spec/36-image-service.md §7).
    pub(crate) fn holder_of(&self, img: &Image) -> Option<crate::cluster::net::Target> {
        let me = self.local_node_id();
        let mut nodes: Vec<String> = self
            .image_caches(&img.id)
            .into_iter()
            .filter(|(n, r)| *n != me && r.phase == CachePhase::Ready && !r.derived)
            .map(|(n, _)| n)
            .collect();
        for n in self.others_reaching_a_copy(&img.id) {
            if !nodes.contains(&n) {
                nodes.push(n);
            }
        }
        nodes.into_iter().find_map(|n| {
            self.nodes()
                .get(&n)
                .ok()
                .flatten()
                .filter(|r| !r.status.phase.is_tombstone())
                .and_then(|r| r.status.advertise)
                .map(|a| crate::cluster::net::Target::node(n, a))
        })
    }

    /// Whether another node has a ready copy of image `id` that is the
    /// image's bytes (not one converted from a raw copy, I13).
    pub(crate) fn held_by_a_node(&self, id: &str) -> bool {
        let me = self.local_node_id();
        self.image_caches(id)
            .iter()
            .any(|(n, r)| *n != me && r.phase == CachePhase::Ready && !r.derived)
    }

    /// Whether any node, this one included, has a ready copy of image
    /// `id` that is the image's bytes.
    pub(crate) fn held_by_any_node(&self, id: &str) -> bool {
        self.image_caches(id)
            .iter()
            .any(|(_, r)| r.phase == CachePhase::Ready && !r.derived)
    }

    /// Whether this node's copy of image `id` was converted from a raw
    /// copy (I13): it serves no other node.
    pub(crate) fn own_copy_derived(&self, id: &str) -> bool {
        let me = self.local_node_id();
        self.image_cache_rows(id)
            .iter()
            .any(|(n, r)| *n == me && r.derived)
    }

    /// Whether image `id`'s bytes are kept somewhere other than this node:
    /// a ready copy on another node, or in a shared datastore.
    pub(crate) fn held_elsewhere(&self, id: &str) -> bool {
        self.held_by_a_node(id) || self.in_a_shared_store(id)
    }

    /// Make sure this node has `img`'s file if it needs one, and say so.
    /// Used by every node for a Ready image; the node that downloaded it
    /// records its own copy.
    pub(crate) async fn reconcile_image_cache(&self, img: &Image) -> Next {
        let me = self.local_node_id();
        // Asked to let this copy go (§9.2.2), and nothing here needs it.
        if img.release.contains(&me) && !self.needs_image_here(img).await {
            if self.image_caches(&img.id).iter().any(|(n, _)| *n == me)
                || self.images.image_file(img).exists()
            {
                tracing::info!(image = %img.name, "dropping this node's copy, as asked");
                self.drop_image_cache(img)?;
            }
            return Ok(None);
        }
        let mut have = self
            .image_files(img)
            .iter()
            .filter(|(p, _)| *p == "main")
            .all(|(_, f)| f.exists());
        // A published image whose project image this node has: linked
        // (spec/36-image-service.md §4), needed here or not, so that every
        // node with the bytes holds it.
        if !have && matches!(img.status, ImageStatus::Ready) {
            match self.images.link_published(img) {
                Ok(linked) => have = linked,
                Err(e) => tracing::warn!(image = %img.name, "linking its files: {e}"),
            }
        }
        // A file this node already has for it, unrecorded (a host that
        // joined, §9.2.3): adopted, whether or not it is needed here.
        if !have && matches!(img.status, ImageStatus::Ready) {
            let (m, size, sha) = (self.images.clone(), img.file_size_bytes, img.sha256.clone());
            if let Ok(Some(spare)) =
                tokio::task::spawn_blocking(move || m.find_spare(size, &sha)).await
            {
                match self.images.adopt_spare(&spare, &img.id, img.kind) {
                    Ok(()) => {
                        tracing::info!(image = %img.name, file = %spare.display(), "adopted a file this node already had");
                        have = true;
                    }
                    Err(e) => {
                        tracing::warn!(image = %img.name, "adopting {}: {}", spare.display(), e)
                    }
                }
            }
        }
        let row = self
            .image_caches(&img.id)
            .into_iter()
            .find(|(n, _)| *n == me)
            .map(|(_, r)| r);
        if have {
            if row.as_ref().is_none_or(|r| r.phase != CachePhase::Ready) {
                let bytes = std::fs::metadata(self.images.image_file(img))
                    .map(|m| m.len())
                    .unwrap_or(0);
                self.put_cache_row(
                    &img.id,
                    Some(CacheRow {
                        phase: CachePhase::Ready,
                        bytes,
                        verified_at: crate::tenancy::now(),
                        error: String::new(),
                        extracted: None,
                        home: false,
                        raw_sha256: None,
                        volume: None,
                        derived: row.as_ref().is_some_and(|r| r.derived),
                        idle: false,
                    }),
                )?;
                return Ok(None);
            }
            return self.note_idle(img, row).await;
        }
        if !matches!(img.status, ImageStatus::Ready)
            || !(img.pinned.contains(&me) || self.needs_image_here(img).await)
        {
            return Ok(None);
        }
        // A shared datastore's copy (the images' home first) when this
        // node reaches one; else a raw one it reaches (a hyperstor home's
        // volume, I12); else a node with a copy.
        let home = self.shared_file_here(&img.id);
        if home.is_none()
            && img.kind == crate::images::ImageKind::Disk
            && let Some((ds, volume, raw_sha256)) = self.raw_copy_here(&img.id)
        {
            return self.fill_from_raw(img, &ds, &volume, &raw_sha256).await;
        }
        let holder = match home {
            Some(_) => None,
            None => match self.holder_of(img) {
                Some(h) => Some(h),
                // Nobody has it yet (the downloader is still writing its row).
                None => return Ok(Some(Duration::from_secs(5))),
            },
        };
        let from = holder
            .as_ref()
            .map_or_else(|| "a shared datastore".to_string(), |h| h.to_string());
        let Some(cluster) = self.cluster() else {
            return Ok(None);
        };
        self.put_cache_row(
            &img.id,
            Some(CacheRow {
                phase: CachePhase::Downloading,
                bytes: 0,
                verified_at: 0,
                error: String::new(),
                extracted: None,
                home: false,
                raw_sha256: None,
                volume: None,
                derived: false,
                idle: false,
            }),
        )?;
        let mut result: Result<u64, String> = Ok(0);
        // Every part is fetched and checked before any is put in place: a
        // main file without its checked template would be a half copy that
        // the next pass counts as this node's.
        let mut fetched = Vec::new();
        for (part, dest) in self.image_files(img) {
            // A name of its own per part: `with_extension` would give a
            // kernel and its initramfs (`<id>.kernel`, `<id>.initrd`) the
            // same one, the second fetch overwriting the first.
            let tmp = {
                let name = dest.file_name().expect("a file name").to_string_lossy();
                dest.with_file_name(format!("{name}.cache.part"))
            };
            let got = match (&home, &holder) {
                // The shared copy's file of this part; one it hasn't (an
                // optional part) is as a node's 404 (I16).
                (Some(_), _) => match self.shared_part_here(img, part) {
                    Some(src) => {
                        let to = tmp.clone();
                        tokio::task::spawn_blocking(move || std::fs::copy(&src, &to))
                            .await
                            .map_err(|e| e.to_string())
                            .and_then(|r| r.map(|_| 200).map_err(|e| e.to_string()))
                    }
                    None => Ok(404),
                },
                (None, Some(h)) => {
                    let path = format!("/cluster/v1/images/{}/file?part={part}", img.id);
                    cluster
                        .client
                        .get_to_file(h, &path, &tmp)
                        .await
                        .map_err(|e| e.to_string())
                }
                (None, None) => Err("no source".to_string()),
            };
            match got {
                // Optional parts: a firmware without a template, a kernel
                // without an initramfs.
                Ok(404)
                    if (part == "vars" && img.vars_sha256.is_none())
                        || (part == "initrd" && img.initrd.is_none()) =>
                {
                    continue;
                }
                Ok(200) => {}
                Ok(code) => {
                    let _ = std::fs::remove_file(&tmp);
                    result = Err(format!("{from} answered {code}"));
                    break;
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    result = Err(e);
                    break;
                }
            }
            // The parts with a recorded digest: the main file, a kernel's
            // initramfs, a firmware's variable-store template (records made
            // before it was kept have none, and their template is taken as
            // it comes).
            let want = match part {
                "main" => Some(img.sha256.clone()),
                "initrd" => img.initrd.as_ref().map(|i| i.sha256.clone()),
                "vars" => img.vars_sha256.clone(),
                _ => None,
            };
            if let Some(want) = want {
                let t = tmp.clone();
                let digest =
                    tokio::task::spawn_blocking(move || crate::images::download::sha256_path(&t))
                        .await
                        .ok()
                        .and_then(|r| r.ok());
                if !want.is_empty() && digest.as_deref() != Some(want.as_str()) {
                    let _ = std::fs::remove_file(&tmp);
                    result = Err(format!(
                        "the copy from {from} does not match the image's digest"
                    ));
                    break;
                }
            }
            fetched.push((part, tmp, dest));
        }
        if result.is_ok() {
            result = place_together(&fetched);
        }
        for (_, tmp, _) in &fetched {
            let _ = std::fs::remove_file(tmp);
        }
        match result {
            Ok(bytes) => {
                self.put_cache_row(
                    &img.id,
                    Some(CacheRow {
                        phase: CachePhase::Ready,
                        bytes,
                        verified_at: crate::tenancy::now(),
                        error: String::new(),
                        extracted: None,
                        home: false,
                        raw_sha256: None,
                        volume: None,
                        derived: false,
                        idle: false,
                    }),
                )?;
                // Disks and VMs waiting for the file: a VM here booting
                // it waits on `ImageNotCached` (spec/36-image-service.md §8).
                for d in self.images.list_disks() {
                    if matches!(&d.origin, crate::images::DiskOrigin::Image { image_id, .. } if *image_id == img.id)
                    {
                        self.queue
                            .add(crate::controller::queue::Key::Disk(d.id.clone()));
                    }
                }
                let waiting: Vec<String> = self
                    .vms
                    .read()
                    .await
                    .values()
                    .filter(|v| self.is_local(v) && boots(v, &img.id))
                    .map(|v| v.id.clone())
                    .collect();
                for id in waiting {
                    self.queue.add(crate::controller::queue::Key::Vm(id));
                }
                Ok(None)
            }
            Err(e) => {
                tracing::warn!(image = %img.name, "fetching the image: {}", e);
                self.put_cache_row(
                    &img.id,
                    Some(CacheRow {
                        phase: CachePhase::Failed,
                        bytes: 0,
                        verified_at: 0,
                        error: e,
                        extracted: None,
                        home: false,
                        raw_sha256: None,
                        volume: None,
                        derived: false,
                        idle: false,
                    }),
                )?;
                Ok(Some(Duration::from_secs(30)))
            }
        }
    }

    /// This node's copy of disk image `img` from raw copy `volume` in
    /// hyperstor datastore `ds` (spec/36-image-service.md I13): read with
    /// `hsctl read-volume`, checked against `raw_sha256`, converted to
    /// qcow2, and recorded as derived.
    async fn fill_from_raw(
        &self,
        img: &Image,
        ds: &crate::datastore::record::Datastore,
        volume: &str,
        raw_sha256: &str,
    ) -> Next {
        let row = |phase, bytes, error: String| CacheRow {
            phase,
            bytes,
            verified_at: if bytes > 0 { crate::tenancy::now() } else { 0 },
            error,
            extracted: None,
            home: false,
            raw_sha256: None,
            volume: None,
            derived: true,
            idle: false,
        };
        self.put_cache_row(
            &img.id,
            Some(row(CachePhase::Downloading, 0, String::new())),
        )?;
        let Some(driver) = crate::datastore::hyperstor::HyperstorDriver::of(ds, None) else {
            return Ok(None);
        };
        let dest = self.images.image_file(img);
        let (volume, want, size) = (
            volume.to_string(),
            raw_sha256.to_string(),
            img.virtual_size_bytes,
        );
        let d = dest.clone();
        let done = tokio::task::spawn_blocking(move || -> Result<u64, String> {
            let raw = d.with_extension("raw.part");
            let part = d.with_extension("cache.part");
            let r = (|| {
                driver
                    .read_volume(&volume, size, &raw)
                    .map_err(|e| e.to_string())?;
                let have = crate::datastore::hyperstor::raw_digest(&raw, size)
                    .map_err(|e| e.to_string())?;
                if have != want {
                    return Err(format!(
                        "volume {volume} does not match the home copy's raw digest"
                    ));
                }
                use crate::images::qemu_img::{DiskFormat, convert};
                convert(&raw, DiskFormat::Raw, &part, DiskFormat::Qcow2)
                    .map_err(|e| e.to_string())?;
                std::fs::rename(&part, &d).map_err(|e| format!("{}: {e}", d.display()))?;
                std::fs::metadata(&d)
                    .map(|m| m.len())
                    .map_err(|e| e.to_string())
            })();
            let _ = std::fs::remove_file(&raw);
            let _ = std::fs::remove_file(&part);
            r
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
        match done {
            Ok(bytes) => {
                tracing::info!(image = %img.name, datastore = %ds.name, "copy converted from the image's raw home copy");
                self.put_cache_row(&img.id, Some(row(CachePhase::Ready, bytes, String::new())))?;
                for d in self.images.list_disks() {
                    if matches!(&d.origin, crate::images::DiskOrigin::Image { image_id, .. } if *image_id == img.id)
                    {
                        self.queue
                            .add(crate::controller::queue::Key::Disk(d.id.clone()));
                    }
                }
                Ok(None)
            }
            Err(e) => {
                tracing::warn!(image = %img.name, datastore = %ds.name, "filling from the raw home copy: {}", e);
                self.put_cache_row(&img.id, Some(row(CachePhase::Failed, 0, e)))?;
                Ok(Some(Duration::from_secs(30)))
            }
        }
    }

    /// The leader's part of §9.2.2: a released node whose copy is gone
    /// leaves `release`; with `keep_server_copy: false`, once a pinned node
    /// has a ready copy, copies that nothing needs nor pins are released;
    /// and so they are once the images' home has a ready copy
    /// (spec/36-image-service.md §7), so that an upload or a download is
    /// stored once, but for one copy of the image's bytes when the home's
    /// is raw (I14). Returns whether to look again soon.
    pub(crate) async fn tend_image_copies(&self, img: &mut Image) -> Result<bool, VmManagerError> {
        let caches = self.image_caches(&img.id);
        let mut changed = false;
        let before = img.release.len();
        img.release.retain(|n| caches.iter().any(|(c, _)| c == n));
        changed |= img.release.len() != before;
        let pinned_ready = img.pinned.iter().any(|p| {
            caches
                .iter()
                .any(|(n, r)| n == p && r.phase == CachePhase::Ready)
        });
        let home = self.ready_home_copy(&img.id);
        // A raw home copy is not the image's bytes (I14): one node keeps
        // a copy of them.
        let keep_original = home.as_ref().is_some_and(|h| h.driver.is_hyperstor());
        if (!img.keep_server_copy && pinned_ready) || home.is_some() {
            for (n, r) in &caches {
                if r.phase == CachePhase::Ready
                    && !img.pinned.contains(n)
                    && !img.release.contains(n)
                    && self.users_on(img, n).await.is_empty()
                {
                    let others_kept = caches.iter().any(|(o, c)| {
                        o != n
                            && c.phase == CachePhase::Ready
                            && !c.derived
                            && !img.release.contains(o)
                    });
                    if keep_original && !r.derived && !others_kept {
                        continue;
                    }
                    img.release.push(n.clone());
                    changed = true;
                }
            }
        }
        // Idle copies (I17), while the bytes are kept elsewhere: a ready
        // home copy of the files (not a raw volume, I13), or another node's
        // ready copy of the original bytes that isn't let go too.
        let files_home = home.as_ref().is_some_and(|h| h.holds_image_files());
        for (n, r) in &caches {
            if r.idle
                && r.phase == CachePhase::Ready
                && !img.pinned.contains(n)
                && !img.release.contains(n)
                && self.users_on(img, n).await.is_empty()
            {
                let kept = files_home
                    || caches.iter().any(|(o, c)| {
                        o != n
                            && c.phase == CachePhase::Ready
                            && !c.derived
                            && !img.release.contains(o)
                    });
                if kept {
                    tracing::info!(image = %img.name, node = %n, "letting an idle copy go");
                    img.release.push(n.clone());
                    changed = true;
                }
            }
        }
        if changed {
            self.images.put_image(img)?;
        }
        let pending = !img.release.is_empty()
            || img.pinned.iter().any(|p| {
                !caches
                    .iter()
                    .any(|(n, r)| n == p && r.phase == CachePhase::Ready)
            });
        Ok(pending)
    }

    /// This node's ready copy of `img` (`row`) marked idle once nothing
    /// here has needed it for the images' `cache_idle_days`, and the mark
    /// cleared when it is needed again (I17). The time it stopped being
    /// needed is kept in memory: only the mark is written, once.
    async fn note_idle(&self, img: &Image, row: Option<CacheRow>) -> Next {
        let Some(mut row) = row.filter(|r| r.phase == CachePhase::Ready) else {
            return Ok(None);
        };
        let me = self.local_node_id();
        let needed = img.pinned.contains(&me) || self.needs_image_here(img).await;
        if needed {
            self.image_unneeded.lock().unwrap().remove(&img.id);
            if row.idle {
                row.idle = false;
                self.put_cache_row(&img.id, Some(row))?;
            }
            return Ok(None);
        }
        if row.idle || self.cluster().is_none() {
            return Ok(None);
        }
        let after = match self.settings().image_idle_secs {
            Some(s) => Duration::from_secs(s),
            None => {
                let days = crate::image_settings::read(&self.store.database()).idle_days();
                Duration::from_secs(u64::from(days) * 86_400)
            }
        };
        let since = *self
            .image_unneeded
            .lock()
            .unwrap()
            .entry(img.id.clone())
            .or_insert_with(std::time::Instant::now);
        let waited = since.elapsed();
        if waited < after {
            // Looked at again when the time is up (the resync comes
            // sooner, but needn't).
            return Ok(Some(after - waited));
        }
        tracing::info!(image = %img.name, "this node's copy is idle");
        row.idle = true;
        self.put_cache_row(&img.id, Some(row))?;
        Ok(None)
    }

    /// A deleted image: this node removes its copy and its row.
    pub(crate) fn drop_image_cache(&self, img: &Image) -> Result<(), VmManagerError> {
        for (_, f) in self.image_files(img) {
            let _ = std::fs::remove_file(&f);
        }
        let _ = std::fs::remove_file(self.images.part_path(&img.id));
        let _ = std::fs::remove_file(self.images.initrd_part_path(&img.id));
        self.put_cache_row(&img.id, None)
    }
}

/// Whether `vm` boots through firmware or kernel image `id`.
/// Put fetched parts in place, the main file last: its presence is what
/// says this node holds the image. If one can't be moved, those already
/// moved are taken out again. The size of the main file on success.
fn place_together(
    fetched: &[(&str, std::path::PathBuf, std::path::PathBuf)],
) -> Result<u64, String> {
    let mut placed = Vec::new();
    let order = fetched
        .iter()
        .filter(|(p, ..)| *p != "main")
        .chain(fetched.iter().filter(|(p, ..)| *p == "main"));
    for (_, tmp, dest) in order {
        if let Err(e) = std::fs::rename(tmp, dest) {
            for p in &placed {
                let _ = std::fs::remove_file(p);
            }
            return Err(e.to_string());
        }
        placed.push(dest);
    }
    Ok(fetched
        .iter()
        .find(|(p, ..)| *p == "main")
        .and_then(|(_, _, dest)| std::fs::metadata(dest).ok())
        .map_or(0, |m| m.len()))
}

fn boots(vm: &crate::models::Vm, id: &str) -> bool {
    vm.uses_boot_image(id)
}
