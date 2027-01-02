//! Moves onto hyperstor (spec/24-storage.md §8.6), the leader's and the
//! mover's rounds run for real: `qemu-img` copies files onto volumes of a
//! fake hyperstor (`datastore::hyperstor_fake`), which a fake
//! `hyperstor-vhost` serves over vhost-user (`tests/fake_vhost`). What
//! every end must keep: the disk reads as it did, no volume is left that
//! nothing names, and none is held.

#[path = "../../tests/fake_vhost/mod.rs"]
pub(super) mod fake_vhost;

use super::*;
use crate::cluster::sync::check_disk_status_only;
use crate::datastore::hyperstor_fake::{CLUSTER, FakeHyperstor, FakeSecrets};
use crate::datastore::record::{self, Datastore, NodeRow};
use crate::images::{CloneMode, DiskOrigin, ExtendMode};
use fake_vhost::standin::Fault;
use fake_vhost::{FakeVhost, Trouble};
use std::process::Command;

const MIB: u64 = 1 << 20;
pub(super) const SIZE: u64 = 6 * MIB;

/// A hyperstor cluster, and one node's `hyperstor-vhost`.
pub(super) struct World {
    pub(super) dir: tempfile::TempDir,
    pub(super) hs: FakeHyperstor,
    pub(super) vhost: Arc<FakeVhost>,
    secrets: Arc<FakeSecrets>,
}

impl World {
    pub(super) async fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let hs = FakeHyperstor::start().await;
        hs.state.lock().unwrap().trash = Some(Default::default());
        let made = hs.state.lock().unwrap().made.clone();
        let vhost = FakeVhost::start(&dir.path().join("vh"), &dir.path().join("data"), made);
        let secrets = Arc::new(FakeSecrets::default());
        use crate::cluster::runtime::SecretsKey as _;
        secrets
            .seal_value(
                &record::hyperstor_secret_owner("hs"),
                "key",
                &hs.identity.key,
            )
            .unwrap();
        World {
            dir,
            hs,
            vhost,
            secrets,
        }
    }

    /// A manager on database `name`: a server, with glidex's hyperstor
    /// identity, or a node without. Opening one again is a restart.
    pub(super) fn manager(&self, name: &str, server: bool) -> Arc<VmManager> {
        let d = self.dir.path().join(name);
        std::fs::create_dir_all(&d).unwrap();
        let m = VmManager::with_db_path(d.join("t.db")).unwrap();
        let db = m.database();
        let ds = Datastore {
            id: "hs".into(),
            name: "hs".into(),
            driver: self.hs.driver(1, CLUSTER),
            nodes: Vec::new(),
            default_for_disks: false,
            overcommit: true,
            created_at: 1,
        };
        record::put(&db, &ds, &record::root()).unwrap();
        m.images.__set_vhost_dir_for_tests(self.vhost.dir.clone());
        if server {
            m.set_secrets_key(self.secrets.clone());
        }
        let row = NodeRow {
            reachable: true,
            ..Default::default()
        };
        record::put_row(&db, "hs", &m.local_node_id(), Some(&row)).unwrap();
        m
    }

    /// No volume but `named`, no trash, and nothing held.
    pub(super) fn check_clean(&self, named: &[&str]) {
        let s = self.hs.state.lock().unwrap();
        let there: Vec<&String> = s.volumes.keys().collect();
        assert_eq!(there, named, "the volumes");
        assert!(s.trash.as_ref().unwrap().is_empty(), "{:?}", s.trash);
        assert!(self.vhost.attached().is_empty(), "nothing held");
    }

    pub(super) fn calls(&self, name: &str) -> usize {
        self.hs.calls().iter().filter(|c| *c == name).count()
    }
}

fn run(args: &[&str]) {
    let tool = qemu_img::QEMU_IMG.find().expect("qemu-img");
    qemu_img::run_command(Command::new(tool).args(args))
        .unwrap_or_else(|e| panic!("{args:?}: {e}"));
}

