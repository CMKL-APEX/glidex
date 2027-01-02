//! Moves off hyperstor (spec/24-storage.md §8.6), the mover's rounds run for
//! real as `disk_volume_tests.rs` runs those onto it. What every end must
//! keep: the disk reads as it did, nothing is left at the destination that
//! isn't the disk, and nothing is held.

use super::tests::*;
use super::*;
use crate::cluster::sync::check_disk_status_only;
use crate::datastore::record::{self, Datastore, DriverSpec, NodeRow};
use crate::images::{CloneMode, DiskOrigin};
use fake_vhost::Trouble;
use fake_vhost::standin::Fault;

/// A ready disk of `m` on hyperstor, and what it reads as.
async fn on_hs(w: &World, m: &VmManager, id: &str, linked: bool) -> Vec<u8> {
    let want = contents(SIZE, id.len() as u64 * 5 + u64::from(linked));
    let origin = if linked {
        DiskOrigin::Image {
            image_id: "img".into(),
            mode: CloneMode::Linked,
        }
    } else {
        DiskOrigin::Blank
    };
    let mut d = Disk::new(
        id.into(),
        format!("disk-{id}"),
        "p".into(),
        DiskFormat::Raw,
        SIZE,
        origin,
    );
    d.datastore = "hs".into();
    d.worker = Some(m.local_node_id());
    let (hs, dst) = (m.volume_driver("hs").unwrap(), d.clone());
    blocking(move || hs.make_for_move(&dst, SIZE, &|| true))
        .await
        .unwrap();
    std::fs::write(w.vhost.file(&volume_id(&d)), &want).unwrap();
    m.images.put_disk(&d).unwrap();
    want
}

/// Registers shared directory datastore `nfs` with `m`: its directory.
fn shared(w: &World, m: &VmManager) -> std::path::PathBuf {
    let dir = w.dir.path().join("nfs");
    std::fs::create_dir_all(dir.join("disks")).unwrap();
    std::fs::create_dir_all(dir.join(".locks")).unwrap();
    let ds = Datastore {
        id: "nfs".into(),
        name: "nfs".into(),
        driver: DriverSpec::SharedDir {
            path: s(&dir).into(),
            node_paths: Default::default(),
        },
        nodes: Vec::new(),
        default_for_disks: false,
        overcommit: true,
        created_at: 1,
    };
    record::put(&m.database(), &ds, w.dir.path()).unwrap();
    let row = NodeRow {
        reachable: true,
        ..Default::default()
    };
    record::put_row(&m.database(), "nfs", &m.local_node_id(), Some(&row)).unwrap();
    dir.join("disks")
}

async fn start_off(m: &VmManager, id: &str, to: &str) -> String {
    let r = m.move_disk(id, to, None, false, "api:u1").await.unwrap();
    let spec = get(m, id).moving.unwrap();
    assert!(spec.volume_made.is_none() && spec.records_source && spec.flatten);
    r.operation.unwrap().0.meta.id
}

/// The disk's file where its move goes.
fn goes_to(m: &VmManager, id: &str) -> std::path::PathBuf {
    let d = get(m, id);
    let dst = m.images.moved_record(&d, d.moving.as_ref().unwrap());
    m.images.disk_path(&dst)
}

/// The files of disk `id` beside `file`, its temporary ones too.
fn files(file: &Path, id: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(file.parent().unwrap())
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.trim_start_matches('.').starts_with(&format!("{id}.")))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn in_trash(w: &World) -> Vec<String> {
    let st = w.hs.state.lock().unwrap();
    st.trash.as_ref().unwrap().keys().cloned().collect()
}

