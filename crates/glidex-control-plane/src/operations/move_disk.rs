//! The `move-disk` kind (spec/34-operations.md D24, D25): an operation that
//! follows a disk's move to another datastore, the disk's `moving`
//! (spec/24-storage.md §8.3), and never steps it. The mover copies and
//! writes the disk as before; the operation's step reads the disk and
//! copies what it says.
//!
//! The move and the operation are written together, in one write of the
//! start (D25). The mover clears `moving` when the move ends, done or not,
//! and a failure adds the event `MoveFailed` in the same write. So a step
//! that finds `moving` cleared tells the end from where the disk is: on the
//! destination datastore, done; elsewhere, failed (or cancelled, if a
//! cancel was asked). Unlike a migration's record, `moving` is also gone
//! when the disk is: that ends the operation failed, or cancelled after a
//! cancel.
//!
//! A cancel (D26) is asked once by the runner (`OnCancel::Follow`): the
//! leader sets `moving.cancel_asked` ([`crate::state::VmManager::cancel_move_of`]).
//! The mover stops its copy, removes the temporary copy and clears
//! `moving` with the disk where it was, which ends the operation
//! `cancelled`; or, its copy in place already (the point of no return),
//! finishes the move, which ends it `done`.
//!
//! Progress (D27): the mover records the bytes its copy has written in
//! `moving.bytes`, and the step shows them as `done` of the disk's size,
//! capped and never going back. A move that waits for its image on the
//! destination (`MovePending`) for more than an hour is ended failed by its
//! mover (O10), which ends the operation failed with its reason.

use super::runner::Step;
use super::{Op, Work};
use crate::images::Disk;

/// How long the step waits when nothing changed: a write of the disk wakes
/// the runner sooner, where one rings (a cluster's applied writes).
pub const LOOK_AGAIN_MS: u64 = 2_000;

/// The names a step's messages use (the host check of OP2 found ids in
/// them): the destination's, the datastore the disk is on now, and the
/// mover's. Each falls back to its id.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Names {
    pub destination: Option<String>,
    pub current: Option<String>,
    pub mover: Option<String>,
}

/// The phase an ended `move-disk` operation shows.
pub fn end_phase(state: crate::operations::State) -> &'static str {
    match state {
        crate::operations::State::Done => "moved",
        crate::operations::State::Cancelled => "cancelled",
        _ => "failed",
    }
}

