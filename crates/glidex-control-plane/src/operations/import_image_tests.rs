//! The `import-image` kind against a model of a pulled image's `status`
//! (spec/34-operations.md D28, D29, O11, O12), on a manager of its own:
//! starts as the API writes them (a repeated pull, a retry), the download's
//! writes (its progress, verifying, ready, failed, a restart from zero after
//! a change of leader), a catalog pull's kernel, deletes and cancels, and
//! leader changes (the runner opened again over the store, on another
//! member).

use super::runner::{Next, advance};
use super::{Op, Operations, State, Work};
use crate::images::{Image, ImageError, ImageSource, ImageStatus, PullImageRequest};
use crate::state::{VmManager, VmManagerError};
use std::collections::BTreeMap;
use std::sync::Arc;

/// xorshift: deterministic pseudo-random numbers.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<T: Clone>(&mut self, v: &[T]) -> T {
        v[self.below(v.len() as u64) as usize].clone()
    }
}

/// A standalone manager (operations on): its controllers don't run, so the
/// test plays the download.
async fn manager() -> (tempfile::TempDir, Arc<VmManager>) {
    let dir = tempfile::tempdir().unwrap();
    let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
    assert!(m.import_operations_supported());
    (dir, m)
}

/// A new image `name` to download from a URL, as a pull records it.
fn new_image(name: &str) -> Image {
    let mut i: Image = serde_json::from_value(serde_json::json!({
        "id": format!("id-{name}"),
        "name": name,
        "source": {"kind": "url", "url": format!("https://example.com/{name}.img")},
        "status": {"state": "downloading", "received_bytes": 0},
        "format": "qcow2",
        "virtual_size_bytes": 0,
        "file_size_bytes": 0,
        "sha256": "",
        "arch": crate::images::catalog::Arch::host().unwrap().as_str(),
        "created_at": 0,
    }))
    .unwrap();
    i.status = ImageStatus::Downloading {
        received_bytes: 0,
        total_bytes: None,
    };
    i
}

/// Image `id` as the store has it: what the step reads.
fn stored(m: &VmManager, id: &str) -> Option<Image> {
    crate::store::stored_images(&m.database(), id, None)
        .unwrap()
        .0
}

/// The download's write of image `id`'s status, as the leader's download
/// (or its extraction, or the image controller) writes it.
fn download(m: &VmManager, id: &str, status: ImageStatus) {
    let mut i = m.images.get_image(id).unwrap();
    i.status = status;
    m.images.put_image(&i).unwrap();
}

fn downloading(r: u64, t: u64) -> ImageStatus {
    ImageStatus::Downloading {
        received_bytes: r,
        total_bytes: Some(t),
    }
}

/// Steps `id` once; the operation after it, and whether this step ended it.
fn step(ops: &Operations, id: &str) -> (Op, bool) {
    let n = advance(ops, id, glidex_ops::now_ms()).unwrap();
    (ops.get(id).unwrap().unwrap(), matches!(n, Next::Ended(_)))
}

/// A start writes the image and its operation in one write, the image
/// naming it; the step follows the download to its end, and the image names
/// no operation after.
#[tokio::test]
async fn a_start_records_both_and_the_operation_follows_the_download() {
    let (_d, m) = manager().await;
    let ops = m.operations().clone();
    let (img, op) = m
        .__start_pull_for_tests(new_image("noble"), None, "api:u1")
        .unwrap();
    let op = op.unwrap();
    assert_eq!(op.spec.target, "image:id-noble");
    assert_eq!(op.spec.work.kind(), "import-image");
    assert_eq!(op.spec.work.unit(), "bytes");
    assert_eq!(op.spec.work.start_action(), "pullImage");
    assert_eq!(op.spec.work.cancel_action(), "deleteImage");
    assert_eq!(op.spec.work.controller(), "image-import");
    assert_eq!(op.spec.deadline_ms, None);
    assert_eq!(op.meta.scope, super::Scope::default());
    assert_eq!(img.operation.as_deref(), Some(op.meta.id.as_str()));
    assert_eq!(
        stored(&m, "id-noble").unwrap().operation.as_deref(),
        Some(op.meta.id.as_str())
    );
    assert!(ops.get(&op.meta.id).unwrap().unwrap().running());
    let id = op.meta.id.clone();

    let (o, _) = step(&ops, &id);
    assert_eq!((o.status.phase.as_str(), o.status.done), ("downloading", 0));
    download(&m, "id-noble", downloading(300, 1000));
    let (o, _) = step(&ops, &id);
    assert_eq!(
        (o.status.done, o.status.total, o.status.message.as_str()),
        (300, 1000, "downloading noble")
    );
    download(&m, "id-noble", ImageStatus::Verifying);
    let (o, _) = step(&ops, &id);
    assert_eq!(o.status.phase, "verifying");
    // The write that ends the pull clears the image's operation.
    download(&m, "id-noble", ImageStatus::Ready);
    assert_eq!(stored(&m, "id-noble").unwrap().operation, None);
    let (o, ended) = step(&ops, &id);
    assert!(ended);
    assert_eq!(
        (
            o.status.state,
            o.status.message.as_str(),
            o.status.phase.as_str()
        ),
        (State::Done, "noble is ready", "ready")
    );
    assert_eq!(o.status.done, o.status.total);
    // Ended once.
    assert!(matches!(
        advance(&ops, &id, glidex_ops::now_ms()).unwrap(),
        Next::Over
    ));
}