/// Checks a disk that left hyperstor: its volume is in hyperstor's trash,
/// where a person can still get it back.
fn left_hs(w: &World, m: &VmManager, id: &str, to: &str, want: &[u8], file: &Path) {
    let d = get(m, id);
    let why = m.object_events("disk", id).unwrap();
    assert_eq!(d.datastore, to, "{why:?}");
    assert!(d.moving.is_none() && d.operation.is_none() && d.left_behind.is_empty());
    assert_eq!(d.node.is_some(), to == "local");
    assert_eq!((d.format, d.is_linked()), (DiskFormat::Raw, false));
    assert_eq!(d.size_bytes, want.len() as u64);
    assert!(reads(w, m, id) == want, "{id}: its contents changed");
    assert_eq!(files(file, id), [format!("{id}.raw")]);
    assert!(w.hs.state.lock().unwrap().volumes.is_empty());
    assert_eq!(in_trash(w), [volume_id(&d)]);
    assert!(w.vhost.attached().is_empty(), "nothing held");
}

/// Checks a disk whose move off hyperstor didn't happen.
fn stayed_on_hs(w: &World, m: &VmManager, id: &str, want: &[u8], file: &Path) {
    let d = get(m, id);
    assert_eq!(d.datastore, "hs");
    assert!(d.moving.is_none() && d.operation.is_none() && d.left_behind.is_empty());
    assert!(d.node.is_none());
    assert!(reads(w, m, id) == want, "{id}: its contents changed");
    assert_eq!(files(file, id), [""; 0]);
    w.check_clean(&[&volume_id(&d)]);
}

/// To a node's own storage and to a shared directory, a full and a linked
/// disk; then back, which purges what was in the trash.
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_moves_off_hyperstor_whole_and_back() {
    for (to, linked) in [("local", false), ("local", true), ("nfs", true)] {
        let w = World::new().await;
        let m = w.manager("m", true);
        shared(&w, &m);
        let want = on_hs(&w, &m, "d", linked).await;
        let op = start_off(&m, "d", to).await;
        let file = goes_to(&m, "d");
        settle(&m, "d").await;
        left_hs(&w, &m, "d", to, &want, &file);
        assert_eq!(reasons(&m, "d"), ["Moved"]);
        assert_eq!(ends(&m, &op), format!("moved to datastore {to}"));
        start(&m, "d").await;
        settle(&m, "d").await;
        moved(&w, &m, "d", &want, &file);
    }
}

/// An agent is the mover, without hyperstor's identity: each of its writes
/// is one the leader takes, it lets go of the volume, and the server the
/// leader names deletes it.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_takes_a_disk_off_and_a_server_deletes_the_volume() {
    for cancelled in [false, true] {
        let w = World::new().await;
        let (leader, agent) = (w.manager("l", true), w.manager("a", false));
        let nfs = shared(&w, &leader);
        shared(&w, &agent);
        let me = agent.local_node_id();
        let want = on_hs(&w, &leader, "d", false).await;
        let op = start_off(&leader, "d", "nfs").await;
        let mut at = get(&leader, "d");
        // As the leader picks it in a cluster.
        at.worker = Some(me.clone());
        at.moving.as_mut().unwrap().mover = me.clone();
        leader.images.put_disk(&at).unwrap();
        if cancelled {
            cancel(&leader, "d", &op).await;
            at = get(&leader, "d");
        }
        agent.images.put_disk(&at).unwrap();
        round(&agent, "d").await;
        let now = get(&agent, "d");
        let json = |d: &Disk| serde_json::to_value(d).unwrap();
        check_disk_status_only(&json(&at), &json(&now), &me).unwrap();
        assert!(w.vhost.attached().is_empty(), "the agent let go");
        assert_eq!(w.calls("DeleteVolume"), 0);
        leader.images.put_disk(&now).unwrap();
        let file = nfs.join("d.raw");
        if cancelled {
            stayed_on_hs(&w, &leader, "d", &want, &file);
            continue;
        }
        assert_eq!(now.left_behind, [LeftBehind::at_source(&at, &me)]);
        // Not the agent's to delete, and it says nothing of it.
        round(&agent, "d").await;
        assert_eq!(get(&agent, "d").left_behind, now.left_behind);
        assert_eq!(reasons(&agent, "d"), ["Moved"]);
        let l = now.left_behind[0].clone();
        let by = leader.local_node_id();
        leader
            .change_left_behind("d", &l, |l| Some(LeftBehind { by, ..l.clone() }), None)
            .await
            .unwrap();
        settle(&leader, "d").await;
        left_hs(&w, &leader, "d", "nfs", &want, &file);
    }
}

