//! A move between two pools of one hyperstor cluster (spec/24-storage.md
//! S41, spec/34-operations.md D31), its mover's round run for real against
//! a fake hyperstor API (`datastore::hyperstor_fake`): hyperstor moves the
//! volume (`MoveVolume`) and the round follows its operation, forwards its
//! progress, asks its cancel once and records its end. The volume keeps
//! its id and is never deleted.

use super::State;
use super::runner::{Act, Next, advance};
use crate::datastore::hyperstor::{HsState, volume_id};
use crate::datastore::hyperstor_fake::{CLUSTER, FakeHyperstor};
use crate::datastore::record::{self, Datastore};
use crate::images::qemu_img::DiskFormat;
use crate::images::{CloneMode, Disk, DiskOrigin};
use crate::state::VmManager;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A secrets key in memory: what a server's opens the identities' keys
/// with.
#[derive(Default)]
struct Secrets(Mutex<HashMap<(String, String), String>>);

impl crate::cluster::runtime::SecretsKey for Secrets {
    fn kek(
        &self,
    ) -> (
        zeroize::Zeroizing<Vec<u8>>,
        Option<zeroize::Zeroizing<Vec<u8>>>,
    ) {
        (zeroize::Zeroizing::new(vec![7; 32]), None)
    }
    fn install_kek(&self, _: &[u8], _: Option<&[u8]>) -> Result<(), String> {
        Ok(())
    }
    fn can_rotate(&self) -> Result<(), String> {
        Ok(())
    }
    fn rewrap(&self) -> Result<usize, String> {
        Ok(0)
    }
    fn kek_id(&self) -> String {
        "test".into()
    }
    fn seal_value(&self, owner: &str, field: &str, value: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .insert((owner.into(), field.into()), value.into());
        Ok(())
    }
    fn open_value(
        &self,
        owner: &str,
        field: &str,
    ) -> Result<Option<zeroize::Zeroizing<String>>, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(&(owner.to_string(), field.to_string()))
            .map(|v| zeroize::Zeroizing::new(v.clone())))
    }
    fn forget_value(&self, owner: &str, field: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .remove(&(owner.to_string(), field.to_string()));
        Ok(())
    }
}

/// A standalone manager (operations on; its controllers don't run, so a
/// test runs the mover's round) with three hyperstor datastores of the
/// fake: `hs-a` (pool 1) and `hs-b` (pool 2) of its cluster, `hs-x` of
/// another cluster.
async fn manager(fake: &FakeHyperstor) -> (tempfile::TempDir, Arc<VmManager>) {
    let dir = tempfile::tempdir().unwrap();
    let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
    assert!(m.operations_supported());
    let secrets = Arc::new(Secrets::default());
    for (id, pool, cluster) in [
        ("hs-a", 1, CLUSTER),
        ("hs-b", 2, CLUSTER),
        ("hs-x", 3, "c-else"),
    ] {
        let ds = Datastore {
            id: id.into(),
            name: id.into(),
            driver: fake.driver(pool, cluster),
            nodes: Vec::new(),
            default_for_disks: false,
            overcommit: true,
            created_at: 1,
        };
        record::put(&m.database(), &ds, &record::root()).unwrap();
        use crate::cluster::runtime::SecretsKey as _;
        secrets
            .seal_value(
                &record::hyperstor_secret_owner(id),
                "key",
                &fake.identity.key,
            )
            .unwrap();
    }
    m.set_secrets_key(secrets);
    (dir, m)
}

/// A ready disk on `hs-a`, linked to an image, its volume in pool 1.
fn new_disk(m: &VmManager, fake: &FakeHyperstor) -> (String, String) {
    let id = uuid::Uuid::new_v4().to_string();
    let mut d = Disk::new(
        id.clone(),
        format!("disk-{}", &id[..8]),
        "p".into(),
        DiskFormat::Raw,
        1 << 30,
        DiskOrigin::Image {
            image_id: "img".into(),
            mode: CloneMode::Linked,
        },
    );
    d.datastore = "hs-a".into();
    m.images.put_disk(&d).unwrap();
    let volume = volume_id(&d);
    fake.add_volume(&volume, 1);
    (id, volume)
}

/// The move to `hs-b`, as the API starts it: its operation's id.
async fn start(m: &VmManager, id: &str) -> String {
    let r = m
        .move_disk(id, "hs-b", None, false, "api:u1")
        .await
        .unwrap();
    let s = m.images.get_disk(id).unwrap().moving.unwrap();
    assert_eq!(s.mover, m.local_node_id(), "the leader moves it (O14)");
    assert!(s.flatten, "hyperstor makes a linked volume flat");
    r.operation.unwrap().0.meta.id
}