/// One step of a `move-disk` operation `op` at Unix ms `now`: from its disk
/// as the store has it (`None`: deleted), read after `op`, and the message
/// of the disk's last `MoveFailed` event since the operation started.
pub fn step(op: &Op, disk: Option<&Disk>, failure: Option<&str>, names: &Names, now: u64) -> Step {
    let Work::MoveDisk {
        disk: id,
        datastore,
        ..
    } = &op.spec.work
    else {
        return Step::Fail("not a disk move".into());
    };
    let cancel_asked = op.spec.cancel.is_some();
    let dst = names.destination.as_deref().unwrap_or(datastore);
    let Some(d) = disk else {
        return if cancel_asked {
            Step::Cancelled(format!("disk {id} was deleted before its move ended"))
        } else {
            Step::Fail(format!("disk {id} was deleted before its move ended"))
        };
    };
    let Some(m) = d.moving.as_ref() else {
        let here = names.current.as_deref().unwrap_or(&d.datastore);
        if d.datastore == *datastore {
            return Step::Done(format!("moved to datastore {dst}"));
        }
        if cancel_asked {
            return Step::Cancelled(format!("cancelled; it stays on datastore {here}"));
        }
        return Step::Fail(match failure {
            Some(why) => format!("the move to datastore {dst} failed: {why}"),
            None => format!("the move to datastore {dst} failed; it stays on datastore {here}"),
        });
    };
    if m.operation.as_deref() != Some(op.meta.id.as_str()) {
        return Step::Fail(
            "the disk's move no longer names this operation: another move replaced it".into(),
        );
    }
    let mover = names.mover.as_deref().unwrap_or(&m.mover);
    let pending = d
        .conditions
        .iter()
        .find(|c| c.kind == "Ready" && c.reason == "MovePending");
    // Onto hyperstor, the leader makes the volume first, and removes it if
    // the move won't happen (spec/24-storage.md §8.6).
    let to_make = m.volume_made == Some(false);
    let (phase, message) = match pending {
        _ if m.stopped.is_some() => (
            if cancel_asked {
                "cancelling"
            } else {
                "stopping"
            },
            format!("the copy has stopped: removing what it left on datastore {dst}"),
        ),
        // The leader has asked the mover to stop (D26).
        _ if cancel_asked && m.cancel_asked => (
            "cancelling",
            format!(
                "cancel asked: node {mover} stops the copy to datastore {dst}, unless it is in place"
            ),
        ),
        Some(c) if to_make => (
            "pending",
            format!(
                "waiting to make the volume on datastore {dst}: {}",
                c.message
            ),
        ),
        None if to_make => ("preparing", format!("making the volume on datastore {dst}")),
        None if m.checking => (
            "checking",
            format!("reading the copy on datastore {dst} back on node {mover}"),
        ),
        Some(c) => (
            "pending",
            format!(
                "waiting on node {mover} to copy to datastore {dst}: {}",
                c.message
            ),
        ),
        None => (
            "copying",
            format!("copying to datastore {dst} on node {mover}"),
        ),
    };
    // Progress (D27): the bytes the mover has written, of the disk's size,
    // capped at it, and never going back (a cancel's write of `moving`
    // by the leader may carry an older count than the mover's last).
    let s = &op.status;
    let (done, total) = progress(s.done, m.bytes, d.size_bytes);
    if s.phase == phase && s.message == message && s.done == done && s.total == total {
        return Step::Wait(now.saturating_add(LOOK_AGAIN_MS));
    }
    Step::Progress {
        phase: phase.into(),
        done,
        total,
        message,
        cursor: s.cursor.clone(),
    }
}

