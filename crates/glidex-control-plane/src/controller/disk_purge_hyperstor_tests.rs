//! Purging a deleted disk's storage from hyperstor's trash
//! (spec/24-storage.md S46), against the fake hyperstor API with a trash
//! (`datastore::hyperstor_fake`): a purged deletion leaves the volume in
//! neither the pool nor the trash; a purge that fails keeps the record,
//! as a failed removal does (S42), and goes once it works; a deletion
//! without it still leaves the volume in the trash.

use super::disk::delete_failed;
use crate::datastore::hyperstor::volume_id;
use crate::datastore::hyperstor_fake::{CLUSTER, FakeHyperstor, FakeSecrets};
use crate::datastore::record::{self, Datastore};
use crate::images::qemu_img::DiskFormat;
use crate::images::{Disk, DiskOrigin, ImageError};
use crate::state::VmManager;
use std::collections::BTreeMap;
use std::sync::Arc;

/// A standalone manager with hyperstor datastore `hs` (pool 1) of the
/// fake, whose trash keeps deleted volumes.
fn manager(fake: &FakeHyperstor) -> (tempfile::TempDir, Arc<VmManager>) {
    fake.state.lock().unwrap().trash = Some(BTreeMap::new());
    let dir = tempfile::tempdir().unwrap();
    let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
    let ds = Datastore {
        id: "hs".into(),
        name: "hs".into(),
        driver: fake.driver(1, CLUSTER),
        nodes: Vec::new(),
        default_for_disks: false,
        default_for_vms: false,
        overcommit: true,
        created_at: 1,
    };
    record::put(&m.database(), &ds, &record::root()).unwrap();
    let secrets = Arc::new(FakeSecrets::default());
    use crate::cluster::runtime::SecretsKey as _;
    secrets
        .seal_value(
            &record::hyperstor_secret_owner("hs"),
            "key",
            &fake.identity.key,
        )
        .unwrap();
    m.set_secrets_key(secrets);
    (dir, m)
}

/// A ready blank disk `id` on `hs`, its volume in pool 1.
fn new_disk(m: &VmManager, fake: &FakeHyperstor, id: &str) -> String {
    let mut d = Disk::new(
        id.into(),
        id.into(),
        "p".into(),
        DiskFormat::Raw,
        1 << 30,
        DiskOrigin::Blank,
    );
    d.datastore = "hs".into();
    m.images.put_disk(&d).unwrap();
    let volume = volume_id(&d);
    fake.add_volume(&volume, 1);
    volume
}

fn trashed(fake: &FakeHyperstor, volume: &str) -> bool {
    let s = fake.state.lock().unwrap();
    s.trash.as_ref().is_some_and(|t| t.contains_key(volume))
}

fn in_pool(fake: &FakeHyperstor, volume: &str) -> bool {
    fake.state.lock().unwrap().volumes.contains_key(volume)
}

fn gone(m: &VmManager, id: &str) -> bool {
    matches!(m.images.get_disk(id), Err(ImageError::NotFound(_)))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_purged_deletion_leaves_nothing_in_the_trash() {
    let fake = FakeHyperstor::start().await;
    let (_dir, m) = manager(&fake);
    let volume = new_disk(&m, &fake, "dp");
    m.delete_disk_purging("dp", true).await.unwrap();
    assert!(gone(&m, "dp"));
    assert!(!in_pool(&fake, &volume));
    assert!(!trashed(&fake, &volume));
    assert!(fake.calls().iter().any(|c| c == "PurgeFromTrash"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_without_purge_still_goes_to_the_trash() {
    let fake = FakeHyperstor::start().await;
    let (_dir, m) = manager(&fake);
    let volume = new_disk(&m, &fake, "dt");
    m.delete_disk("dt").await.unwrap();
    assert!(gone(&m, "dt"));
    assert!(!in_pool(&fake, &volume));
    assert!(trashed(&fake, &volume), "S48: the trash by default");
    assert!(!fake.calls().iter().any(|c| c == "PurgeFromTrash"));
}

/// A purge that fails is a failed removal: the record stays, marked, and
/// goes once the purge works. Asking with `purge` a disk already being
/// deleted adds it.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_purge_keeps_the_record_until_it_works() {
    let fake = FakeHyperstor::start().await;
    let (_dir, m) = manager(&fake);
    let volume = new_disk(&m, &fake, "df");
    fake.state.lock().unwrap().refuse_purge = true;
    m.delete_disk_purging("df", true).await.unwrap();
    let d = m.images.get_disk("df").unwrap();
    assert!(d.purge && delete_failed(&d), "{:?}", d.conditions);
    assert!(trashed(&fake, &volume), "deleted, not purged yet");

    fake.state.lock().unwrap().refuse_purge = false;
    m.delete_disk("df").await.unwrap();
    assert!(gone(&m, "df"));
    assert!(!trashed(&fake, &volume));
}

#[tokio::test(flavor = "multi_thread")]
async fn purge_is_added_to_a_deletion_already_asked() {
    let fake = FakeHyperstor::start().await;
    let (_dir, m) = manager(&fake);
    let volume = new_disk(&m, &fake, "da");
    // Refused while the trash is away, so the first deletion stays.
    fake.state.lock().unwrap().refuse_purge = true;
    let mut d = m.images.get_disk("da").unwrap();
    d.deletion_requested_at = Some(1);
    m.images.put_disk(&d).unwrap();
    m.delete_disk_purging("da", true).await.unwrap();
    assert!(m.images.get_disk("da").unwrap().purge);
    fake.state.lock().unwrap().refuse_purge = false;
    m.delete_disk("da").await.unwrap();
    assert!(gone(&m, "da"));
    assert!(!trashed(&fake, &volume));
}