/// The mover's round, running.
fn round(m: &Arc<VmManager>, id: &str) -> tokio::task::JoinHandle<Option<Duration>> {
    let (m, id) = (m.clone(), id.to_string());
    tokio::spawn(async move { m.reconcile_disk(&id).await.unwrap() })
}

/// Waits up to 10 s for `f` to say something.
async fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    for _ in 0..500 {
        if let Some(t) = f() {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("waited 10 s for {what}");
}

/// Hyperstor's move, once the round has asked it.
async fn hyperstor_op(fake: &FakeHyperstor, n: usize) -> String {
    until("hyperstor's move", || {
        fake.ops().get(n).map(|o| o.id.clone())
    })
    .await
}

fn reasons(m: &VmManager, id: &str) -> Vec<(String, String)> {
    m.store
        .events(&crate::store::event_key("disk", id))
        .unwrap()
        .into_iter()
        .map(|e| (e.reason, e.message))
        .collect()
}

fn count(calls: &[String], name: &str) -> usize {
    calls.iter().filter(|c| *c == name).count()
}

/// Nothing ever deletes or discards the volume: it is the disk's, in
/// whichever pool.
fn nothing_deleted(fake: &FakeHyperstor) {
    let calls = fake.calls();
    for c in [
        "DeleteVolume",
        "PurgeFromTrash",
        "CreateVolume",
        "CloneVolume",
    ] {
        assert_eq!(count(&calls, c), 0, "{c}: {calls:?}");
    }
}

/// The operation's end, once the step sees the disk's.
fn ended(m: &VmManager, op: &str) -> super::Op {
    let ops = m.operations();
    for now in 100..110 {
        if let Next::Ended(o) = advance(ops, op, now).unwrap() {
            return *o;
        }
    }
    panic!("{op} didn't end");
}

/// Done: hyperstor's progress reaches the glidex operation as bytes, and
/// its end is one write recording the disk on the destination with the
/// same volume, made full; nothing is deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_between_pools_is_hyperstors_and_deletes_nothing() {
    let fake = FakeHyperstor::start().await;
    let (_d, m) = manager(&fake).await;
    let (id, volume) = new_disk(&m, &fake);
    let op = start(&m, &id).await;
    let r = round(&m, &id);
    let hs = hyperstor_op(&fake, 0).await;
    assert_eq!(fake.ops()[0].pool, 2);
    assert_eq!(fake.ops()[0].volume, volume);

    // Progress: hyperstor's MiB, as bytes, forwards.
    fake.progress(&hs, 300);
    until("the progress", || {
        (m.images.get_disk(&id).unwrap().moving.unwrap().bytes == 300 << 20).then_some(())
    })
    .await;
    let ops = m.operations();
    assert_eq!(advance(ops, &op, 2).unwrap(), Next::Now);
    let o = ops.get(&op).unwrap().unwrap();
    assert_eq!((o.status.done, o.status.total), (300 << 20, 1 << 30));

    fake.end(&hs, None);
    assert_eq!(r.await.unwrap(), None);
    let d = m.images.get_disk(&id).unwrap();
    assert!(d.moving.is_none() && d.operation.is_none(), "{d:?}");
    assert_eq!(d.datastore, "hs-b");
    assert_eq!(d.worker.as_deref(), Some(m.local_node_id().as_str()));
    assert_eq!(volume_id(&d), volume, "the same volume");
    assert!(matches!(
        d.origin,
        DiskOrigin::Image {
            mode: CloneMode::Full,
            ..
        }
    ));
    assert_eq!(fake.pool_of(&volume), Some(2));
    assert_eq!(reasons(&m, &id).last().unwrap().0, "Moved");
    let calls = fake.calls();
    assert_eq!(count(&calls, "MoveVolume"), 1, "{calls:?}");
    assert_eq!(count(&calls, "CancelOperation"), 0, "{calls:?}");
    nothing_deleted(&fake);

    let o = ended(&m, &op);
    assert_eq!(o.status.state, State::Done, "{o:?}");
    assert_eq!(o.status.message, "moved to datastore hs-b");
    // And back: the moved disk is hyperstor's again to move, from pool 2.
    let back = m
        .move_disk(&id, "hs-a", None, false, "api:u1")
        .await
        .unwrap();
    assert!(back.operation.is_some());
    let r = round(&m, &id);
    let hs = hyperstor_op(&fake, 1).await;
    fake.end(&hs, None);
    r.await.unwrap();
    assert_eq!(m.images.get_disk(&id).unwrap().datastore, "hs-a");
    assert_eq!(fake.pool_of(&volume), Some(1));
    nothing_deleted(&fake);
}

