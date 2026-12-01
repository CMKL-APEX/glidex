//! The `migrate` kind (spec/34-operations.md D19–D21): an operation that
//! follows a live migration's record, the VM's `status.migration`
//! (spec/32-live-migration.md §4), and never steps it. The leader, the
//! source and the target step the record as before; the operation's step
//! reads it and copies what it says: the phase, the memory sent against the
//! VM's (unit `bytes`, O8), and the end.
//!
//! The record and the operation are written together, in one write of the
//! start (D20), and only the commit clears the record. So a step that
//! finds the VM without a record knows the migration committed; one that
//! finds a record naming another operation knows another migration
//! replaced it; and a VM gone ends it as failed.

use super::runner::Step;
use super::{Op, Work};
use crate::models::{MigrationPhase, Vm};

/// How long the step waits when nothing changed: a write of the VM wakes
/// the runner sooner.
pub const LOOK_AGAIN_MS: u64 = 30_000;

/// A phase as the operation shows it (`status.phase`).
pub fn phase_name(p: MigrationPhase) -> &'static str {
    match p {
        MigrationPhase::Checking => "checking",
        MigrationPhase::Preparing => "preparing",
        MigrationPhase::Copying => "copying",
        MigrationPhase::Switching => "switching",
        MigrationPhase::Committed => "committed",
        MigrationPhase::Cancelling => "cancelling",
        MigrationPhase::Failed => "failed",
    }
}

/// The phase an ended `migrate` operation shows: the migration record's
/// last, which the commit clears before the step can copy it (a phase left
/// at `copying` or `cancelling` after the end read as still going).
pub fn end_phase(state: crate::operations::State) -> &'static str {
    match state {
        crate::operations::State::Done => phase_name(MigrationPhase::Committed),
        _ => phase_name(MigrationPhase::Failed),
    }
}

/// The VM's memory, in bytes: the progress's `total`.
pub fn memory_bytes(vm: &Vm) -> u64 {
    u64::from(vm.config().mem_size_mib) * 1024 * 1024
}