/// A failed download ends it failed with its reason, and the image names
/// no operation after.
#[tokio::test]
async fn a_failed_download_fails_the_operation() {
    let (_d, m) = manager().await;
    let ops = m.operations().clone();
    let (_, op) = m
        .__start_pull_for_tests(new_image("noble"), None, "api:u1")
        .unwrap();
    let id = op.unwrap().meta.id;
    download(
        &m,
        "id-noble",
        ImageStatus::Failed {
            reason: "HTTP 404 from https://example.com/noble.img".into(),
        },
    );
    assert_eq!(stored(&m, "id-noble").unwrap().operation, None);
    let (o, ended) = step(&ops, &id);
    assert!(ended);
    assert_eq!(o.status.state, State::Failed);
    assert_eq!(
        o.status.message,
        "HTTP 404 from https://example.com/noble.img"
    );
}

/// A repeated catalog pull while the download is in flight answers the
/// image as before (`created` false), and its running operation (D6).
#[tokio::test]
async fn a_repeated_pull_answers_the_running_operation() {
    let (_d, m) = manager().await;
    let key = "ubuntu-24.04";
    let arch = crate::images::catalog::Arch::host().unwrap();
    let entry = crate::images::catalog::find(key).unwrap();
    let url = entry.for_arch(arch).unwrap().url.to_string();
    let mut img = new_image("ubuntu-24.04");
    img.source = ImageSource::Catalog {
        key: key.into(),
        url,
        version: String::new(),
    };
    let (_, op) = m.__start_pull_for_tests(img, None, "api:u1").unwrap();
    let op = op.unwrap();
    let (r, created, again) = m
        .pull_image(
            PullImageRequest {
                catalog: Some(key.into()),
                ..Default::default()
            },
            "api:u2",
        )
        .await
        .unwrap();
    assert!(!created);
    assert_eq!(r.id, "id-ubuntu-24.04");
    assert_eq!(r.operation.as_deref(), Some(op.meta.id.as_str()));
    let (a, new) = again.unwrap();
    assert!(!new);
    assert_eq!(a.meta.id, op.meta.id);
    // And a retry of the image in flight answers it too.
    let (_, again) = m.retry_image("id-ubuntu-24.04", "api:u2").unwrap();
    assert_eq!(
        again.map(|(o, n)| (o.meta.id, n)),
        Some((op.meta.id, false))
    );
}