/// Failed: hyperstor's failure, or its refusal of `MoveVolume`, ends the
/// move failed with hyperstor's message, the disk where it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_or_refused_move_fails_with_hyperstors_reason() {
    let fake = FakeHyperstor::start().await;
    let (_d, m) = manager(&fake).await;
    let (id, volume) = new_disk(&m, &fake);
    let op = start(&m, &id).await;
    let r = round(&m, &id);
    let hs = hyperstor_op(&fake, 0).await;
    fake.end(&hs, Some("pool 2 has no room for it"));
    assert_eq!(r.await.unwrap(), None);
    let d = m.images.get_disk(&id).unwrap();
    assert!(d.moving.is_none() && d.operation.is_none(), "{d:?}");
    assert_eq!(d.datastore, "hs-a");
    let (why, msg) = reasons(&m, &id).pop().unwrap();
    assert_eq!(why, "MoveFailed");
    assert_eq!(
        msg,
        "it stays on datastore hs-a: hyperstor: pool 2 has no room for it"
    );
    let o = ended(&m, &op);
    assert_eq!(o.status.state, State::Failed);
    assert!(
        o.status.message.contains("pool 2 has no room for it"),
        "{o:?}"
    );

    // Refused at once (snapshots): no hyperstor operation, the same end.
    let snapshots = format!(
        "volume {volume} has snapshots (in the trash too): delete and purge them first, or copy it instead"
    );
    fake.state.lock().unwrap().refuse_move = Some(("failed_precondition", snapshots.clone()));
    let op = start(&m, &id).await;
    assert_eq!(round(&m, &id).await.unwrap(), None);
    assert_eq!(fake.ops().len(), 1, "no second hyperstor operation");
    let (why, msg) = reasons(&m, &id).pop().unwrap();
    assert_eq!(why, "MoveFailed");
    assert!(msg.contains(&snapshots), "{msg}");
    assert_eq!(ended(&m, &op).status.state, State::Failed);
    assert_eq!(m.images.get_disk(&id).unwrap().datastore, "hs-a");
    assert_eq!(fake.pool_of(&volume), Some(1));
    nothing_deleted(&fake);
}

/// A cancel through the runner (D26): the leader sets `cancel_asked`.
async fn cancel(m: &VmManager, op: &str) {
    let ops = m.operations();
    ops.cancel(op, "api:u2", 3).unwrap().unwrap();
    let Next::Act(Act::CancelMove {
        disk, operation, ..
    }) = advance(ops, op, 3).unwrap()
    else {
        panic!("a move's cancel is asked of the leader");
    };
    assert!(m.cancel_move_of(&disk, &operation).await.unwrap());
    super::runner::acted(ops, op).unwrap();
}

/// Cancelled before hyperstor's switch: `CancelOperation`, once; hyperstor
/// stops, and the move ends cancelled, the disk and its volume where they
/// were.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_before_the_switch_cancels_hyperstors_operation() {
    let fake = FakeHyperstor::start().await;
    let (_d, m) = manager(&fake).await;
    let (id, volume) = new_disk(&m, &fake);
    let op = start(&m, &id).await;
    let r = round(&m, &id);
    let hs = hyperstor_op(&fake, 0).await;
    fake.progress(&hs, 100);
    cancel(&m, &op).await;
    assert_eq!(r.await.unwrap(), None);
    assert_eq!(fake.ops()[0].state, HsState::Cancelled);
    assert_eq!(count(&fake.calls(), "CancelOperation"), 1);
    let d = m.images.get_disk(&id).unwrap();
    assert!(d.moving.is_none() && d.operation.is_none(), "{d:?}");
    assert_eq!(d.datastore, "hs-a");
    assert_eq!(fake.pool_of(&volume), Some(1));
    assert_eq!(reasons(&m, &id).last().unwrap().0, "MoveCancelled");
    let o = ended(&m, &op);
    assert_eq!(o.status.state, State::Cancelled, "{o:?}");
    nothing_deleted(&fake);
}