pub(super) fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// Random bytes with holes, `size` of them.
pub(super) fn contents(size: u64, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let mut v = vec![0u8; size as usize];
    for (i, block) in v.chunks_mut(64 << 10).enumerate() {
        if !(i as u64 + seed).is_multiple_of(3) {
            for b in block {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = x as u8;
            }
        }
    }
    v
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Raw,
    Qcow2,
    Linked,
}

/// A ready disk of `m` on `local`, and what it reads as.
fn disk(m: &VmManager, id: &str, kind: Kind) -> Vec<u8> {
    let want = contents(SIZE, id.len() as u64 * 7 + kind as u64);
    let origin = match kind {
        Kind::Linked => DiskOrigin::Image {
            image_id: "img".into(),
            mode: CloneMode::Linked,
        },
        _ => DiskOrigin::Blank,
    };
    let format = match kind {
        Kind::Raw => DiskFormat::Raw,
        _ => DiskFormat::Qcow2,
    };
    let mut d = Disk::new(
        id.into(),
        format!("disk-{id}"),
        "p".into(),
        format,
        SIZE,
        origin,
    );
    d.node = Some(m.local_node_id());
    let path = m.images.disk_path(&d);
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir).unwrap();
    let raw = dir.join(format!("{id}.contents"));
    std::fs::write(&raw, &want).unwrap();
    match kind {
        Kind::Raw => {
            std::fs::copy(&raw, &path).unwrap();
        }
        Kind::Qcow2 => run(&["convert", "-f", "raw", "-O", "qcow2", s(&raw), s(&path)]),
        Kind::Linked => {
            // Its first half is the image's, its second its own.
            let mut first = want.clone();
            first[SIZE as usize / 2..].fill(7);
            let base = dir.join(format!("{id}.base"));
            let half = dir.join(format!("{id}.half"));
            std::fs::write(&half, &first).unwrap();
            run(&["convert", "-f", "raw", "-O", "qcow2", s(&half), s(&base)]);
            run(&[
                "convert",
                "-f",
                "raw",
                "-O",
                "qcow2",
                "-B",
                s(&base),
                "-F",
                "qcow2",
                s(&raw),
                s(&path),
            ]);
        }
    }
    std::fs::remove_file(&raw).unwrap();
    m.images.put_disk(&d).unwrap();
    want
}

pub(super) fn get(m: &VmManager, id: &str) -> Disk {
    m.images.get_disk(id).unwrap()
}

/// What disk `id` reads as, wherever it is.
pub(super) fn reads(w: &World, m: &VmManager, id: &str) -> Vec<u8> {
    let d = get(m, id);
    if d.datastore == "hs" {
        return std::fs::read(w.vhost.file(&volume_id(&d))).unwrap();
    }
    let path = m.images.disk_path(&d);
    let out = w.dir.path().join(format!("{id}.read"));
    run(&[
        "convert",
        "-f",
        d.format.as_str(),
        "-O",
        "raw",
        s(&path),
        s(&out),
    ]);
    std::fs::read(&out).unwrap()
}

pub(super) async fn start(m: &VmManager, id: &str) -> String {
    let r = m.move_disk(id, "hs", None, false, "api:u1").await.unwrap();
    let spec = get(m, id).moving.unwrap();
    assert_eq!(spec.volume_made, Some(false));
    assert!(spec.records_source && spec.raw && spec.flatten, "{spec:?}");
    r.operation.unwrap().0.meta.id
}

pub(super) async fn cancel(m: &VmManager, id: &str, op: &str) {
    m.operations().cancel(op, "api:u2", 3).unwrap().unwrap();
    assert!(m.cancel_move_of(id, op).await.unwrap());
}

pub(super) async fn round(m: &VmManager, id: &str) -> Option<Duration> {
    m.reconcile_disk(id).await.unwrap()
}

/// Steps operation `op`, whose move has ended, to its end: its message.
pub(super) fn ends(m: &VmManager, op: &str) -> String {
    use crate::operations::runner::{Next, acted, advance};
    for t in 10..30 {
        match advance(m.operations(), op, t).unwrap() {
            Next::Ended(o) => return o.status.message,
            Next::Act(_) => {
                acted(m.operations(), op).unwrap();
            }
            _ => {}
        }
    }
    panic!("{op} doesn't end");
}