/// A retry of a failed image is a new operation, written with the retry;
/// refused while the operation of the pull that failed hasn't ended; a
/// second retry before the download starts again answers it; the step
/// waits for the download, then follows it.
#[tokio::test]
async fn a_retry_starts_a_new_operation() {
    let (_d, m) = manager().await;
    let ops = m.operations().clone();
    let (_, op) = m
        .__start_pull_for_tests(new_image("noble"), None, "api:u1")
        .unwrap();
    let first = op.unwrap().meta.id;
    download(
        &m,
        "id-noble",
        ImageStatus::Failed {
            reason: "connection reset".into(),
        },
    );
    // The first pull's operation hasn't seen the failure yet.
    let e = m.retry_image("noble", "api:u2").unwrap_err();
    assert!(
        matches!(&e, VmManagerError::ImagePulling { operation: Some(o), .. } if *o == first),
        "{e:?}"
    );
    assert_eq!(step(&ops, &first).0.status.state, State::Failed);
    let (r, op) = m.retry_image("noble", "api:u2").unwrap();
    let (op, new) = op.unwrap();
    assert!(new);
    assert_ne!(op.meta.id, first);
    assert_eq!(op.meta.created_by, "api:u2");
    assert_eq!(r.operation.as_deref(), Some(op.meta.id.as_str()));
    let s = stored(&m, "id-noble").unwrap();
    assert_eq!(s.operation.as_deref(), Some(op.meta.id.as_str()));
    assert!(s.retry_pending());
    // Asked again before the download starts: the same.
    let (_, again) = m.retry_image("noble", "api:u3").unwrap();
    assert_eq!(
        again.map(|(o, n)| (o.meta.id, n)),
        Some((op.meta.id.clone(), false))
    );
    let (o, _) = step(&ops, &op.meta.id);
    assert_eq!(
        (o.status.state, o.status.message.as_str()),
        (State::Running, "waiting to pull noble again")
    );
    // The image controller starts it again, as its retry round writes it.
    let mut i = m.images.get_image("noble").unwrap();
    i.applied_retry_seq = i.retry_seq;
    i.status = downloading(0, 10);
    m.images.put_image(&i).unwrap();
    assert_eq!(
        stored(&m, "id-noble").unwrap().operation.as_deref(),
        Some(op.meta.id.as_str())
    );
    download(&m, "id-noble", downloading(10, 10));
    step(&ops, &op.meta.id);
    download(&m, "id-noble", ImageStatus::Ready);
    let (o, ended) = step(&ops, &op.meta.id);
    assert!(ended);
    assert_eq!(o.status.state, State::Done);
}

/// `DELETE /images/{id}` during a pull is its cancel (D29): the operation's
/// cancel is asked as the deleter, the image goes, and it ends cancelled. A
/// delete refused (a disk waiting for the image) cancels nothing.
#[tokio::test]
async fn a_delete_during_a_pull_ends_it_cancelled() {
    let (_d, m) = manager().await;
    let ops = m.operations().clone();
    let (_, op) = m
        .__start_pull_for_tests(new_image("noble"), None, "api:u1")
        .unwrap();
    let id = op.unwrap().meta.id;
    download(&m, "id-noble", downloading(5, 10));
    step(&ops, &id);

    // A disk waiting for it: the delete is refused, and nothing cancelled.
    let mut d = crate::images::Disk::new(
        "d1".into(),
        "data".into(),
        "p".into(),
        crate::images::qemu_img::DiskFormat::Qcow2,
        1 << 30,
        crate::images::DiskOrigin::Image {
            image_id: "id-noble".into(),
            mode: Default::default(),
        },
    );
    d.phase = crate::images::DiskPhase::Pending;
    m.images.put_disk(&d).unwrap();
    let e = m.delete_image("noble", "api:u3").await.unwrap_err();
    assert!(
        matches!(e, VmManagerError::Image(ImageError::InUse(_))),
        "{e:?}"
    );
    let o = ops.get(&id).unwrap().unwrap();
    assert!(o.running() && o.spec.cancel.is_none());
    // The disk no longer waits for it.
    d.origin = crate::images::DiskOrigin::Blank;
    m.images.put_disk(&d).unwrap();

    let gone = m.delete_image("noble", "api:u3").await.unwrap();
    assert!(gone.is_none(), "deleted at once on a standalone host");
    let o = ops.get(&id).unwrap().unwrap();
    assert_eq!(
        o.spec.cancel.as_ref().map(|c| c.by.as_str()),
        Some("api:u3")
    );
    assert_eq!(stored(&m, "id-noble"), None);
    let (o, ended) = step(&ops, &id);
    assert!(ended);
    assert_eq!(
        (
            o.status.state,
            o.status.message.as_str(),
            o.status.phase.as_str()
        ),
        (
            State::Cancelled,
            "cancelled; image id-noble was deleted before its pull ended",
            "cancelled"
        )
    );
}