/// A move's `done` and `total` (D27), from what the operation shows
/// (`done`), the bytes the mover has recorded (`bytes`) and the disk's
/// size (`size`, its estimated size: a made disk's virtual size): the
/// bytes capped at the size, never below what was shown. A sparse disk's
/// copy writes only its data, so `done` may end short of `total` and the
/// move then ends done.
pub fn progress(done: u64, bytes: u64, size: u64) -> (u64, u64) {
    (done.max(bytes.min(size)), size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::qemu_img::DiskFormat;
    use crate::images::{DiskOrigin, MoveSpec};
    use crate::operations::Scope;

    const T0: u64 = 1_800_000_000_000;

    fn op() -> Op {
        Op::new(
            "op1".into(),
            Work::MoveDisk {
                disk: "d1".into(),
                datastore: "ds-nfs".into(),
                node: None,
                flatten: false,
            },
            "disk:d1".into(),
            "api:u1".into(),
            Scope::default(),
            T0,
        )
    }

    fn disk(moving: Option<&str>) -> Disk {
        let mut d = Disk::new(
            "d1".into(),
            "data".into(),
            "p".into(),
            DiskFormat::Qcow2,
            1 << 30,
            DiskOrigin::Blank,
        );
        d.node = Some("n1".into());
        d.operation = moving.map(str::to_string);
        d.moving = moving.map(|o| MoveSpec {
            datastore: "ds-nfs".into(),
            node: None,
            mover: "n1".into(),
            flatten: false,
            raw: false,
            operation: Some(o.into()),
            cancel_asked: false,
            bytes: 0,
            records_source: false,
            volume_made: None,
            stopped: None,
            checking: false,
        });
        d
    }

    fn names() -> Names {
        Names {
            destination: Some("nfs".into()),
            current: Some("local".into()),
            mover: Some("node-a".into()),
        }
    }

    /// A move onto hyperstor shows whose turn it is (spec/24-storage.md
    /// §8.6).
    #[test]
    fn a_move_onto_hyperstor_shows_its_phases() {
        use crate::images::MoveStopped;
        let (o, mut d) = (op(), disk(Some("op1")));
        let phase = |o: &Op, d: &Disk| match step(o, Some(d), None, &names(), T0) {
            Step::Progress { phase, message, .. } => (phase, message),
            s => panic!("{s:?}"),
        };
        d.moving.as_mut().unwrap().volume_made = Some(false);
        let (p, m) = phase(&o, &d);
        assert_eq!(
            (p.as_str(), m.as_str()),
            ("preparing", "making the volume on datastore nfs")
        );
        d.moving.as_mut().unwrap().volume_made = Some(true);
        assert_eq!(phase(&o, &d).0, "copying");
        d.moving.as_mut().unwrap().checking = true;
        let (p, m) = phase(&o, &d);
        assert_eq!(p, "checking");
        assert_eq!(m, "reading the copy on datastore nfs back on node node-a");
        d.moving.as_mut().unwrap().stopped = Some(MoveStopped::default());
        assert_eq!(phase(&o, &d).0, "stopping");
        let mut c = op();
        c.spec.cancel = Some(glidex_ops::Cancel {
            by: "api:u2".into(),
            at_ms: T0,
        });
        assert_eq!(phase(&c, &d).0, "cancelling");
    }

    /// Each end: on the destination, done; elsewhere, failed with the
    /// `MoveFailed` event's message, or a message of its own without one;
    /// cancelled when a cancel was asked; the disk gone, failed or
    /// cancelled; a move of another operation's, failed. Messages name the
    /// datastores and the node by name.
    #[test]
    fn every_end_maps_to_the_operation() {
        let o = op();
        let mut moved = disk(None);
        moved.datastore = "ds-nfs".into();
        assert_eq!(
            step(&o, Some(&moved), None, &names(), T0),
            Step::Done("moved to datastore nfs".into())
        );
        // A failure the mover recorded, or none read.
        let stayed = disk(None);
        assert_eq!(
            step(
                &o,
                Some(&stayed),
                Some("it stays on datastore local: qemu-img failed"),
                &names(),
                T0
            ),
            Step::Fail(
                "the move to datastore nfs failed: it stays on datastore local: qemu-img failed"
                    .into()
            )
        );
        assert_eq!(
            step(&o, Some(&stayed), None, &names(), T0),
            Step::Fail("the move to datastore nfs failed; it stays on datastore local".into())
        );
        // The disk gone.
        assert_eq!(
            step(&o, None, None, &names(), T0),
            Step::Fail("disk d1 was deleted before its move ended".into())
        );
        // Another operation's move, or one without any (D30's).
        let mut other = disk(Some("op2"));
        assert!(matches!(
            step(&o, Some(&other), None, &names(), T0),
            Step::Fail(m) if m.contains("another move replaced it")
        ));
        other.moving.as_mut().unwrap().operation = None;
        assert!(matches!(
            step(&o, Some(&other), None, &names(), T0),
            Step::Fail(_)
        ));

        // A cancel asked (D26, task 2): the end it then has.
        let mut c = op();
        c.spec.cancel = Some(glidex_ops::Cancel {
            by: "api:u2".into(),
            at_ms: T0,
        });
        assert_eq!(
            step(&c, Some(&stayed), Some("cancelled"), &names(), T0),
            Step::Cancelled("cancelled; it stays on datastore local".into())
        );
        assert_eq!(
            step(&c, None, None, &names(), T0),
            Step::Cancelled("disk d1 was deleted before its move ended".into())
        );
        // Past the point of no return: done all the same.
        assert_eq!(
            step(&c, Some(&moved), None, &names(), T0),
            Step::Done("moved to datastore nfs".into())
        );
        use crate::operations::State;
        assert_eq!(end_phase(State::Done), "moved");
        assert_eq!(end_phase(State::Failed), "failed");
        assert_eq!(end_phase(State::Cancelled), "cancelled");
    }

    /// While it moves: copying, or waiting for its image on the destination
    /// (`MovePending`, with the condition's message); names by name, or ids
    /// when the names aren't known; nothing new is a wait; the total is the
    /// disk's size.
    #[test]
    fn a_move_in_progress_shows_its_phase() {
        let mut o = op();
        let d = disk(Some("op1"));
        let Step::Progress {
            phase,
            message,
            done,
            total,
            ..
        } = step(&o, Some(&d), None, &names(), T0)
        else {
            panic!("progress");
        };
        assert_eq!(
            (phase.as_str(), message.as_str(), done, total),
            (
                "copying",
                "copying to datastore nfs on node node-a",
                0,
                1 << 30
            )
        );
        assert!(matches!(
            step(&o, Some(&d), None, &Names::default(), T0),
            Step::Progress { message, .. } if message == "copying to datastore ds-nfs on node n1"
        ));
        o.status.phase = phase;
        o.status.message = message;
        o.status.total = total;
        assert_eq!(
            step(&o, Some(&d), None, &names(), T0),
            Step::Wait(T0 + LOOK_AGAIN_MS)
        );
        let mut waiting = d.clone();
        waiting.conditions.push(crate::models::Condition {
            kind: "Ready".into(),
            status: crate::models::Tristate::False,
            reason: "MovePending".into(),
            message: "the image isn't on datastore nfs yet".into(),
            last_transition_at: 0,
        });
        assert!(matches!(
            step(&o, Some(&waiting), None, &names(), T0),
            Step::Progress { phase, message, .. } if phase == "pending"
                && message == "waiting on node node-a to copy to datastore nfs: the image isn't on datastore nfs yet"
        ));

        // Cancelled (D26): once the leader has asked the mover, copying or
        // pending, it shows cancelling until the mover ends the move.
        o.spec.cancel = Some(glidex_ops::Cancel {
            by: "api:u2".into(),
            at_ms: T0,
        });
        assert!(
            matches!(
                step(&o, Some(&waiting), None, &names(), T0),
                Step::Progress { phase, .. } if phase == "pending"
            ),
            "not asked of the mover yet"
        );
        for mut d in [d.clone(), waiting] {
            d.moving.as_mut().unwrap().cancel_asked = true;
            assert!(matches!(
                step(&o, Some(&d), None, &names(), T0),
                Step::Progress { phase, message, .. } if phase == "cancelling"
                    && message == "cancel asked: node node-a stops the copy to datastore nfs, unless it is in place"
            ));
        }
    }

    /// Progress (D27): the mover's bytes into `done`, capped at the disk's
    /// size (`total`), never going back; a change of it alone is a
    /// progress, none is a wait.
    #[test]
    fn a_moves_progress_is_capped_and_never_goes_back() {
        assert_eq!(progress(0, 0, 100), (0, 100));
        assert_eq!(progress(0, 40, 100), (40, 100));
        assert_eq!(progress(40, 70, 100), (70, 100));
        assert_eq!(progress(70, 250, 100), (100, 100), "capped");
        assert_eq!(progress(70, 30, 100), (70, 100), "never back");

        let mut o = op();
        let mut d = disk(Some("op1"));
        d.moving.as_mut().unwrap().bytes = 300 << 20;
        let Step::Progress {
            phase,
            message,
            done,
            total,
            ..
        } = step(&o, Some(&d), None, &names(), T0)
        else {
            panic!("progress");
        };
        assert_eq!(
            (phase.as_str(), done, total),
            ("copying", 300 << 20, 1 << 30)
        );
        (o.status.phase, o.status.message) = (phase, message);
        (o.status.done, o.status.total) = (done, total);
        assert_eq!(
            step(&o, Some(&d), None, &names(), T0),
            Step::Wait(T0 + LOOK_AGAIN_MS)
        );
        // More written: a progress of it alone.
        d.moving.as_mut().unwrap().bytes = 700 << 20;
        assert!(matches!(
            step(&o, Some(&d), None, &names(), T0),
            Step::Progress { done, total, .. } if done == 700 << 20 && total == 1 << 30
        ));
        // Fewer (an older count the leader's cancel carried): unchanged.
        d.moving.as_mut().unwrap().bytes = 100 << 20;
        assert_eq!(
            step(&o, Some(&d), None, &names(), T0),
            Step::Wait(T0 + LOOK_AGAIN_MS)
        );
        // More than the disk (a qcow2 copy's metadata): capped.
        d.moving.as_mut().unwrap().bytes = 2 << 30;
        assert!(matches!(
            step(&o, Some(&d), None, &names(), T0),
            Step::Progress { done, .. } if done == 1 << 30
        ));
    }
}