/// Rounds until the disk neither moves nor names an old copy.
pub(super) async fn settle(m: &VmManager, id: &str) {
    for _ in 0..40 {
        for w in m.disk_retry.lock().unwrap().values_mut() {
            w.0 = std::time::Instant::now();
        }
        round(m, id).await;
        let d = get(m, id);
        if d.moving.is_none() && d.left_behind.is_empty() {
            return;
        }
    }
    panic!("it doesn't settle: {:?}", get(m, id));
}

pub(super) fn reasons(m: &VmManager, id: &str) -> Vec<String> {
    let e = m.object_events("disk", id).unwrap();
    e.into_iter().map(|e| e.reason).collect()
}

pub(super) fn last_message(m: &VmManager, id: &str, reason: &str) -> String {
    let e = m.object_events("disk", id).unwrap();
    e.into_iter().rfind(|e| e.reason == reason).unwrap().message
}

pub(super) fn pending(d: &Disk) -> Option<&str> {
    d.conditions
        .iter()
        .find(|c| c.reason == "MovePending")
        .map(|c| c.message.as_str())
}

pub(super) async fn until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..1000 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("waited 10 s for {what}");
}

pub(super) fn in_background(
    m: &Arc<VmManager>,
    id: &str,
) -> tokio::task::JoinHandle<Option<Duration>> {
    let (m, id) = (m.clone(), id.to_string());
    tokio::spawn(async move { round(&m, &id).await })
}

/// Checks a disk that reached hyperstor.
pub(super) fn moved(w: &World, m: &VmManager, id: &str, want: &[u8], old: &Path) {
    let d = get(m, id);
    let events = m.object_events("disk", id).unwrap();
    assert_eq!(d.datastore, "hs", "{events:?}");
    assert!(d.node.is_none() && d.worker.is_none() && d.operation.is_none());
    assert_eq!(d.format, DiskFormat::Raw);
    assert!(!d.is_linked(), "standalone: {:?}", d.origin);
    assert_eq!(d.size_bytes, want.len() as u64);
    assert!(reads(w, m, id) == want, "{id}: its contents changed");
    assert!(!old.exists(), "the source is gone");
    w.check_clean(&[&volume_id(&d)]);
}

/// Checks a disk whose move didn't happen.
fn stayed(w: &World, m: &VmManager, id: &str, want: &[u8]) {
    let d = get(m, id);
    assert_eq!(d.datastore, "local", "{d:?}");
    assert!(d.moving.is_none() && d.operation.is_none() && d.left_behind.is_empty());
    assert!(d.node.is_some());
    assert!(reads(w, m, id) == want, "{id}: its contents changed");
    w.check_clean(&[]);
}

/// Every kind of file, and its contents afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_moves_onto_hyperstor_whole() {
    let w = World::new().await;
    for kind in [Kind::Raw, Kind::Qcow2, Kind::Linked] {
        let m = w.manager(&format!("{kind:?}"), true);
        let id = format!("d{kind:?}");
        let want = disk(&m, &id, kind);
        let old = m.images.disk_path(&get(&m, &id));
        let op = start(&m, &id).await;
        settle(&m, &id).await;
        moved(&w, &m, &id, &want, &old);
        assert_eq!(reasons(&m, &id), ["Moved"]);
        assert_eq!(ends(&m, &op), "moved to datastore hs");
        // For the next one.
        w.hs.state.lock().unwrap().volumes.clear();
    }
}