/// O11: a catalog pull's kernel image is part of its operation: recorded
/// naming it, the operation extracting once the image is ready, and done
/// when the kernel has ended, a kernel's failure in its message.
#[tokio::test]
async fn a_catalog_pull_ends_when_its_kernel_has() {
    let (_d, m) = manager().await;
    let ops = m.operations().clone();
    let (_, op) = m
        .__start_pull_for_tests(new_image("noble"), Some("noble-kernel".into()), "api:u1")
        .unwrap();
    let op = op.unwrap();
    let Work::ImportImage {
        kernel: Some(kid), ..
    } = &op.spec.work
    else {
        panic!("a kernel: {:?}", op.spec.work);
    };
    let k = stored(&m, kid).unwrap();
    assert_eq!(k.name, "noble-kernel");
    assert_eq!(k.status, ImageStatus::Extracting);
    assert_eq!(k.for_image.as_deref(), Some("id-noble"));
    assert_eq!(k.operation.as_deref(), Some(op.meta.id.as_str()));
    download(&m, "id-noble", ImageStatus::Ready);
    let (o, ended) = step(&ops, &op.meta.id);
    assert!(!ended);
    assert_eq!(
        (o.status.phase.as_str(), o.status.message.as_str()),
        (
            "extracting",
            "noble is ready; extracting its kernel noble-kernel"
        )
    );
    // Deleting the kernel isn't the pull's cancel.
    download(
        &m,
        kid,
        ImageStatus::Failed {
            reason: "no kernel found in the image".into(),
        },
    );
    assert_eq!(stored(&m, kid).unwrap().operation, None);
    let (o, ended) = step(&ops, &op.meta.id);
    assert!(ended);
    assert_eq!(o.status.state, State::Done);
    assert_eq!(
        o.status.message,
        "noble is ready, but its kernel noble-kernel failed: no kernel found in the image"
    );

    // A kernel deleted while it is extracted: done, saying so; not cancelled.
    let (_, op) = m
        .__start_pull_for_tests(new_image("jammy"), Some("jammy-kernel".into()), "api:u1")
        .unwrap();
    let op = op.unwrap();
    download(&m, "id-jammy", ImageStatus::Ready);
    m.delete_image("jammy-kernel", "api:u3").await.unwrap();
    assert!(ops.get(&op.meta.id).unwrap().unwrap().spec.cancel.is_none());
    let (o, ended) = step(&ops, &op.meta.id);
    assert!(ended);
    assert_eq!(o.status.state, State::Done);
    assert!(o.status.message.contains("wasn't extracted"), "{o:?}");
}

/// O11 with D29: a catalog pull cancelled by deleting its image takes its
/// kernel record with it, so no failed kernel is left behind; a kernel that
/// was extracted stays when its image is deleted.
#[tokio::test]
async fn a_cancelled_pull_leaves_no_kernel_behind() {
    let (_d, m) = manager().await;
    let ops = m.operations().clone();
    let (_, op) = m
        .__start_pull_for_tests(new_image("noble"), Some("noble-kernel".into()), "api:u1")
        .unwrap();
    let op = op.unwrap();
    let Work::ImportImage {
        kernel: Some(kid), ..
    } = op.spec.work.clone()
    else {
        panic!("a kernel: {:?}", op.spec.work);
    };
    download(&m, "id-noble", downloading(5, 10));
    m.delete_image("noble", "api:u3").await.unwrap();
    assert_eq!(stored(&m, "id-noble"), None);
    assert_eq!(stored(&m, &kid), None, "its kernel went with it");
    let (o, ended) = step(&ops, &op.meta.id);
    assert!(ended);
    assert_eq!(o.status.state, State::Cancelled);

    // Pulled with its kernel: deleting the image keeps the kernel.
    let (_, op) = m
        .__start_pull_for_tests(new_image("jammy"), Some("jammy-kernel".into()), "api:u1")
        .unwrap();
    let op = op.unwrap();
    let Work::ImportImage {
        kernel: Some(kid), ..
    } = op.spec.work.clone()
    else {
        panic!("a kernel: {:?}", op.spec.work);
    };
    download(&m, "id-jammy", ImageStatus::Ready);
    download(&m, &kid, ImageStatus::Ready);
    m.delete_image("jammy", "api:u3").await.unwrap();
    assert_eq!(stored(&m, "id-jammy"), None);
    assert_eq!(stored(&m, &kid).unwrap().status, ImageStatus::Ready);
}

