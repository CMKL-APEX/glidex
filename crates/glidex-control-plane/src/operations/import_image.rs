//! The `import-image` kind (spec/34-operations.md D28, D29, O11, O12): an
//! operation that follows a pull, `POST /images` from the catalog or a URL
//! or `POST /images/{id}/retry`, through the image's `status`
//! (spec/10-images.md), and never writes the image. The leader downloads,
//! verifies and installs as before; the operation's step reads the image and
//! copies what it says.
//!
//! The image and the operation are written together, in the start's one
//! write, and the image names the operation (`operation`) until the write
//! that ends its pull. So the step maps the image's status: `Downloading`
//! to the bytes received of the download's size, `Verifying` and
//! `Extracting` to their phases; `Ready` ends it `done` and `Failed` ends it
//! `failed` with its reason. A catalog pull's kernel image (O11) is part of
//! the same operation: it ends when both have, and a kernel that failed
//! leaves it `done`, its message saying so.
//!
//! The cancel is today's: deleting the image (D29), which the cancel's
//! request makes itself, asking the operation's cancel first; a
//! `DELETE /images/{id}` does the same. So an image gone, or being deleted,
//! after a cancel was asked ends it `cancelled`; gone without one (nothing
//! deletes an image that way but a delete), `failed`.
//!
//! A change of leader restarts a download from zero (the new leader has no
//! partial file): the progress goes back, and the message says so (O12).
//! The step records the member it runs on in the cursor with its progress,
//! so a download that starts again under another member than the one that
//! saw it last is one a new leader restarted.

use super::runner::Step;
use super::{Op, Work};
use crate::images::{Image, ImageStatus};

/// How long the step waits when nothing changed: a write of the image wakes
/// the runner sooner, where one rings (a cluster's applied writes).
pub const LOOK_AGAIN_MS: u64 = 2_000;

/// What the step adds to its messages once a download has restarted from
/// zero under a new leader (O12).
pub const RESTARTED_ON_A_NEW_LEADER: &str = "restarted on a new leader";

/// The phase an ended `import-image` operation shows.
pub fn end_phase(state: crate::operations::State) -> &'static str {
    match state {
        crate::operations::State::Done => "ready",
        crate::operations::State::Cancelled => "cancelled",
        _ => "failed",
    }
}

/// The step's cursor: the member that recorded the progress last, and what
/// became of the download before (a restart).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cursor {
    pub member: String,
    pub restart: Restart,
}

/// A download that went back to zero, and why.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Restart {
    #[default]
    None,
    /// Under the member that recorded the progress before: an attempt of
    /// its own (a server that refused to resume).
    Again,
    /// Under another member: a new leader's (O12).
    NewLeader,
}

impl Cursor {
    pub fn read(c: &[u8]) -> Cursor {
        let s = String::from_utf8_lossy(c);
        let (member, why) = s.split_once('\n').unwrap_or((&s, ""));
        Cursor {
            member: member.to_string(),
            restart: match why {
                "again" => Restart::Again,
                "new-leader" => Restart::NewLeader,
                _ => Restart::None,
            },
        }
    }

    pub fn bytes(&self) -> Vec<u8> {
        let why = match self.restart {
            Restart::None => "",
            Restart::Again => "again",
            Restart::NewLeader => "new-leader",
        };
        format!("{}\n{why}", self.member).into_bytes()
    }

    /// What the messages add.
    fn note(&self) -> &'static str {
        match self.restart {
            Restart::None => "",
            Restart::Again => " (restarted from zero)",
            Restart::NewLeader => " (restarted on a new leader)",
        }
    }
}