/// A mover that stops anywhere starts again from the beginning, whatever it
/// finds in place; or, past the switch, only cleans up.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_at_any_step_makes_the_copy_again_or_only_cleans_up() {
    for step in 0..4 {
        let w = World::new().await;
        let m = w.manager("m", true);
        let want = on_hs(&w, &m, "d", false).await;
        start_off(&m, "d", "local").await;
        let file = goes_to(&m, "d");
        let at = get(&m, "d");
        let hs = m.volume_driver("hs").unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        if step > 0 {
            hs.attach_moving(&at).unwrap();
        }
        match step {
            // Before anything; part of a copy; a whole one in place, from
            // before someone wrote to the volume.
            0 => {}
            1 => std::fs::write(file.with_file_name(".d.move.raw"), b"part").unwrap(),
            2 => std::fs::write(&file, contents(SIZE, 99)).unwrap(),
            // The switch recorded.
            _ => {
                std::fs::write(&file, &want).unwrap();
                let moved = m.images.moved_record(&at, at.moving.as_ref().unwrap());
                m.images.put_disk(&moved).unwrap();
            }
        }
        drop((m, hs));
        let m = w.manager("m", true);
        settle(&m, "d").await;
        left_hs(&w, &m, "d", "local", &want, &file);
    }
}

/// A mover back from a crash that hasn't heard that its switch was taken:
/// the file is the disk by now, maybe a running VM's, and isn't touched.
#[tokio::test(flavor = "multi_thread")]
async fn a_mover_that_missed_its_switch_leaves_the_disk_alone() {
    for cancelled in [false, true] {
        let w = World::new().await;
        let m = w.manager("m", true);
        on_hs(&w, &m, "d", false).await;
        start_off(&m, "d", "local").await;
        let file = goes_to(&m, "d");
        let mut at = get(&m, "d");
        let moved = m.images.moved_record(&at, at.moving.as_ref().unwrap());
        m.images.put_disk(&moved).unwrap();
        at.moving.as_mut().unwrap().cancel_asked = cancelled;
        m.images.cache_disk(&at);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"written since").unwrap();
        assert_eq!(
            m.copy_off_volume(at.clone(), at.moving.unwrap())
                .await
                .unwrap(),
            Some(LATER)
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"written since");
        let stored = crate::store::stored_disk(&m.database(), "d").unwrap();
        assert_eq!(stored.unwrap(), moved);
    }
}

/// The mover lets go of the volume itself, also when its removal is no longer
/// its own to do: the leader may have named a server by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_mover_lets_go_whoever_removes_the_volume() {
    let w = World::new().await;
    let m = w.manager("m", true);
    on_hs(&w, &m, "d", false).await;
    start_off(&m, "d", "local").await;
    // No try at the old copy, as on a node that isn't named for it.
    let hour = Duration::from_secs(3600);
    let later = std::time::Instant::now() + hour;
    let key = "d/hs/".to_string();
    m.disk_retry.lock().unwrap().insert(key, (later, hour));
    round(&m, "d").await;
    let d = get(&m, "d");
    assert_eq!((d.datastore.as_str(), d.left_behind.len()), ("local", 1));
    assert!(w.vhost.attached().is_empty(), "let go");
}