/// O12: a download a new leader restarts from zero: the progress goes back
/// (the runner allows it for this kind), and the message says so.
#[tokio::test]
async fn a_download_restarted_on_a_new_leader_goes_back() {
    let (_d, m) = manager().await;
    let (_, op) = m
        .__start_pull_for_tests(new_image("noble"), None, "api:u1")
        .unwrap();
    let id = op.unwrap().meta.id;
    let ops = Operations::new(m.database());
    ops.set_member("node-a");
    download(&m, "id-noble", downloading(600, 1000));
    assert_eq!(step(&ops, &id).0.status.done, 600);
    // Another member leads: the same record, until its download restarts.
    let ops = Operations::new(m.database());
    ops.set_member("node-b");
    assert!(matches!(
        advance(&ops, &id, glidex_ops::now_ms()).unwrap(),
        Next::After(_)
    ));
    download(&m, "id-noble", downloading(0, 1000));
    let (o, _) = step(&ops, &id);
    assert_eq!(o.status.done, 0, "back");
    assert_eq!(
        o.status.message,
        "downloading noble (restarted on a new leader)"
    );
    download(&m, "id-noble", downloading(400, 1000));
    let (o, _) = step(&ops, &id);
    assert_eq!(o.status.done, 400);
    assert!(o.status.message.ends_with("(restarted on a new leader)"));
    download(&m, "id-noble", ImageStatus::Ready);
    let (o, ended) = step(&ops, &id);
    assert!(ended && o.status.state == State::Done);
}

/// What the model expects of one operation.
#[derive(Debug, Default)]
struct Known {
    image: String,
    kernel: Option<String>,
    /// How it must end, once the image says.
    end: Option<State>,
    /// Ended, as the runner said (exactly once).
    ended: Option<State>,
}

