//! A hyperstor images' home (spec/36-image-service.md I12, I13), against
//! the fake hyperstor API and an `hsctl` that keeps volumes in files
//! (`datastore::hyperstor_fake`): the home copy is the image's volume,
//! made with its `golden` snapshot and recorded with its raw content's
//! sha256; a volume made before is read back and checked; a node's copy
//! read from it is checked against that sha256, converted to qcow2 and
//! marked derived, so it serves no other node.

use super::image_cache::CachePhase;
use crate::datastore::hyperstor::{TEST_CTL, image_volume_id, raw_digest};
use crate::datastore::hyperstor_fake::{CLUSTER, FakeHyperstor, FakeSecrets, fake_ctl};
use crate::datastore::record::{self, Datastore, NodeRow};
use crate::images::Image;
use crate::images::qemu_img::{self, DiskFormat};
use crate::state::VmManager;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;

const HOME: &str = "hs-home";
const SIZE: u64 = 1 << 20;

/// The map address this test's datastore names: its drivers run the fake
/// `hsctl` ([`TEST_CTL`]), which keeps volumes in the returned directory.
const MAP: &str = "home-test-map:1";

fn ctl_dir() -> PathBuf {
    let mut ctls = TEST_CTL.lock().unwrap();
    let ctl = ctls.entry(MAP.to_string()).or_insert_with(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        fake_ctl(&dir)
    });
    ctl.parent().unwrap().to_path_buf()
}

/// A standalone manager whose images' home is hyperstor datastore
/// `hs-home` of the fake, reached by this node, with ready disk image
/// `id` (a qcow2 of `SIZE` bytes) held here. Returns the image's raw
/// content's sha256 too.
async fn manager(
    fake: &FakeHyperstor,
    id: &str,
) -> (tempfile::TempDir, Arc<VmManager>, Image, String) {
    let dir = tempfile::tempdir().unwrap();
    let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
    let db = m.database();
    let mut driver = fake.driver(1, CLUSTER);
    if let record::DriverSpec::Hyperstor { map, .. } = &mut driver {
        *map = MAP.into();
    }
    let ds = Datastore {
        id: HOME.into(),
        name: HOME.into(),
        driver,
        nodes: Vec::new(),
        default_for_disks: false,
        default_for_vms: false,
        overcommit: true,
        created_at: 1,
    };
    record::put(&db, &ds, &record::root()).unwrap();
    let secrets = Arc::new(FakeSecrets::default());
    use crate::cluster::runtime::SecretsKey as _;
    secrets
        .seal_value(
            &record::hyperstor_secret_owner(HOME),
            "key",
            &fake.identity.key,
        )
        .unwrap();
    m.set_secrets_key(secrets);
    record::put_row(
        &db,
        HOME,
        &m.local_node_id(),
        Some(&NodeRow {
            reachable: true,
            ..Default::default()
        }),
    )
    .unwrap();
    crate::image_settings::write(
        &db,
        &crate::image_settings::ImageClusterSettings {
            cache_idle_days: None,
            home: Some(HOME.into()),
            updated_by: "test".into(),
            updated_at: 1,
        },
    )
    .unwrap();

    // A qcow2 with data in it, and what it holds as raw.
    let raw = dir.path().join("src.raw");
    let mut bytes = vec![0u8; SIZE as usize];
    for (i, b) in bytes.iter_mut().enumerate().take(200_000) {
        *b = (i % 251) as u8;
    }
    std::fs::write(&raw, &bytes).unwrap();
    let raw_sha = raw_digest(&raw, SIZE).unwrap();
    let file = m.images.image_path(id);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    qemu_img::convert(&raw, DiskFormat::Raw, &file, DiskFormat::Qcow2).unwrap();
    let data = std::fs::read(&file).unwrap();
    let sha = crate::cluster::pki::hex(&Sha256::digest(&data));
    let img: Image = serde_json::from_value(serde_json::json!({
        "id": id, "name": id, "kind": "disk",
        "source": { "kind": "url", "url": "http://example.invalid/x", "expected_sha256": sha },
        "status": { "state": "ready" }, "format": "qcow2", "virtual_size_bytes": SIZE,
        "file_size_bytes": data.len(), "sha256": sha, "arch": "x86_64", "created_at": 1,
    }))
    .unwrap();
    m.images.put_image(&img).unwrap();
    (dir, m, img, raw_sha)
}