/// The step of migrate operation `op` at Unix ms `now`, from `vm`, the VM
/// as the store has it, read after `op` (`None`: deleted).
/// One step of a `migrate` operation: from its VM as the store has it, and
/// `node`, the name of the node its messages name (the migration's target,
/// or where the VM runs once it has moved); its id when the name isn't
/// known.
pub fn step(op: &Op, vm: Option<&Vm>, node: Option<&str>, now: u64) -> Step {
    let Work::Migrate { vm: id, .. } = &op.spec.work else {
        return Step::Fail("not a migration".into());
    };
    let Some(vm) = vm else {
        return Step::Fail(format!("VM {id} was deleted before its migration ended"));
    };
    let Some(m) = vm.status.migration.as_ref() else {
        // Only the commit clears the record (spec/32 §4, step 5).
        let node = node.unwrap_or_else(|| {
            vm.status
                .placement
                .as_ref()
                .map_or("?", |p| p.node.as_str())
        });
        return Step::Done(format!("migrated to node {node}"));
    };
    if m.operation.as_deref() != Some(op.meta.id.as_str()) {
        return Step::Fail(
            "the VM's migration record no longer names this operation: another migration replaced it"
                .into(),
        );
    }
    let node = node.unwrap_or(m.target.as_str());
    let reason = |default: &str| {
        if m.reason.is_empty() {
            default.to_string()
        } else {
            m.reason.clone()
        }
    };
    match m.phase {
        MigrationPhase::Committed => return Step::Done(format!("migrated to node {node}")),
        // A cancel someone asked for (through the operation or the old
        // route) ends it cancelled; a failure, or a time limit, failed.
        MigrationPhase::Failed if m.cancel_asked => return Step::Cancelled(reason("cancelled")),
        MigrationPhase::Failed => return Step::Fail(reason("the migration failed")),
        _ => {}
    }
    let total = memory_bytes(vm);
    // A pre-copy can send more than the VM's memory: capped until the end
    // (O8), and never going back.
    let done = m.bytes.min(total).max(op.status.done.min(total));
    let mut message = match m.phase {
        MigrationPhase::Preparing => format!("preparing node {node}"),
        MigrationPhase::Copying => format!("copying to node {node}"),
        MigrationPhase::Switching => format!("switching to node {node}"),
        MigrationPhase::Cancelling => format!("cancelling: {}", reason("cancelling")),
        p => phase_name(p).to_string(),
    };
    if m.iteration > 0 && matches!(m.phase, MigrationPhase::Copying) {
        message.push_str(&format!(", pass {}", m.iteration));
    }
    let phase = phase_name(m.phase).to_string();
    let s = &op.status;
    if s.phase == phase && s.done == done && s.total == total && s.message == message {
        return Step::Wait(now.saturating_add(LOOK_AGAIN_MS));
    }
    Step::Progress {
        phase,
        done,
        total,
        message,
        cursor: s.cursor.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Migration;
    use crate::operations::Scope;

    const T0: u64 = 1_800_000_000_000;
    const MIB: u64 = 1024 * 1024;

    fn op() -> Op {
        Op::new(
            "op1".into(),
            Work::Migrate {
                vm: "v1".into(),
                node: None,
                downtime_ms: None,
            },
            "vm:v1".into(),
            "api:u1".into(),
            Scope::default(),
            T0,
        )
    }

    fn vm(m: Option<Migration>) -> Vm {
        vm_on("v1", "node-a", 1024, m)
    }

    /// VM `id` on `node`, with `mib` of memory and migration record `m`.
    pub(crate) fn vm_on(id: &str, node: &str, mib: u32, m: Option<Migration>) -> Vm {
        let config = serde_json::from_value(serde_json::json!({
            "vcpu_count": 1, "mem_size_mib": mib, "rootfs_path": "/d", "kernel_args": "",
            "kernel_image_path": "/k"
        }))
        .unwrap();
        let mut v = Vm::new(id.into(), config);
        v.id = id.into();
        v.project = "p".into();
        v.status.placement =
            Some(serde_json::from_value(serde_json::json!({ "node": node, "at": 1 })).unwrap());
        v.status.migration = m;
        v
    }

    fn record(phase: MigrationPhase) -> Migration {
        Migration {
            target: "node-b".into(),
            phase,
            operation: Some("op1".into()),
            ..Default::default()
        }
    }

    /// Each phase in progress is copied with its progress; `Committed`
    /// (never stored) and a cleared record end it done; `Failed` ends it
    /// failed with its reason, or cancelled when a cancel was asked.
    #[test]
    fn every_phase_and_end_maps_to_the_operation() {
        let o = op();
        for (p, name, msg) in [
            (MigrationPhase::Checking, "checking", "checking"),
            (
                MigrationPhase::Preparing,
                "preparing",
                "preparing node node-b",
            ),
            (MigrationPhase::Copying, "copying", "copying to node node-b"),
            (
                MigrationPhase::Switching,
                "switching",
                "switching to node node-b",
            ),
            (
                MigrationPhase::Cancelling,
                "cancelling",
                "cancelling: cancelling",
            ),
        ] {
            assert_eq!(
                step(&o, Some(&vm(Some(record(p)))), None, T0),
                Step::Progress {
                    phase: name.into(),
                    done: 0,
                    total: 1024 * MIB,
                    message: msg.into(),
                    cursor: vec![],
                },
                "{p:?}"
            );
        }
        assert_eq!(
            step(
                &o,
                Some(&vm(Some(record(MigrationPhase::Committed)))),
                None,
                T0
            ),
            Step::Done("migrated to node node-b".into())
        );
        // The commit cleared the record: the VM is on its new node.
        let mut moved = vm(None);
        moved.status.placement.as_mut().unwrap().node = "node-b".into();
        assert_eq!(
            step(&o, Some(&moved), None, T0),
            Step::Done("migrated to node node-b".into())
        );

        let mut failed = record(MigrationPhase::Failed);
        assert_eq!(
            step(&o, Some(&vm(Some(failed.clone()))), None, T0),
            Step::Fail("the migration failed".into())
        );
        failed.reason = "the target wasn't ready within 120 s".into();
        assert_eq!(
            step(&o, Some(&vm(Some(failed.clone()))), None, T0),
            Step::Fail("the target wasn't ready within 120 s".into())
        );
        failed.reason = "cancelled by api:u2".into();
        failed.cancel_asked = true;
        assert_eq!(
            step(&o, Some(&vm(Some(failed))), None, T0),
            Step::Cancelled("cancelled by api:u2".into())
        );

        let mut cancelling = record(MigrationPhase::Cancelling);
        cancelling.reason = "cancelled by api:u2".into();
        assert!(matches!(
            step(&o, Some(&vm(Some(cancelling))), None, T0),
            Step::Progress { message, .. } if message == "cancelling: cancelled by api:u2"
        ));
    }

    /// The VM gone, or a record of another operation's, ends it failed.
    /// The host check of 2026-12-01: messages named the node by its id.
    /// They name it by its name when the runner knows it, and its id
    /// otherwise; an ended operation shows the phase it ended in.
    #[test]
    fn messages_name_the_node_and_an_end_shows_its_phase() {
        let o = op();
        let Step::Progress { message, .. } = step(
            &o,
            Some(&vm(Some(record(MigrationPhase::Copying)))),
            Some("web-2"),
            T0,
        ) else {
            panic!("progress");
        };
        assert_eq!(message, "copying to node web-2");
        assert_eq!(
            step(
                &o,
                Some(&vm(Some(record(MigrationPhase::Committed)))),
                Some("web-2"),
                T0
            ),
            Step::Done("migrated to node web-2".into())
        );
        let mut moved = vm(None);
        moved.status.placement.as_mut().unwrap().node = "node-b".into();
        assert_eq!(
            step(&o, Some(&moved), Some("web-2"), T0),
            Step::Done("migrated to node web-2".into())
        );
        use crate::operations::State;
        assert_eq!(end_phase(State::Done), "committed");
        assert_eq!(end_phase(State::Cancelled), "failed");
        assert_eq!(end_phase(State::Failed), "failed");
    }

    #[test]
    fn a_vm_gone_or_another_record_fails_it() {
        let o = op();
        assert!(matches!(step(&o, None, None, T0), Step::Fail(m) if m.contains("deleted")));
        let mut other = record(MigrationPhase::Copying);
        other.operation = Some("op2".into());
        assert!(matches!(
            step(&o, Some(&vm(Some(other.clone()))), None, T0),
            Step::Fail(m) if m.contains("no longer names this operation")
        ));
        // One from before operations names none (D23): not this one's.
        other.operation = None;
        assert!(matches!(
            step(&o, Some(&vm(Some(other))), None, T0),
            Step::Fail(_)
        ));
    }

    /// The memory sent is the progress, capped at the VM's memory, never
    /// going back; the pass is in the message; nothing new is a wait.
    #[test]
    fn progress_is_the_memory_sent_capped_at_the_vms() {
        let mut o = op();
        let mut m = record(MigrationPhase::Copying);
        m.bytes = 300 * MIB;
        m.iteration = 2;
        let Step::Progress {
            done,
            total,
            message,
            ..
        } = step(&o, Some(&vm(Some(m.clone()))), None, T0)
        else {
            panic!()
        };
        assert_eq!((done, total), (300 * MIB, 1024 * MIB));
        assert_eq!(message, "copying to node node-b, pass 2");

        // A pre-copy sends more than the memory: capped.
        m.bytes = 5000 * MIB;
        assert!(matches!(
            step(&o, Some(&vm(Some(m.clone()))), None, T0),
            Step::Progress { done, .. } if done == 1024 * MIB
        ));
        // Recorded already: nothing new, a wait.
        o.status.phase = "copying".into();
        o.status.done = 1024 * MIB;
        o.status.total = 1024 * MIB;
        o.status.message = "copying to node node-b, pass 2".into();
        assert_eq!(
            step(&o, Some(&vm(Some(m.clone()))), None, T0),
            Step::Wait(T0 + LOOK_AGAIN_MS)
        );
        // Fewer bytes than recorded doesn't take it back.
        m.bytes = 10 * MIB;
        m.iteration = 3;
        assert!(matches!(
            step(&o, Some(&vm(Some(m))), None, T0),
            Step::Progress { done, .. } if done == 1024 * MIB
        ));
        // Not filled yet (spec/32 §14): 0 of the memory.
        let o = op();
        assert!(matches!(
            step(&o, Some(&vm(Some(record(MigrationPhase::Copying)))), None, T0),
            Step::Progress { done: 0, total, .. } if total == 1024 * MIB
        ));
    }
}