/// The leader and the mover on two nodes, which share only the record: the
/// mover, an agent, has no hyperstor identity, and each of its writes is
/// one the leader takes.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_copies_what_the_leader_made() {
    let w = World::new().await;
    for cancelled in [false, true] {
        let (leader, agent) = (w.manager("l", true), w.manager("a", false));
        let id = if cancelled { "dc" } else { "dm" };
        let want = disk(&agent, id, Kind::Qcow2);
        let old = agent.images.disk_path(&get(&agent, id));
        let me = agent.local_node_id();
        leader.images.put_disk(&get(&agent, id)).unwrap();
        let op = start(&leader, id).await;
        let json = |d: &Disk| serde_json::to_value(d).unwrap();
        for _ in 0..20 {
            let at = get(&leader, id);
            let agents = match &at.moving {
                Some(s) => s.volume_made == Some(true) && s.stopped.is_none(),
                None => !at.left_behind.is_empty(),
            };
            if !agents {
                if at.moving.is_none() {
                    break;
                }
                round(&leader, id).await;
                continue;
            }
            if cancelled && !at.moving.as_ref().unwrap().cancel_asked {
                cancel(&leader, id, &op).await;
                continue;
            }
            // What the agent hears, does, and reports.
            agent.images.put_disk(&at).unwrap();
            round(&agent, id).await;
            let now = get(&agent, id);
            // Two writes of one round: the switch, and the source gone.
            if at.moving.is_some() && now.moving.is_none() {
                let mut switch = now.clone();
                switch.left_behind = vec![LeftBehind::at_source(&at, &me)];
                check_disk_status_only(&json(&at), &json(&switch), &me).unwrap();
                check_disk_status_only(&json(&switch), &json(&now), &me).unwrap();
            } else {
                check_disk_status_only(&json(&at), &json(&now), &me).unwrap();
            }
            leader.images.put_disk(&now).unwrap();
        }
        if cancelled {
            agent.images.put_disk(&get(&leader, id)).unwrap();
            stayed(&w, &agent, id, &want);
            assert_eq!(reasons(&leader, id), ["MoveCancelled"]);
        } else {
            moved(&w, &leader, id, &want, &old);
            w.hs.state.lock().unwrap().volumes.clear();
        }
    }
}

/// A control plane that stops anywhere picks the move up again, and never
/// takes what it finds on hyperstor for a finished copy (S51).
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_at_any_step_copies_again_or_only_cleans_up() {
    for step in 0..5 {
        let w = World::new().await;
        let m = w.manager("m", true);
        let want = disk(&m, "d", Kind::Qcow2);
        let old = m.images.disk_path(&get(&m, "d"));
        start(&m, "d").await;
        let at = get(&m, "d");
        let dst = m.images.moved_record(&at, at.moving.as_ref().unwrap());
        let hs = m.move_driver(at.moving.as_ref().unwrap()).unwrap();
        let make = |hs: Arc<HyperstorDriver>, dst: Disk| {
            blocking(move || hs.make_for_move(&dst, SIZE, &|| true))
        };
        match step {
            // Before anything.
            0 => {}
            // The volume made, and not yet said.
            1 => make(hs.clone(), dst.clone()).await.unwrap(),
            // Made and said; then attached, and part of it written.
            2 | 3 => {
                round(&m, "d").await;
                assert_eq!(get(&m, "d").moving.unwrap().volume_made, Some(true));
                if step == 3 {
                    hs.attach_moving(&dst).unwrap();
                    let f = w.vhost.file(&volume_id(&dst));
                    let mut part = want.clone();
                    part[2 * MIB as usize..].fill(0);
                    std::fs::write(f, part).unwrap();
                }
            }
            // The switch recorded; still attached, the source still there.
            _ => {
                make(hs.clone(), dst.clone()).await.unwrap();
                hs.attach_moving(&dst).unwrap();
                std::fs::write(w.vhost.file(&volume_id(&dst)), &want).unwrap();
                m.images.put_disk(&dst).unwrap();
            }
        }
        drop((m, hs));
        let m = w.manager("m", true);
        settle(&m, "d").await;
        moved(&w, &m, "d", &want, &old);
        // An unsaid volume is made anew; a said one never is.
        let creates = w.calls("CreateVolume");
        assert_eq!(creates, if step == 1 { 2 } else { 1 }, "step {step}");
    }
}