/// The switch is recorded only while this node still has the volume: lost,
/// someone else may have written to it since the copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_mover_that_lost_the_volume_copies_again() {
    let w = World::new().await;
    let m = w.manager("m", true);
    on_hs(&w, &m, "d", false).await;
    start_off(&m, "d", "local").await;
    let d = get(&m, "d");
    let spec = d.moving.clone().unwrap();
    let hs = m.volume_driver("hs").unwrap();
    let r = m.record_switch("d", &spec, hs, d.clone()).await.unwrap();
    assert!(matches!(r, Switch::Again(LATER)));
    assert_eq!(get(&m, "d"), d);
}

/// A cancel at each step, and the disk's deletion, leave nothing at the
/// destination and hold nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_or_a_deletion_leaves_nothing_at_the_destination() {
    for deleted in [false, true] {
        for step in 0..3 {
            let w = World::new().await;
            let m = w.manager("m", true);
            let want = on_hs(&w, &m, "d", false).await;
            let op = start_off(&m, "d", "local").await;
            let (file, volume) = (goes_to(&m, "d"), volume_id(&get(&m, "d")));
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let mut running = None;
            if step == 1 {
                w.vhost.trouble(Trouble {
                    fault: None,
                    pace: Duration::from_millis(300),
                });
                running = Some(in_background(&m, "d"));
                until("requests", || w.vhost.served(&volume) > 1).await;
            } else if step == 2 {
                // In place, and its mover restarted.
                std::fs::write(&file, &want).unwrap();
            }
            if deleted {
                let mut d = get(&m, "d");
                d.deletion_requested_at = Some(1);
                m.images.put_disk(&d).unwrap();
                // Not with its volume still being read.
                assert!(m.images.remove_disk_storage(&d).is_err());
            } else {
                assert!(m.cancel_move_of("d", &op).await.unwrap());
            }
            if let Some(r) = running {
                let t = tokio::time::Instant::now();
                r.await.unwrap();
                assert!(t.elapsed() < Duration::from_secs(20), "stopped part way");
            }
            if deleted {
                for _ in 0..5 {
                    round(&m, "d").await;
                }
                assert!(m.images.get_disk("d").is_err(), "step {step}");
                assert_eq!(files(&file, "d"), [""; 0]);
                assert_eq!(in_trash(&w), [volume]);
                assert!(w.vhost.attached().is_empty());
            } else {
                settle(&m, "d").await;
                stayed_on_hs(&w, &m, "d", &want, &file);
                assert_eq!(reasons(&m, "d"), ["MoveCancelled"], "step {step}");
            }
        }
    }
}

/// The node's service away or leaving part way, and a volume someone else
/// holds, which is never taken from them: the move waits, holding nothing,
/// and then copies whole; or fails after an hour.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_off_waits_for_what_is_away_or_held() {
    for gives_up in [false, true] {
        let w = World::new().await;
        let m = w.manager("m", true);
        let want = on_hs(&w, &m, "d", true).await;
        start_off(&m, "d", "local").await;
        let (file, volume) = (goes_to(&m, "d"), volume_id(&get(&m, "d")));
        w.vhost.hide();
        assert_eq!(round(&m, "d").await, Some(LATER));
        assert!(pending(&get(&m, "d")).unwrap().contains("control.sock"));
        w.vhost.listen();
        w.vhost.trouble(Trouble {
            fault: Some((1, Fault::Leave)),
            ..Default::default()
        });
        assert_eq!(round(&m, "d").await, Some(LATER));
        assert!(pending(&get(&m, "d")).is_some());
        assert!(w.vhost.attached().is_empty(), "let go while it waits");
        assert_eq!(files(&file, "d"), [""; 0]);
        let hold = |h: Option<String>| {
            let made = w.hs.state.lock().unwrap().made.clone();
            made.lock().unwrap().get_mut(&volume).unwrap().2 = h;
        };
        for h in ["hsctl", "vhost:another-node"] {
            hold(Some(h.into()));
            assert_eq!(round(&m, "d").await, Some(LATER));
            assert!(pending(&get(&m, "d")).unwrap().contains(h));
        }
        if gives_up {
            let mut d = get(&m, "d");
            for c in &mut d.conditions {
                c.last_transition_at -= MOVE_PENDING_LIMIT_SECS + 5;
            }
            m.images.put_disk(&d).unwrap();
            round(&m, "d").await;
            hold(None);
            stayed_on_hs(&w, &m, "d", &want, &file);
            assert!(last_message(&m, "d", "MoveFailed").contains("more than 1 hour"));
        } else {
            // This node's own, from before its service restarted.
            hold(Some(format!("vhost:{}", m.local_node_id())));
            settle(&m, "d").await;
            left_hs(&w, &m, "d", "local", &want, &file);
        }
    }
}