/// Starts, repeats, retries, the download's progress, verifying, ready and
/// failures, restarts from zero after a leader change, catalog pulls'
/// kernels extracted or failed, deletes and cancels (`CancelOperation`'s:
/// the delete as the asker), and leader changes, at random, against a model:
/// each operation ends exactly once, and as its image ended (done at ready,
/// whatever its kernel; failed at failed; cancelled when deleted); one runs
/// per image, and a retry or a repeat answers it; the image names the
/// running one while its pull runs, and none after; the step never writes
/// an image.
#[tokio::test]
async fn random_pulls_against_a_model() {
    for seed in 1..=8u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15) | 1);
        let (_d, m) = manager().await;
        let db = m.database();
        let mut ops = Operations::new(db.clone());
        let mut member = 0u32;
        ops.set_member("node-0");
        let mut known: BTreeMap<String, Known> = BTreeMap::new();
        let mut images: Vec<String> = Vec::new();
        let mut next = 0u32;
        let images_now = |m: &VmManager| -> Vec<Image> { m.images.list_images() };
        for round in 0..300u32 {
            let ctx = format!("seed {seed} round {round}");
            match rng.below(100) {
                // A new pull, with a kernel or not.
                0..=9 => {
                    let name = format!("img{next}");
                    next += 1;
                    let kernel = (rng.below(2) == 0).then(|| format!("{name}-kernel"));
                    let (_, op) = m
                        .__start_pull_for_tests(new_image(&name), kernel, "api:u1")
                        .unwrap();
                    let op = op.unwrap();
                    let kid = match &op.spec.work {
                        Work::ImportImage { kernel, .. } => kernel.clone(),
                        _ => unreachable!(),
                    };
                    known.insert(
                        op.meta.id.clone(),
                        Known {
                            image: format!("id-{name}"),
                            kernel: kid,
                            ..Default::default()
                        },
                    );
                    images.push(format!("id-{name}"));
                }
                // The download: progress, a restart, verifying, ready, failed.
                10..=44 if !images.is_empty() => {
                    let id = rng.pick(&images);
                    let Ok(i) = m.images.get_image(&id) else {
                        continue;
                    };
                    if i.deletion_requested_at.is_some() {
                        continue;
                    }
                    let st = match (&i.status, rng.below(10)) {
                        (ImageStatus::Downloading { received_bytes, .. }, 0..=4) => {
                            downloading(received_bytes + 1 + rng.below(100), 1000)
                        }
                        (ImageStatus::Downloading { .. }, 5) => ImageStatus::Verifying,
                        (ImageStatus::Downloading { .. } | ImageStatus::Verifying, 6..=7) => {
                            ImageStatus::Ready
                        }
                        (ImageStatus::Downloading { .. } | ImageStatus::Verifying, 8) => {
                            ImageStatus::Failed {
                                reason: format!("failed in {ctx}"),
                            }
                        }
                        // The image controller's retry round.
                        (ImageStatus::Failed { .. }, _) if i.retry_pending() => {
                            let mut i = i.clone();
                            i.applied_retry_seq = i.retry_seq;
                            i.status = downloading(0, 1000);
                            m.images.put_image(&i).unwrap();
                            continue;
                        }
                        _ => continue,
                    };
                    let ended = match &st {
                        ImageStatus::Ready => Some(State::Done),
                        ImageStatus::Failed { .. } => Some(State::Failed),
                        _ => None,
                    };
                    let running = i.operation.clone();
                    download(&m, &id, st);
                    if let (Some(e), Some(op)) = (ended, running) {
                        let k = known.get_mut(&op).unwrap();
                        assert!(k.end.is_none(), "{ctx}");
                        k.end = Some(e);
                    }
                }
                // A kernel's extraction ends, once its image is ready.
                45..=52 => {
                    let ks: Vec<(String, String)> = known
                        .values()
                        .filter_map(|k| k.kernel.clone().map(|kid| (k.image.clone(), kid)))
                        .collect();
                    if ks.is_empty() {
                        continue;
                    }
                    let (img, kid) = rng.pick(&ks);
                    let (Ok(i), Ok(k)) = (m.images.get_image(&img), m.images.get_image(&kid))
                    else {
                        continue;
                    };
                    if i.status == ImageStatus::Ready
                        && k.status == ImageStatus::Extracting
                        && k.deletion_requested_at.is_none()
                    {
                        download(
                            &m,
                            &kid,
                            if rng.below(2) == 0 {
                                ImageStatus::Ready
                            } else {
                                ImageStatus::Failed {
                                    reason: "no kernel".into(),
                                }
                            },
                        );
                    }
                }
                // A delete, or a cancel through the operation (its delete as
                // the asker, then its cancel).
                53..=60 if !images.is_empty() => {
                    let id = rng.pick(&images);
                    let Ok(i) = m.images.get_image(&id) else {
                        continue;
                    };
                    let running = ops
                        .running()
                        .unwrap()
                        .into_iter()
                        .find(|o| o.spec.target == format!("image:{}", i.id));
                    // Nothing refuses it here (no disk waits, no VM boots).
                    m.delete_image(&id, "api:u3").await.unwrap();
                    if let Some(op) = running {
                        // Asked as `CancelOperation` does, after its delete.
                        if rng.below(2) == 0 {
                            ops.cancel(&op.meta.id, "api:u3", glidex_ops::now_ms())
                                .unwrap();
                        }
                        let o = ops.get(&op.meta.id).unwrap().unwrap();
                        assert_eq!(
                            o.spec.cancel.map(|c| c.by),
                            Some("api:u3".to_string()),
                            "{ctx}: the delete asked its cancel"
                        );
                        // Its image gone with a cancel asked: cancelled,
                        // whatever the image said before.
                        known.get_mut(&op.meta.id).unwrap().end = Some(State::Cancelled);
                    }
                    images.retain(|x| *x != id);
                    assert_eq!(stored(&m, &id), None, "{ctx}");
                }
                // A retry: of a failed image, a new operation, or refused
                // while the last one runs; of one in flight, its operation.
                61..=66 if !images.is_empty() => {
                    let id = rng.pick(&images);
                    let Ok(i) = m.images.get_image(&id) else {
                        continue;
                    };
                    let running = ops
                        .running()
                        .unwrap()
                        .into_iter()
                        .find(|o| o.spec.target == format!("image:{id}"));
                    let got = m.retry_image(&id, "api:u2");
                    match &i.status {
                        ImageStatus::Failed { .. } if i.retry_pending() => {
                            let (_, Some((o, false))) = got.unwrap() else {
                                panic!("{ctx}")
                            };
                            assert_eq!(Some(o.meta.id), i.operation, "{ctx}");
                        }
                        ImageStatus::Failed { .. } => match running {
                            Some(r) => assert!(
                                matches!(&got, Err(VmManagerError::ImagePulling { operation: Some(o), .. }) if *o == r.meta.id),
                                "{ctx}: {got:?}"
                            ),
                            None => {
                                let (_, Some((o, true))) = got.unwrap() else {
                                    panic!("{ctx}")
                                };
                                known.insert(
                                    o.meta.id.clone(),
                                    Known {
                                        image: id.clone(),
                                        ..Default::default()
                                    },
                                );
                            }
                        },
                        ImageStatus::Downloading { .. } | ImageStatus::Verifying => {
                            let (_, o) = got.unwrap();
                            assert_eq!(
                                o.map(|(o, n)| (o.meta.id, n)),
                                i.operation.clone().map(|o| (o, false)),
                                "{ctx}"
                            );
                        }
                        _ => assert!(got.is_err(), "{ctx}"),
                    }
                }
                // A leader change: the runner opened again over the store, on
                // another member, whose download starts again from zero.
                67..=71 => {
                    member += 1;
                    ops = Operations::new(db.clone());
                    ops.set_member(&format!("node-{member}"));
                    for i in images_now(&m) {
                        if matches!(i.status, ImageStatus::Downloading { .. })
                            && i.deletion_requested_at.is_none()
                        {
                            download(&m, &i.id, downloading(0, 1000));
                        }
                    }
                }
                // The runner steps an operation.
                _ => {
                    let running: Vec<String> = ops
                        .running()
                        .unwrap()
                        .into_iter()
                        .map(|o| o.meta.id)
                        .collect();
                    if running.is_empty() {
                        continue;
                    }
                    let id = rng.pick(&running);
                    let before = images_now(&m);
                    let n = advance(&ops, &id, glidex_ops::now_ms()).unwrap();
                    assert_eq!(images_now(&m), before, "{ctx}: the step wrote an image");
                    if let Next::Ended(o) = n {
                        let k = known.get_mut(&id).unwrap();
                        assert!(k.ended.is_none(), "{ctx}: ended twice");
                        k.ended = Some(o.status.state);
                    }
                }
            }
            // A pulled image names the running operation while its pull
            // runs, and none after. (A catalog pull's kernel may outlive its
            // operation, when its image failed or went, until its
            // extraction fails for that.)
            for i in images_now(&m).into_iter().filter(|i| i.for_image.is_none()) {
                if let Some(op) = &i.operation {
                    let o = ops.get(op).unwrap().unwrap();
                    assert!(o.running(), "{ctx}: {} names ended {op}", i.name);
                    assert!(
                        i.in_progress() || i.retry_pending(),
                        "{ctx}: {} names {op} after its pull",
                        i.name
                    );
                }
            }
            let mut per_image = BTreeMap::new();
            for o in ops.running().unwrap() {
                assert!(
                    per_image.insert(o.spec.target.clone(), ()).is_none(),
                    "{ctx}: two running on {}",
                    o.spec.target
                );
            }
        }
        // Drain: every image ends (kernels too), and the runner sees it.
        for i in images_now(&m) {
            if i.deletion_requested_at.is_some() {
                continue;
            }
            if (i.in_progress() || i.retry_pending()) && i.for_image.is_none() {
                let op = i.operation.clone();
                let mut i = i.clone();
                i.applied_retry_seq = i.retry_seq;
                i.status = ImageStatus::Ready;
                m.images.put_image(&i).unwrap();
                if let Some(op) = op {
                    let k = known.get_mut(&op).unwrap();
                    if k.end.is_none() {
                        k.end = Some(State::Done);
                    }
                }
            }
        }
        for i in images_now(&m) {
            if i.status == ImageStatus::Extracting {
                download(&m, &i.id, ImageStatus::Ready);
            }
        }
        for _ in 0..5 {
            for o in ops.running().unwrap() {
                if let Next::Ended(e) = advance(&ops, &o.meta.id, glidex_ops::now_ms()).unwrap() {
                    let k = known.get_mut(&o.meta.id).unwrap();
                    assert!(k.ended.is_none(), "seed {seed}: ended twice");
                    k.ended = Some(e.status.state);
                }
            }
        }
        assert!(ops.running().unwrap().is_empty(), "seed {seed}");
        for (id, k) in &known {
            assert_eq!(
                k.ended, k.end,
                "seed {seed}: {id} of {} ended as its image did",
                k.image
            );
            let o = ops.get(id).unwrap().unwrap();
            assert_eq!(Some(o.status.state), k.ended, "seed {seed}: {id}");
        }
        for i in images_now(&m) {
            assert_eq!(i.operation, None, "seed {seed}: {}", i.name);
        }
    }
}