/// A server that lost the lead while it prepared a move removes nothing
/// from then on: what is there may be the disk by now.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_leader_takes_no_volume_away() {
    let w = World::new().await;
    let m = w.manager("m", true);
    let want = disk(&m, "d", Kind::Raw);
    let old = m.images.disk_path(&get(&m, "d"));
    start(&m, "d").await;
    let at = get(&m, "d");
    let spec = at.moving.clone().unwrap();
    let dst = m.images.moved_record(&at, &spec);
    let hs = m.move_driver(&spec).unwrap();
    // As the late one saw it: before the volume was made.
    let still = m.leads_move("d", &spec);
    assert!(still());
    settle(&m, "d").await;
    assert!(!still());
    let (hs2, dst2) = (hs.clone(), dst.clone());
    let r = blocking(move || {
        assert!(matches!(
            hs2.discard_for_move(&dst2, &still),
            Err(ImageError::Stopped(_))
        ));
        hs2.make_for_move(&dst2, SIZE, &still)
    })
    .await;
    assert!(matches!(r, Err(ImageError::Stopped(_))), "{r:?}");
    moved(&w, &m, "d", &want, &old);
    // Nor one it loses between the delete and the purge: it stays in the
    // trash, where a person can still get it back.
    let n = Arc::new(AtomicU64::new(0));
    let r = blocking(move || hs.make_for_move(&dst, SIZE, &|| n.fetch_add(1, Relaxed) < 2)).await;
    assert!(matches!(r, Err(ImageError::Stopped(_))), "{r:?}");
    assert_eq!(w.hs.state.lock().unwrap().trash.as_ref().unwrap().len(), 1);
}

/// A byte that reads back wrong fails the move: the source stays, and the
/// bad copy goes (S53).
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_reads_back_wrong_is_never_switched_to() {
    let w = World::new().await;
    let m = w.manager("m", true);
    let want = disk(&m, "d", Kind::Qcow2);
    start(&m, "d").await;
    w.vhost.trouble(Trouble {
        fault: Some((2, Fault::WrongByte)),
        ..Default::default()
    });
    settle(&m, "d").await;
    stayed(&w, &m, "d", &want);
    let why = last_message(&m, "d", "MoveFailed");
    assert!(
        why.contains("reading back") && why.contains("mismatch"),
        "{why}"
    );
}

/// A cancel at each step leaves the disk where it was, and nothing of the
/// move; its deletion meanwhile does too, and then the disk goes.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_or_a_deletion_at_any_step_leaves_nothing() {
    for deleted in [false, true] {
        for step in 0..4 {
            let w = World::new().await;
            let m = w.manager("m", true);
            let want = disk(&m, "d", Kind::Qcow2);
            let old = m.images.disk_path(&get(&m, "d"));
            let op = start(&m, "d").await;
            let volume = volume_id(&get(&m, "d"));
            let mut running = None;
            if step > 0 {
                round(&m, "d").await;
            }
            if step > 1 {
                let pace = Duration::from_millis(100);
                w.vhost.trouble(Trouble {
                    fault: None,
                    pace: if step == 2 { pace } else { Duration::ZERO },
                });
                running = Some(in_background(&m, "d"));
                until("requests", || w.vhost.served(&volume) > 2).await;
                if step == 3 {
                    w.vhost.pace(&volume, pace);
                }
            }
            if deleted {
                // As a VM's own disk, deleted with it.
                let mut d = get(&m, "d");
                if d.moving.is_none() {
                    continue;
                }
                d.deletion_requested_at = Some(1);
                m.images.put_disk(&d).unwrap();
            } else if !m.cancel_move_of("d", &op).await.unwrap() {
                // Too late, it is done: a small disk.
                continue;
            }
            if let Some(r) = running {
                let t = tokio::time::Instant::now();
                r.await.unwrap();
                assert!(t.elapsed() < Duration::from_secs(20), "stopped part way");
            }
            if deleted {
                for _ in 0..10 {
                    round(&m, "d").await;
                }
                assert!(m.images.get_disk("d").is_err(), "step {step}");
                assert!(!old.exists());
                w.check_clean(&[]);
            } else {
                settle(&m, "d").await;
                stayed(&w, &m, "d", &want);
                assert_eq!(reasons(&m, "d"), ["MoveCancelled"], "step {step}");
            }
        }
    }
}