/// A destination that is away as the move ends may still have the copy: the
/// disk is free all the same, and the copy stays named until it is gone
/// (S59). The leader takes that from the mover, and nothing like it.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_cant_be_removed_stays_named() {
    let w = World::new().await;
    let m = w.manager("m", true);
    let nfs = shared(&w, &m);
    let want = on_hs(&w, &m, "d", false).await;
    let op = start_off(&m, "d", "nfs").await;
    let file = goes_to(&m, "d");
    std::fs::write(&file, &want).unwrap();
    let away = nfs.with_file_name("away");
    std::fs::rename(&nfs, &away).unwrap();
    cancel(&m, "d", &op).await;
    let at = get(&m, "d");
    m.copy_off_volume(at.clone(), at.moving.clone().unwrap())
        .await
        .unwrap();
    let d = get(&m, "d");
    assert!(d.moving.is_none() && d.datastore == "hs", "{d:?}");
    let [l] = &d.left_behind[..] else {
        panic!("{d:?}")
    };
    assert!(l.purge && l.datastore == "nfs" && l.failed.as_ref().unwrap().contains("mounted"));
    let json = |d: &Disk| serde_json::to_value(d).unwrap();
    let me = m.local_node_id();
    check_disk_status_only(&json(&at), &json(&d), &me).unwrap();
    for change in [
        |l: &mut LeftBehind| l.datastore = "hs".into(),
        |l: &mut LeftBehind| l.by = "another".into(),
        |l: &mut LeftBehind| l.node = Some("n".into()),
        |l: &mut LeftBehind| l.purge = false,
    ] {
        let mut bad = d.clone();
        change(&mut bad.left_behind[0]);
        check_disk_status_only(&json(&at), &json(&bad), &me).unwrap_err();
    }
    let mut twice = d.clone();
    twice.left_behind.push(d.left_behind[0].clone());
    check_disk_status_only(&json(&at), &json(&twice), &me).unwrap_err();
    ends(&m, &op);
    let e = m.move_disk("d", "nfs", None, false, "api:u1").await;
    assert!(e.unwrap_err().to_string().contains("still to be removed"));
    std::fs::rename(&away, &nfs).unwrap();
    settle(&m, "d").await;
    stayed_on_hs(&w, &m, "d", &want, &file);
}

/// Refused before anything is recorded: a disk a checkpoint holds, and a
/// node that doesn't reach the cluster.
#[tokio::test(flavor = "multi_thread")]
async fn moves_off_hyperstor_that_cant_be_made_are_refused() {
    use crate::sandbox::checkpoint::{self, Checkpoint, CheckpointDisk};
    let w = World::new().await;
    let m = w.manager("m", true);
    on_hs(&w, &m, "d", false).await;
    let me = m.local_node_id();
    let refused = async || {
        let r = m.move_disk("d", "local", None, false, "api:u1").await;
        assert!(get(&m, "d").moving.is_none());
        r.unwrap_err().to_string()
    };
    let mut c = Checkpoint::new("c1".into(), "vm".into(), "p".into(), me.clone(), 1);
    c.disks = vec![CheckpointDisk {
        disk: "d".into(),
        volume: volume_id(&get(&m, "d")),
        epoch: 1,
    }];
    checkpoint::create(&m.database(), &c).unwrap();
    let e = refused().await;
    assert!(e.contains("checkpoint c1 holds"), "{e}");
    checkpoint::remove(&m.database(), "c1").unwrap();
    let row = NodeRow {
        message: "hyperstor-vhost: no such file".into(),
        ..Default::default()
    };
    record::put_row(&m.database(), "hs", &me, Some(&row)).unwrap();
    let e = refused().await;
    assert!(e.contains(&me) && e.contains("no such file"), "{e}");
}