/// One step of an `import-image` operation `op` at Unix ms `now`: from its
/// image and, for a catalog pull, its kernel image, as the store has them
/// (`None`: deleted), read after `op`, on member `me` (a node id).
pub fn step(op: &Op, image: Option<&Image>, kernel: Option<&Image>, me: &str, now: u64) -> Step {
    let Work::ImportImage {
        image: id,
        kernel: kernel_id,
    } = &op.spec.work
    else {
        return Step::Fail("not an image pull".into());
    };
    let cancel_asked = op.spec.cancel.is_some();
    let s = &op.status;
    let Some(img) = image else {
        // Deleted: a cancel's, or a delete's seen under way (D29).
        let m = format!("image {id} was deleted before its pull ended");
        return if cancel_asked || s.phase == "deleting" {
            Step::Cancelled(format!("cancelled; {m}"))
        } else {
            Step::Fail(m)
        };
    };
    let name = &img.name;
    let mut cursor = Cursor::read(&s.cursor);
    let (phase, done, total, message) = if img.deletion_requested_at.is_some() {
        (
            "deleting",
            s.done,
            s.total,
            format!("image {name} is being deleted"),
        )
    } else {
        // An image that names another operation, or none, while its pull
        // runs: another pull replaced this one.
        if (img.in_progress() || img.retry_pending())
            && img.operation.as_deref() != Some(op.meta.id.as_str())
        {
            return Step::Fail(format!(
                "image {name}'s pull no longer names this operation: another pull replaced it"
            ));
        }
        match &img.status {
            ImageStatus::Failed { .. } if img.retry_pending() => (
                "downloading",
                s.done,
                s.total,
                format!("waiting to pull {name} again"),
            ),
            ImageStatus::Failed { reason } => return Step::Fail(reason.clone()),
            // An upload is no pull: no operation names it.
            ImageStatus::Uploading => return Step::Fail(format!("image {name} is an upload")),
            ImageStatus::Missing => {
                return Step::Fail(format!("image {name}'s file is missing"));
            }
            ImageStatus::Downloading {
                received_bytes,
                total_bytes,
            } => {
                let (r, t) = (*received_bytes, total_bytes.unwrap_or(0));
                // Back from where it was: a restart from zero (O12), a new
                // leader's when another member saw it last.
                if r < s.done && s.phase == "downloading" {
                    cursor.restart = if !cursor.member.is_empty() && cursor.member != me {
                        Restart::NewLeader
                    } else {
                        Restart::Again
                    };
                }
                ("downloading", r, t, format!("downloading {name}"))
            }
            ImageStatus::Verifying => (
                "verifying",
                s.done.max(s.total),
                s.total,
                format!("verifying {name}"),
            ),
            ImageStatus::Extracting => (
                "extracting",
                s.done,
                s.total,
                format!("extracting kernel {name}"),
            ),
            ImageStatus::Ready => {
                let Some(kid) = kernel_id else {
                    return Step::Done(format!("{name} is ready"));
                };
                // A catalog pull's kernel (O11): the operation ends when it
                // has, and a kernel that failed leaves it done.
                match kernel {
                    Some(k) if k.deletion_requested_at.is_none() => match &k.status {
                        ImageStatus::Ready => {
                            return Step::Done(format!(
                                "{name} is ready, with its kernel {}",
                                k.name
                            ));
                        }
                        ImageStatus::Failed { reason } if !k.retry_pending() => {
                            return Step::Done(format!(
                                "{name} is ready, but its kernel {} failed: {reason}",
                                k.name
                            ));
                        }
                        ImageStatus::Missing => {
                            return Step::Done(format!(
                                "{name} is ready, but its kernel {}'s file is missing",
                                k.name
                            ));
                        }
                        _ => (
                            "extracting",
                            s.total,
                            s.total,
                            format!("{name} is ready; extracting its kernel {}", k.name),
                        ),
                    },
                    _ => {
                        return Step::Done(format!(
                            "{name} is ready, but its kernel {kid} wasn't extracted: it is gone"
                        ));
                    }
                }
            }
        }
    };
    let message = format!("{message}{}", cursor.note());
    if s.phase == phase && s.message == message && s.done == done && s.total == total {
        return Step::Wait(now.saturating_add(LOOK_AGAIN_MS));
    }
    cursor.member = me.to_string();
    Step::Progress {
        phase: phase.into(),
        done,
        total,
        message,
        cursor: cursor.bytes(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::{Scope, State};

    const T0: u64 = 1_800_000_000_000;

    fn op(kernel: bool) -> Op {
        Op::new(
            "op1".into(),
            Work::ImportImage {
                image: "i1".into(),
                kernel: kernel.then(|| "k1".into()),
            },
            "image:i1".into(),
            "api:u1".into(),
            Scope::default(),
            T0,
        )
    }

    fn image(id: &str, name: &str, status: ImageStatus, operation: Option<&str>) -> Image {
        let mut i: Image = serde_json::from_value(serde_json::json!({
            "id": id,
            "name": name,
            "source": {"kind": "url", "url": "https://example.com/x.img"},
            "status": {"state": "ready"},
            "format": "qcow2",
            "virtual_size_bytes": 0,
            "file_size_bytes": 0,
            "sha256": "",
            "arch": "x86_64",
            "created_at": 0,
        }))
        .unwrap();
        i.status = status;
        i.operation = operation.map(str::to_string);
        i
    }

    fn downloading(r: u64, t: Option<u64>) -> Image {
        image(
            "i1",
            "noble",
            ImageStatus::Downloading {
                received_bytes: r,
                total_bytes: t,
            },
            Some("op1"),
        )
    }

    /// Applies a progress step to `o`, as the runner's write does.
    fn apply(o: &mut Op, s: Step) {
        let Step::Progress {
            phase,
            done,
            total,
            message,
            cursor,
        } = s
        else {
            panic!("a progress: {s:?}");
        };
        o.status.phase = phase;
        o.status.done = done;
        o.status.total = total;
        o.status.message = message;
        o.status.cursor = cursor;
    }

    /// Downloading: the bytes received of the download's size; nothing new
    /// is a wait; verifying and extracting are their phases.
    #[test]
    fn a_pull_in_progress_shows_its_phase_and_bytes() {
        let mut o = op(false);
        let s = step(&o, Some(&downloading(0, None)), None, "n1", T0);
        assert!(
            matches!(&s, Step::Progress { phase, done: 0, total: 0, message, .. }
            if phase == "downloading" && message == "downloading noble")
        );
        apply(&mut o, s);
        assert_eq!(
            step(&o, Some(&downloading(0, None)), None, "n1", T0),
            Step::Wait(T0 + LOOK_AGAIN_MS)
        );
        let s = step(&o, Some(&downloading(300, Some(1000))), None, "n1", T0);
        assert!(matches!(
            &s,
            Step::Progress {
                done: 300,
                total: 1000,
                ..
            }
        ));
        apply(&mut o, s);
        let v = image("i1", "noble", ImageStatus::Verifying, Some("op1"));
        let s = step(&o, Some(&v), None, "n1", T0);
        assert!(
            matches!(&s, Step::Progress { phase, done: 1000, total: 1000, message, .. }
            if phase == "verifying" && message == "verifying noble")
        );
        // A retry of an extracted kernel, extracting.
        let e = image("i1", "noble", ImageStatus::Extracting, Some("op1"));
        assert!(matches!(
            step(&o, Some(&e), None, "n1", T0),
            Step::Progress { phase, .. } if phase == "extracting"
        ));
    }

    /// Each end: ready, done; failed, failed with its reason; missing,
    /// failed; deleted, cancelled after a cancel or a delete seen under way,
    /// failed otherwise; another pull's, failed.
    #[test]
    fn every_end_maps_to_the_operation() {
        let o = op(false);
        let ready = image("i1", "noble", ImageStatus::Ready, None);
        assert_eq!(
            step(&o, Some(&ready), None, "n1", T0),
            Step::Done("noble is ready".into())
        );
        let failed = image(
            "i1",
            "noble",
            ImageStatus::Failed {
                reason: "checksum mismatch".into(),
            },
            None,
        );
        assert_eq!(
            step(&o, Some(&failed), None, "n1", T0),
            Step::Fail("checksum mismatch".into())
        );
        let missing = image("i1", "noble", ImageStatus::Missing, None);
        assert!(matches!(
            step(&o, Some(&missing), None, "n1", T0),
            Step::Fail(m) if m.contains("missing")
        ));
        // Gone, with nothing asked: failed.
        assert_eq!(
            step(&o, None, None, "n1", T0),
            Step::Fail("image i1 was deleted before its pull ended".into())
        );
        // Gone after a cancel (a CancelOperation's or a DELETE's): cancelled.
        let mut c = op(false);
        c.spec.cancel = Some(glidex_ops::Cancel {
            by: "api:u2".into(),
            at_ms: T0,
        });
        assert_eq!(
            step(&c, None, None, "n1", T0),
            Step::Cancelled("cancelled; image i1 was deleted before its pull ended".into())
        );
        // Being deleted: `deleting`, then gone: cancelled even without a
        // cancel recorded.
        let mut d = op(false);
        let mut deleting = downloading(10, Some(100));
        deleting.deletion_requested_at = Some(1);
        let s = step(&d, Some(&deleting), None, "n1", T0);
        assert!(matches!(&s, Step::Progress { phase, message, .. }
            if phase == "deleting" && message == "image noble is being deleted"));
        apply(&mut d, s);
        assert!(matches!(step(&d, None, None, "n1", T0), Step::Cancelled(_)));
        // Ready after a cancel (the delete refused, or past it): done.
        assert_eq!(
            step(&c, Some(&ready), None, "n1", T0),
            Step::Done("noble is ready".into())
        );
        // Another pull's, or none's, while in progress.
        let other = image(
            "i1",
            "noble",
            ImageStatus::Downloading {
                received_bytes: 0,
                total_bytes: None,
            },
            Some("op2"),
        );
        assert!(matches!(
            step(&o, Some(&other), None, "n1", T0),
            Step::Fail(m) if m.contains("another pull replaced it")
        ));
        assert_eq!(end_phase(State::Done), "ready");
        assert_eq!(end_phase(State::Failed), "failed");
        assert_eq!(end_phase(State::Cancelled), "cancelled");
    }

    /// A retry's start: the image still `Failed`, its retry asked and naming
    /// this operation, is waiting to be pulled again, not failed.
    #[test]
    fn a_retry_waits_for_its_download() {
        let o = op(false);
        let mut f = image(
            "i1",
            "noble",
            ImageStatus::Failed {
                reason: "HTTP 404".into(),
            },
            Some("op1"),
        );
        f.retry_seq = 1;
        assert!(matches!(
            step(&o, Some(&f), None, "n1", T0),
            Step::Progress { phase, message, .. }
                if phase == "downloading" && message == "waiting to pull noble again"
        ));
        f.operation = Some("op0".into());
        assert!(matches!(step(&o, Some(&f), None, "n1", T0), Step::Fail(_)));
    }

    /// O11: a catalog pull's kernel. The image ready, the kernel still
    /// extracting: extracting; the kernel ready: done; failed: done, saying
    /// so; gone or never made: done, saying so.
    #[test]
    fn a_catalog_pull_ends_with_its_kernel() {
        let o = op(true);
        let ready = image("i1", "noble", ImageStatus::Ready, None);
        let k = |s| image("k1", "noble-kernel", s, Some("op1"));
        assert!(matches!(
            step(&o, Some(&ready), Some(&k(ImageStatus::Extracting)), "n1", T0),
            Step::Progress { phase, message, .. } if phase == "extracting"
                && message == "noble is ready; extracting its kernel noble-kernel"
        ));
        assert_eq!(
            step(&o, Some(&ready), Some(&k(ImageStatus::Ready)), "n1", T0),
            Step::Done("noble is ready, with its kernel noble-kernel".into())
        );
        assert_eq!(
            step(
                &o,
                Some(&ready),
                Some(&k(ImageStatus::Failed {
                    reason: "no kernel in the image".into()
                })),
                "n1",
                T0
            ),
            Step::Done(
                "noble is ready, but its kernel noble-kernel failed: no kernel in the image".into()
            )
        );
        assert!(matches!(
            step(&o, Some(&ready), None, "n1", T0),
            Step::Done(m) if m.contains("wasn't extracted")
        ));
        // The image failing fails it, whatever the kernel.
        let failed = image(
            "i1",
            "noble",
            ImageStatus::Failed {
                reason: "HTTP 500".into(),
            },
            None,
        );
        assert_eq!(
            step(
                &o,
                Some(&failed),
                Some(&k(ImageStatus::Extracting)),
                "n1",
                T0
            ),
            Step::Fail("HTTP 500".into())
        );
    }

    /// O12: a download restarted from zero by a new leader goes back, and
    /// says so for the rest of the pull; one the same member restarts says
    /// it restarted from zero.
    #[test]
    fn a_download_restarted_on_a_new_leader_goes_back_and_says_so() {
        let mut o = op(false);
        let s = step(&o, Some(&downloading(600, Some(1000))), None, "n1", T0);
        apply(&mut o, s);
        assert_eq!(Cursor::read(&o.status.cursor).member, "n1");
        // A new leader's first look, before its download restarts: nothing
        // new, nothing written.
        assert_eq!(
            step(&o, Some(&downloading(600, Some(1000))), None, "n2", T0),
            Step::Wait(T0 + LOOK_AGAIN_MS)
        );
        let s = step(&o, Some(&downloading(0, Some(1000))), None, "n2", T0);
        assert!(
            matches!(&s, Step::Progress { done: 0, total: 1000, message, .. }
            if message == "downloading noble (restarted on a new leader)"
                && message.contains(RESTARTED_ON_A_NEW_LEADER))
        );
        apply(&mut o, s);
        // Forwards again, still saying so.
        let s = step(&o, Some(&downloading(200, Some(1000))), None, "n2", T0);
        assert!(matches!(&s, Step::Progress { done: 200, message, .. }
            if message.contains(RESTARTED_ON_A_NEW_LEADER)));
        apply(&mut o, s);
        // The same member starting again: from zero.
        let mut a = op(false);
        let s = step(&a, Some(&downloading(600, Some(1000))), None, "n1", T0);
        apply(&mut a, s);
        assert!(matches!(
            step(&a, Some(&downloading(0, Some(1000))), None, "n1", T0),
            Step::Progress { message, .. } if message == "downloading noble (restarted from zero)"
        ));
        assert_eq!(
            Cursor::read(&Cursor::default().bytes()),
            Cursor::default(),
            "the cursor reads back"
        );
    }
}