/// The node's service going away in the middle, or not being there, makes
/// the move wait and start again; so does a volume someone else holds,
/// which is never taken from them, and a cluster that doesn't answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_waits_for_what_is_away_or_held() {
    let w = World::new().await;
    let m = w.manager("m", true);
    let want = disk(&m, "d", Kind::Linked);
    let old = m.images.disk_path(&get(&m, "d"));
    start(&m, "d").await;
    // The cluster's API.
    w.hs.state.lock().unwrap().away = true;
    assert_eq!(round(&m, "d").await, Some(LATER));
    let d = get(&m, "d");
    assert!(pending(&d).unwrap().contains("can't be reached"), "{d:?}");
    w.hs.state.lock().unwrap().away = false;
    round(&m, "d").await;
    let d = get(&m, "d");
    assert_eq!(
        (pending(&d), d.moving.as_ref().unwrap().volume_made),
        (None, Some(true))
    );
    // The node's service.
    w.vhost.hide();
    assert_eq!(round(&m, "d").await, Some(LATER));
    assert!(pending(&get(&m, "d")).unwrap().contains("control.sock"));
    w.vhost.listen();
    // Part way.
    w.vhost.trouble(Trouble {
        fault: Some((3, Fault::Leave)),
        ..Default::default()
    });
    assert_eq!(round(&m, "d").await, Some(LATER));
    assert!(pending(&get(&m, "d")).is_some());
    assert!(w.vhost.attached().is_empty(), "let go while it waits");
    // Held by someone.
    let volume = volume_id(&get(&m, "d"));
    let hold = |h: Option<String>| {
        let made = w.hs.state.lock().unwrap().made.clone();
        made.lock().unwrap().get_mut(&volume).unwrap().2 = h;
    };
    for h in ["hsctl", "vhost:another-node"] {
        hold(Some(h.into()));
        assert_eq!(round(&m, "d").await, Some(LATER));
        let d = get(&m, "d");
        assert!(pending(&d).unwrap().contains(h), "{d:?}");
    }
    // This node's own, from before its service restarted.
    hold(Some(format!("vhost:{}", m.local_node_id())));
    settle(&m, "d").await;
    moved(&w, &m, "d", &want, &old);
}

/// A move that waited past the limit fails, whoever it waits on.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_onto_hyperstor_waits_an_hour_at_most() {
    for made in [false, true] {
        let w = World::new().await;
        let m = w.manager("m", true);
        let want = disk(&m, "d", Kind::Raw);
        start(&m, "d").await;
        if made {
            round(&m, "d").await;
            w.vhost.hide();
        } else {
            w.hs.state.lock().unwrap().away = true;
        }
        round(&m, "d").await;
        let mut d = get(&m, "d");
        assert!(pending(&d).is_some());
        for c in &mut d.conditions {
            c.last_transition_at -= MOVE_PENDING_LIMIT_SECS + 5;
        }
        m.images.put_disk(&d).unwrap();
        round(&m, "d").await;
        if made {
            round(&m, "d").await;
        }
        // It ends though the cluster is still away: the disk can be used.
        let d = get(&m, "d");
        assert!(d.moving.is_none(), "{d:?}");
        assert!(last_message(&m, "d", "MoveFailed").contains("more than 1 hour"));
        assert_eq!(d.left_behind.len(), usize::from(!made), "{d:?}");
        w.hs.state.lock().unwrap().away = false;
        settle(&m, "d").await;
        stayed(&w, &m, "d", &want);
    }
}

/// A volume that can't be removed as its move ends stays named, keeps the
/// disk from moving there again, and goes for good once it can (S59); a
/// hold on it that its mover couldn't let go of goes too.
#[tokio::test(flavor = "multi_thread")]
async fn a_volume_that_cant_go_yet_stays_named() {
    let w = World::new().await;
    let m = w.manager("m", true);
    let want = disk(&m, "d", Kind::Qcow2);
    let op = start(&m, "d").await;
    round(&m, "d").await;
    let at = get(&m, "d");
    let spec = at.moving.clone().unwrap();
    let hs = m.move_driver(&spec).unwrap();
    hs.attach_moving(&m.images.moved_record(&at, &spec))
        .unwrap();
    // The mover can't reach its service to let go.
    w.vhost.hide();
    cancel(&m, "d", &op).await;
    round(&m, "d").await;
    round(&m, "d").await;
    w.vhost.listen();
    let d = get(&m, "d");
    assert!(d.moving.is_none(), "{d:?}");
    let [l] = &d.left_behind[..] else {
        panic!("{d:?}")
    };
    assert!(
        l.purge && l.failed.as_ref().unwrap().contains("held by"),
        "{l:?}"
    );
    assert!(reads(&w, &m, "d") == want, "usable meanwhile");
    ends(&m, &op);
    let again = m.move_disk("d", "hs", None, false, "api:u1").await;
    let e = again.unwrap_err().to_string();
    assert!(e.contains("still to be removed"), "{e}");
    // The node's probe lets go; then the volume goes.
    m.initialize().await.unwrap();
    let m2 = m.clone();
    tokio::task::spawn_blocking(move || m2.probe_datastores())
        .await
        .unwrap();
    assert!(w.vhost.attached().is_empty());
    settle(&m, "d").await;
    stayed(&w, &m, "d", &want);
}