/// A cancel after hyperstor's switch comes too late: hyperstor finishes the
/// move, and so does glidex's, done.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_after_the_switch_ends_done() {
    let fake = FakeHyperstor::start().await;
    let (_d, m) = manager(&fake).await;
    let (id, volume) = new_disk(&m, &fake);
    let op = start(&m, &id).await;
    let r = round(&m, &id);
    let hs = hyperstor_op(&fake, 0).await;
    fake.switch(&hs);
    cancel(&m, &op).await;
    until("hyperstor's cancel", || {
        fake.ops()[0].cancel_asked.then_some(())
    })
    .await;
    assert_eq!(fake.ops()[0].state, HsState::Running, "past its switch");
    fake.end(&hs, None);
    assert_eq!(r.await.unwrap(), None);
    assert_eq!(count(&fake.calls(), "CancelOperation"), 1);
    let d = m.images.get_disk(&id).unwrap();
    assert_eq!(d.datastore, "hs-b");
    assert_eq!(fake.pool_of(&volume), Some(2));
    let o = ended(&m, &op);
    assert_eq!(o.status.state, State::Done, "{o:?}");
    assert!(o.spec.cancel.is_some(), "asked, and too late");
    nothing_deleted(&fake);
}

/// A mover restarted mid-move finds hyperstor's running operation by the
/// volume and follows it, never starting a second; one restarted after
/// hyperstor finished finds the volume moved and records it.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_mover_follows_the_running_operation() {
    let fake = FakeHyperstor::start().await;
    let (_d, m) = manager(&fake).await;
    let (id, volume) = new_disk(&m, &fake);
    let op = start(&m, &id).await;
    let r = round(&m, &id);
    let hs = hyperstor_op(&fake, 0).await;
    // The mover stops (its round with it), and starts again.
    r.abort();
    let _ = r.await;
    fake.progress(&hs, 512);
    let r = round(&m, &id);
    until("the progress after the restart", || {
        (m.images.get_disk(&id).unwrap().moving.unwrap().bytes == 512 << 20).then_some(())
    })
    .await;
    fake.end(&hs, None);
    assert_eq!(r.await.unwrap(), None);
    let calls = fake.calls();
    assert_eq!(count(&calls, "MoveVolume"), 1, "{calls:?}");
    assert_eq!(count(&calls, "ListOperations"), 2, "{calls:?}");
    assert_eq!(m.images.get_disk(&id).unwrap().datastore, "hs-b");
    assert_eq!(ended(&m, &op).status.state, State::Done);

    // Back, and hyperstor finishes while the mover is away.
    let op = m
        .move_disk(&id, "hs-a", None, false, "api:u1")
        .await
        .unwrap()
        .operation
        .unwrap()
        .0
        .meta
        .id;
    let r = round(&m, &id);
    let hs = hyperstor_op(&fake, 1).await;
    r.abort();
    let _ = r.await;
    fake.end(&hs, None);
    assert_eq!(round(&m, &id).await.unwrap(), None);
    assert_eq!(count(&fake.calls(), "MoveVolume"), 2);
    assert_eq!(m.images.get_disk(&id).unwrap().datastore, "hs-a");
    assert_eq!(fake.pool_of(&volume), Some(1));
    assert_eq!(ended(&m, &op).status.state, State::Done);
    nothing_deleted(&fake);
}

/// Refused before it starts (S41): onto or off hyperstor from another
/// driver, and between two hyperstor clusters, `400 invalid_disk`, with no
/// operation and nothing asked of hyperstor.
#[tokio::test(flavor = "multi_thread")]
async fn moves_hyperstor_cant_make_are_refused_at_the_start() {
    let fake = FakeHyperstor::start().await;
    let (_d, m) = manager(&fake).await;
    let (id, _) = new_disk(&m, &fake);
    let mut local = Disk::new(
        "dl".into(),
        "on-local".into(),
        "p".into(),
        DiskFormat::Qcow2,
        1 << 30,
        DiskOrigin::Blank,
    );
    local.node = Some(m.local_node_id());
    m.images.put_disk(&local).unwrap();
    for (disk, to, says) in [
        (
            id.as_str(),
            "local",
            "can't be moved off a hyperstor datastore yet",
        ),
        (
            "dl",
            "hs-a",
            "can't be moved onto a hyperstor datastore yet",
        ),
        (
            id.as_str(),
            "hs-x",
            "can't be moved between hyperstor clusters yet",
        ),
    ] {
        let e = m
            .move_disk(disk, to, None, false, "api:u1")
            .await
            .unwrap_err();
        let crate::state::VmManagerError::Image(crate::images::ImageError::InvalidDisk {
            message,
            ..
        }) = &e
        else {
            panic!("{e:?}");
        };
        assert!(message.contains(says), "{message}");
        assert!(m.images.get_disk(disk).unwrap().moving.is_none());
    }
    assert!(m.operations().list().unwrap().is_empty());
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}