/// Off and on again with anything going wrong at random, cancels, restarts
/// and other holders among it: the disk always reads as it did, and once
/// things work again nothing is left that isn't the disk's.
#[tokio::test(flavor = "multi_thread")]
async fn random_trouble_off_hyperstor_never_changes_or_leaks_a_disk() {
    let mut seen = std::collections::BTreeMap::new();
    let seeds = std::env::var("GLIDEX_TEST_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24u64);
    for seed in 1..=seeds {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut below = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let w = World::new().await;
        let mut m = w.manager("m", true);
        let nfs = shared(&w, &m);
        let want = on_hs(&w, &m, "d", below(2) == 0).await;
        let to = ["local", "nfs"][below(2) as usize];
        let mut op = start_off(&m, "d", to).await;
        let mut hidden = false;
        let away = nfs.with_file_name("away");
        for _ in 0..16 {
            match below(13) {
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
                    let f = [Fault::Leave, Fault::IoError, Fault::WrongAnswer];
                    w.vhost.trouble(Trouble {
                        fault: Some((below(6), f[below(3) as usize])),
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
                // The shared directory unmounted, and mounted again.
                7 if away.exists() => std::fs::rename(&away, &nfs).unwrap(),
                7 => std::fs::rename(&nfs, &away).unwrap(),
                _ => {
                    // An error is tried again by the queue.
                    let _ = m.reconcile_disk("d").await;
                }
            }
            let d = get(&m, "d");
            if d.datastore != "nfs" || nfs.exists() {
                assert!(reads(&w, &m, "d") == want, "seed {seed}: {d:?}");
            }
            // Missing while its directory is unmounted.
            let free = d.moving.is_none() && d.left_behind.is_empty();
            if free && d.phase == crate::images::DiskPhase::Ready && below(2) == 0 {
                // The last one's operation ends as the runner sees it.
                ends(&m, &op);
                let to = if d.datastore == "hs" { to } else { "hs" };
                let r = m.move_disk("d", to, None, false, "api:u1").await;
                op = r.unwrap().operation.unwrap().0.meta.id;
            }
        }
        w.hs.state.lock().unwrap().away = false;
        if hidden {
            w.vhost.listen();
        }
        if away.exists() {
            std::fs::rename(&away, &nfs).unwrap();
        }
        w.vhost.trouble(Trouble::default());
        m.initialize().await.unwrap();
        let m2 = m.clone();
        tokio::task::spawn_blocking(move || m2.probe_datastores())
            .await
            .unwrap();
        settle(&m, "d").await;
        let d = get(&m, "d");
        assert!(reads(&w, &m, "d") == want, "seed {seed}");
        assert!(w.vhost.attached().is_empty(), "seed {seed}: held");
        let there = w.hs.state.lock().unwrap().volumes.len();
        assert_eq!(there, usize::from(d.datastore == "hs"), "seed {seed}");
        let disks = m.images.disk_path(&{
            let mut l = d.clone();
            l.datastore = "local".into();
            l
        });
        for (ds, file) in [("local", disks), ("nfs", nfs.join("d.raw"))] {
            let n = usize::from(d.datastore == ds);
            assert_eq!(files(&file, "d").len(), n, "seed {seed}: {ds}, {d:?}");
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