/// Two pools of one cluster name a disk's volume the same. An old copy still
/// to go from one keeps the disk from moving to the other too; and should it
/// be there all the same, its removal leaves the disk's volume alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_copy_in_another_pool_is_never_the_disks_volume() {
    let w = World::new().await;
    let m = w.manager("m", true);
    let mut other = record::find(&m.database(), "hs").unwrap().unwrap();
    (other.id, other.name) = ("hs2".into(), "hs2".into());
    record::put(&m.database(), &other, &record::root()).unwrap();
    let want = disk(&m, "d", Kind::Raw);
    let old = m.images.disk_path(&get(&m, "d"));
    let left = LeftBehind {
        datastore: "hs2".into(),
        node: None,
        by: m.local_node_id(),
        format: DiskFormat::Raw,
        failed: Some("held by someone".into()),
        purge: true,
    };
    let mut d = get(&m, "d");
    d.left_behind = vec![left.clone()];
    m.images.put_disk(&d).unwrap();
    let e = m.move_disk("d", "hs", None, false, "api:u1").await;
    let e = e.unwrap_err().to_string();
    assert!(
        e.contains("hs2") && e.contains("still to be removed"),
        "{e}"
    );
    d.left_behind.clear();
    m.images.put_disk(&d).unwrap();
    start(&m, "d").await;
    settle(&m, "d").await;
    let mut d = get(&m, "d");
    d.left_behind = vec![left];
    m.images.put_disk(&d).unwrap();
    for _ in 0..3 {
        round(&m, "d").await;
    }
    moved(&w, &m, "d", &want, &old);
    assert_eq!(w.calls("DeleteVolume"), 0);
}

/// A cancel that crosses an agent's switch: the leader's cached record is
/// from before it, and writing that back would undo the move, whose source
/// is gone by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_never_undoes_a_switch_it_hasnt_seen() {
    let w = World::new().await;
    let m = w.manager("m", true);
    disk(&m, "d", Kind::Raw);
    let op = start(&m, "d").await;
    let at = get(&m, "d");
    let moved = m.images.moved_record(&at, at.moving.as_ref().unwrap());
    m.images.put_disk(&moved).unwrap();
    m.images.cache_disk(&at);
    assert!(!m.cancel_move_of("d", &op).await.unwrap());
    let stored = crate::store::stored_disk(&m.database(), "d").unwrap();
    assert_eq!(stored.unwrap(), moved);
}