fn home_row(m: &VmManager, id: &str) -> Option<super::image_cache::CacheRow> {
    m.store_copies(id)
        .into_iter()
        .find(|(d, _)| d == HOME)
        .map(|(_, r)| r)
}

fn own_row(m: &VmManager, id: &str) -> Option<super::image_cache::CacheRow> {
    let me = m.local_node_id();
    m.image_caches(id)
        .into_iter()
        .find(|(n, _)| *n == me)
        .map(|(_, r)| r)
}

/// This node's copy and its row gone; asked to keep one.
fn drop_own_copy(m: &VmManager, img: &mut Image) {
    std::fs::remove_file(m.images.image_path(&img.id)).unwrap();
    m.put_cache_row(&img.id, None).unwrap();
    img.pinned = vec![m.local_node_id()];
    m.images.put_image(img).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hyperstor_home_holds_the_image_as_its_volume_and_nodes_convert_it() {
    let vols = ctl_dir();
    let fake = FakeHyperstor::start().await;
    let id = format!("img-{}", uuid::Uuid::new_v4().simple());
    let (_dir, m, mut img, raw_sha) = manager(&fake, &id).await;
    let volume = image_volume_id(&id, HOME);
    let qcow = std::fs::read(m.images.image_path(&id)).unwrap();

    // The leader makes the image volume, with its golden snapshot.
    assert_eq!(m.reconcile_store_copies(&img).await.unwrap(), None);
    let row = home_row(&m, &id).expect("the home copy's row");
    assert_eq!(row.phase, CachePhase::Ready, "{row:?}");
    assert!(row.home);
    assert_eq!(row.volume.as_deref(), Some(volume.as_str()));
    assert_eq!(row.raw_sha256.as_deref(), Some(raw_sha.as_str()));
    assert!(fake.pool_of(&volume).is_some());
    let calls = fake.calls();
    assert!(calls.iter().any(|c| c == "CreateSnapshot"), "{calls:?}");
    assert!(m.held_elsewhere(&id), "the home copy holds it");

    // A volume made before (for a linked disk) is read back and checked.
    m.put_cache_row_of(&id, &format!("ds:{HOME}"), None)
        .unwrap();
    assert_eq!(m.reconcile_store_copies(&img).await.unwrap(), None);
    let row = home_row(&m, &id).unwrap();
    assert_eq!(row.phase, CachePhase::Ready, "{row:?}");
    assert_eq!(row.raw_sha256.as_deref(), Some(raw_sha.as_str()));

    // A node without a copy reads the volume, checks it, converts it: its
    // copy is derived, and isn't served to other nodes.
    drop_own_copy(&m, &mut img);
    assert_eq!(m.reconcile_image_cache(&img).await.unwrap(), None);
    let own = own_row(&m, &id).expect("this node's row");
    assert_eq!(own.phase, CachePhase::Ready, "{own:?}");
    assert!(own.derived);
    assert!(m.own_copy_derived(&id));
    let file = m.images.image_path(&id);
    let back = file.with_extension("check.raw");
    qemu_img::convert(&file, DiskFormat::Qcow2, &back, DiskFormat::Raw).unwrap();
    assert_eq!(
        raw_digest(&back, SIZE).unwrap(),
        raw_sha,
        "the image's content"
    );
    std::fs::remove_file(&back).unwrap();
    assert!(
        !m.held_by_a_node(&id),
        "a derived copy holds nothing for others"
    );

    // A volume that no longer holds the image: the node's copy fails its
    // check, and the home copy isn't recorded again from it.
    std::fs::write(vols.join(format!("vol-{volume}")), vec![9u8; SIZE as usize]).unwrap();
    drop_own_copy(&m, &mut img);
    assert!(m.reconcile_image_cache(&img).await.unwrap().is_some());
    let own = own_row(&m, &id).unwrap();
    assert_eq!(own.phase, CachePhase::Failed, "{own:?}");
    assert!(own.error.contains("raw digest"), "{}", own.error);
    assert!(!m.images.image_path(&id).exists());

    // The leader's copy, put back, is checked against the volume, which
    // doesn't hold it.
    std::fs::write(&file, &qcow).unwrap();
    m.put_cache_row(&id, None).unwrap();
    m.put_cache_row_of(&id, &format!("ds:{HOME}"), None)
        .unwrap();
    assert!(m.reconcile_store_copies(&img).await.unwrap().is_some());
    let row = home_row(&m, &id).unwrap();
    assert_eq!(row.phase, CachePhase::Failed, "{row:?}");
    assert!(
        row.error.contains("doesn't hold the image"),
        "{}",
        row.error
    );
}

/// With a raw home (I14) one copy of the image's bytes stays on a node
/// when the others go; clearing the home then lets the volume go, since
/// that copy holds the image.
#[tokio::test(flavor = "multi_thread")]
async fn a_raw_home_leaves_one_original_copy_and_goes_when_cleared() {
    ctl_dir();
    let fake = FakeHyperstor::start().await;
    let id = format!("img-{}", uuid::Uuid::new_v4().simple());
    let (_dir, m, mut img, _) = manager(&fake, &id).await;
    let volume = image_volume_id(&id, HOME);
    assert_eq!(m.reconcile_store_copies(&img).await.unwrap(), None);
    assert_eq!(home_row(&m, &id).unwrap().phase, CachePhase::Ready);

    // This node's copy (written by its reconcile), another node's, and a
    // derived one.
    assert_eq!(m.reconcile_image_cache(&img).await.unwrap(), None);
    let me = m.local_node_id();
    let mut row = own_row(&m, &id).expect("this node's copy");
    m.put_cache_row_of(&id, "node-b", Some(row.clone()))
        .unwrap();
    row.derived = true;
    m.put_cache_row_of(&id, "node-c", Some(row)).unwrap();

    m.tend_image_copies(&mut img).await.unwrap();
    let released = img.release.clone();
    assert!(released.contains(&"node-c".to_string()), "{released:?}");
    let kept: Vec<&str> = [me.as_str(), "node-b"]
        .into_iter()
        .filter(|n| !released.iter().any(|r| r == n))
        .collect();
    assert_eq!(kept.len(), 1, "one original copy kept: {released:?}");
    // Asked again, the one kept stays.
    m.tend_image_copies(&mut img).await.unwrap();
    assert_eq!(img.release, released);

    // The released copies gone; the home cleared: the volume goes, as a
    // node holds the image's bytes.
    for n in &released {
        m.put_cache_row_of(&id, n, None).unwrap();
    }
    crate::image_settings::write(
        &m.database(),
        &crate::image_settings::ImageClusterSettings {
            cache_idle_days: None,
            home: None,
            updated_by: "test".into(),
            updated_at: 2,
        },
    )
    .unwrap();
    m.reconcile_store_copies(&img).await.unwrap();
    assert!(home_row(&m, &id).is_none(), "the former home's row");
    assert!(fake.pool_of(&volume).is_none(), "the volume");
    assert!(m.held_elsewhere(&id) || m.held_by_any_node(&id));
}

/// A node that is the worker of a linked disk on the home lets its copy go
/// when asked once the disk is made: the disk is a clone of the image
/// volume and needs no copy on the node. While the disk is being made it
/// keeps it. The leader asking and the node letting go agree on this.
#[tokio::test]
async fn a_linked_disks_worker_lets_its_copy_go_once_the_disk_is_made() {
    use crate::images::{CloneMode, Disk, DiskOrigin, DiskPhase};
    ctl_dir();
    let fake = FakeHyperstor::start().await;
    let id = format!("img-{}", uuid::Uuid::new_v4().simple());
    let (_dir, m, mut img, _) = manager(&fake, &id).await;
    assert_eq!(m.reconcile_store_copies(&img).await.unwrap(), None);
    assert_eq!(m.reconcile_image_cache(&img).await.unwrap(), None);
    let me = m.local_node_id();
    let file = m.images.image_path(&id);
    assert!(file.exists());

    let mut d = Disk::new(
        "disk-1".into(),
        "disk-1".into(),
        "p".into(),
        DiskFormat::Raw,
        SIZE,
        DiskOrigin::Image {
            image_id: id.clone(),
            mode: CloneMode::Linked,
        },
    );
    d.datastore = HOME.into();
    d.worker = Some(me.clone());
    d.phase = DiskPhase::Creating;
    m.images.put_disk(&d).unwrap();
    img.release = vec![me.clone()];
    m.images.put_image(&img).unwrap();

    m.reconcile_image_cache(&img).await.unwrap();
    assert!(file.exists(), "kept while the disk is made from it");

    d.phase = DiskPhase::Ready;
    m.images.put_disk(&d).unwrap();
    m.reconcile_image_cache(&img).await.unwrap();
    assert!(!file.exists(), "let go once the disk is made");
    assert!(own_row(&m, &id).is_none());
}

/// A deleted linked disk's clone, in hyperstor's trash, holds the image
/// volume: when the home is cleared the leader purges it, then the volume
/// goes, and the image forgets the disk (spec/36-image-service.md I15).
/// While the home stays, the clone stays in the trash.
#[tokio::test(flavor = "multi_thread")]
async fn a_former_homes_volume_purges_its_deleted_clones_and_goes() {
    use crate::datastore::hyperstor::volume_id;
    use crate::images::{CloneMode, Disk, DiskOrigin};
    ctl_dir();
    let fake = FakeHyperstor::start().await;
    let id = format!("img-{}", uuid::Uuid::new_v4().simple());
    let (_dir, m, mut img, _) = manager(&fake, &id).await;
    let volume = image_volume_id(&id, HOME);
    assert_eq!(m.reconcile_store_copies(&img).await.unwrap(), None);
    assert_eq!(m.reconcile_image_cache(&img).await.unwrap(), None);

    // A linked disk on the home, recorded by the leader.
    let mut d = Disk::new(
        "disk-linked".into(),
        "disk-linked".into(),
        "p".into(),
        DiskFormat::Raw,
        SIZE,
        DiskOrigin::Image {
            image_id: id.clone(),
            mode: CloneMode::Linked,
        },
    );
    d.datastore = HOME.into();
    m.images.put_disk(&d).unwrap();
    assert!(m.note_linked_disks(&mut img));
    assert!(!m.note_linked_disks(&mut img), "recorded once");
    assert_eq!(img.linked_disks, vec![d.id.clone()]);
    // Another linked disk from the image, on another hyperstor datastore:
    // its clone is of that datastore's volume, which stays.
    let mut other_driver = fake.driver(2, CLUSTER);
    if let record::DriverSpec::Hyperstor { map, .. } = &mut other_driver {
        *map = MAP.into();
    }
    record::put(
        &m.database(),
        &Datastore {
            id: "hs-other".into(),
            name: "hs-other".into(),
            driver: other_driver,
            nodes: Vec::new(),
            default_for_disks: false,
            default_for_vms: false,
            overcommit: true,
            created_at: 1,
        },
        &record::root(),
    )
    .unwrap();
    let mut other = d.clone();
    other.id = "disk-other".into();
    other.name = "disk-other".into();
    other.datastore = "hs-other".into();
    m.images.put_disk(&other).unwrap();
    assert!(m.note_linked_disks(&mut img));
    assert_eq!(img.linked_disk_datastores[&d.id], HOME);
    assert_eq!(img.linked_disk_datastores[&other.id], "hs-other");
    // Stored, as the leader's image controller does.
    m.images.insert_image_with(&img, None).unwrap();

    // The disk deleted: its clone waits in the trash, and nothing purges
    // it while the home stays.
    m.images.uncache_disk(&d.id);
    m.images.uncache_disk(&other.id);
    let clone = volume_id(&d);
    let other_clone = volume_id(&other);
    {
        let mut s = fake.state.lock().unwrap();
        s.trashed_clones.insert(volume.clone(), vec![clone.clone()]);
        s.trashed_clones
            .insert("other-volume".into(), vec![other_clone.clone()]);
    }
    assert_eq!(m.reconcile_store_copies(&img).await.unwrap(), None);
    assert!(fake.pool_of(&volume).is_some());
    assert!(
        !fake
            .state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c == "PurgeFromTrash")
    );

    // The home cleared: the clone purged, then the volume gone.
    crate::image_settings::write(
        &m.database(),
        &crate::image_settings::ImageClusterSettings {
            cache_idle_days: None,
            home: None,
            updated_by: "test".into(),
            updated_at: 2,
        },
    )
    .unwrap();
    m.reconcile_store_copies(&img).await.unwrap();
    assert!(fake.state.lock().unwrap().trashed_clones[&volume].is_empty());
    assert!(fake.pool_of(&volume).is_none(), "the volume");
    assert!(home_row(&m, &id).is_none(), "the former home's row");
    // The other datastore's deleted disk keeps its clone, and its record.
    assert_eq!(
        fake.state.lock().unwrap().trashed_clones["other-volume"],
        vec![other_clone]
    );
    let left = m.images.get_image(&id).unwrap();
    assert_eq!(left.linked_disks, vec![other.id.clone()]);
    assert_eq!(left.linked_disk_datastores.len(), 1);
}