/// Refused before anything is made: a node whose service doesn't answer,
/// by name; a full pool; one without room; and while it moves, whatever
/// would change the disk.
#[tokio::test(flavor = "multi_thread")]
async fn moves_onto_hyperstor_that_cant_be_made_are_refused() {
    let w = World::new().await;
    let m = w.manager("m", true);
    disk(&m, "d", Kind::Qcow2);
    let me = m.local_node_id();
    let refused = async |row: NodeRow| {
        record::put_row(&m.database(), "hs", &me, Some(&row)).unwrap();
        let r = m.move_disk("d", "hs", None, false, "api:u1").await;
        assert!(get(&m, "d").moving.is_none());
        r.unwrap_err().to_string()
    };
    let e = refused(NodeRow {
        message: "hyperstor-vhost: no such file".into(),
        ..Default::default()
    })
    .await;
    assert!(e.contains(&me) && e.contains("no such file"), "{e}");
    let e = refused(NodeRow {
        reachable: true,
        full: true,
        ..Default::default()
    })
    .await;
    assert!(e.contains("full"), "{e}");
    let mut ds = record::find(&m.database(), "hs").unwrap().unwrap();
    ds.overcommit = false;
    record::put(&m.database(), &ds, &record::root()).unwrap();
    let tight = NodeRow {
        reachable: true,
        free_bytes: MIB,
        ..Default::default()
    };
    assert!(refused(tight).await.contains("free"));
    assert!(w.hs.calls().is_empty());

    let roomy = NodeRow {
        reachable: true,
        free_bytes: 1 << 40,
        ..Default::default()
    };
    record::put_row(&m.database(), "hs", &me, Some(&roomy)).unwrap();
    start(&m, "d").await;
    assert!(m.delete_disk("d").await.is_err());
    assert!(m.extend_root("d", ExtendMode::OnBoot).await.is_err());
    // Nor is its file removed under it.
    assert!(m.images.remove_disk_storage(&get(&m, "d")).is_err());
}

/// Moves with anything going wrong at random, cancels and restarts among
/// it: however each ends, the disk reads as it did, and once things work
/// again nothing is left that isn't a disk's.
#[tokio::test(flavor = "multi_thread")]
async fn random_trouble_never_changes_or_leaks_a_disk() {
    let mut seen = std::collections::BTreeMap::new();
    for seed in 1..=24u64 {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut below = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let w = World::new().await;
        let mut m = w.manager("m", true);
        let kind = [Kind::Raw, Kind::Qcow2, Kind::Linked][below(3) as usize];
        let want = disk(&m, "d", kind);
        let old = m.images.disk_path(&get(&m, "d"));
        let mut op = start(&m, "d").await;
        let mut hidden = false;
        for _ in 0..14 {
            match below(12) {
                0 => w.hs.state.lock().unwrap().away ^= true,
                1 if hidden => {
                    w.vhost.listen();
                    hidden = false;
                }
                1 => {
                    w.vhost.hide();
                    hidden = true;
                }
                2..=4 => {
                    let f = [
                        Fault::Leave,
                        Fault::IoError,
                        Fault::WrongByte,
                        Fault::WrongAnswer,
                    ];
                    w.vhost.trouble(Trouble {
                        fault: Some((below(12), f[below(4) as usize])),
                        ..Default::default()
                    });
                }
                5 => {
                    let _ = m.cancel_move_of("d", &op).await;
                }
                6 => {
                    drop(m);
                    m = w.manager("m", true);
                }
                7 => w.hs.state.lock().unwrap().refuse_purge ^= true,
                _ => {
                    // An error is tried again by the queue.
                    let _ = m.reconcile_disk("d").await;
                }
            }
            let d = get(&m, "d");
            if d.datastore == "local" {
                assert!(old.exists(), "seed {seed}: no source: {d:?}");
                assert!(reads(&w, &m, "d") == want, "seed {seed}");
                if d.moving.is_none() && d.left_behind.is_empty() && below(2) == 0 {
                    // The last one's operation ends as the runner sees it.
                    ends(&m, &op);
                    op = start(&m, "d").await;
                }
            } else {
                assert!(reads(&w, &m, "d") == want, "seed {seed}");
            }
        }
        {
            let mut st = w.hs.state.lock().unwrap();
            (st.away, st.refuse_purge) = (false, false);
        }
        if hidden {
            w.vhost.listen();
        }
        w.vhost.trouble(Trouble::default());
        m.initialize().await.unwrap();
        let m2 = m.clone();
        tokio::task::spawn_blocking(move || m2.probe_datastores())
            .await
            .unwrap();
        settle(&m, "d").await;
        if get(&m, "d").datastore == "hs" {
            moved(&w, &m, "d", &want, &old);
        } else {
            stayed(&w, &m, "d", &want);
        }
        for r in reasons(&m, "d") {
            *seen.entry(r).or_insert(0) += 1;
        }
    }
    eprintln!("{seen:?}");
    for r in ["Moved", "MoveFailed", "MoveCancelled"] {
        assert!(seen.contains_key(r), "{r} never seen: {seen:?}");
    }
}
