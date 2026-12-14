//! The leader's runner of long operations (spec/34-operations.md D3, D4,
//! D5): one task per running operation, which steps it from its record.
//!
//! A step is [`advance`]: it reads the record and, in one write conditional
//! on what it read, ends it (cancelled, past its deadline, done or failed),
//! records a failed try to retry after a backoff, or records the kind's
//! progress. Each kind's step looks only at the record and at what the kind
//! follows, read after it ([`Seen`]: a `migrate` operation's VM, D19), so it
//! is safe to repeat, and a new leader carries on where the record says.
//!
//! A cancel is taken as the kind says ([`OnCancel`]): most kinds end at
//! their next step, after undoing what they can; a kind that follows work
//! it doesn't drive asks that work to stop, once ([`Next::Act`], then
//! [`acted`]), and follows it on to its own end (D21: a migration's cancel;
//! D26: a disk move's).
//!
//! [`run`] runs while this member is a server: whenever it leads (and every
//! server has the operations table, D15) it follows every running operation
//! it doesn't follow yet, so a new leader resumes them, and prunes finished
//! ones past a week. Writes are `Origin::Operations`: on a member that no
//! longer leads they fail, and its task lets the operation go.

use super::{OnCancel, Op, Operations, State, Work};
use crate::models::Vm;
use crate::state::{VmManager, VmManagerError};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How often the runner looks for running operations it doesn't follow.
const SCAN: Duration = Duration::from_secs(2);
/// How often finished operations are pruned.
const PRUNE: Duration = Duration::from_secs(3600);
/// The longest a task waits without looking at its record again.
const LOOK_AGAIN: Duration = Duration::from_secs(30);

/// What a kind's step decided, from the record alone.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Nothing to do before Unix ms `due`.
    Wait(u64),
    /// Record this progress.
    Progress {
        phase: String,
        done: u64,
        total: u64,
        message: String,
        cursor: Vec<u8>,
    },
    /// It is done.
    Done(String),
    /// It is done short of its total: `done` of `total` units reached (a
    /// CA rotation whose old CA retired with nodes not renewed). The end
    /// keeps that count instead of counting every unit.
    DoneOf {
        message: String,
        done: u64,
        total: u64,
    },
    /// This try failed and is tried again after a backoff (D4).
    Retry(String),
    /// It failed for good.
    Fail(String),
    /// What it follows ended after a cancel asked for (D21).
    Cancelled(String),
    /// Do this outside the store, then step again: an evacuation's start of
    /// a child, or its cancel of its children (D34, D35). The act records
    /// what it did in the record itself.
    Act(Act),
}

/// What a kind's step reads besides its record, read after it (so never
/// older than the record).
#[derive(Debug, Clone, PartialEq)]
pub enum Seen {
    Nothing,
    /// A `migrate` operation's VM as the store has it (`None`: deleted),
    /// and the name of the node its messages name (the migration's target,
    /// else where the VM runs), when the node is known.
    Vm(Option<Box<Vm>>, Option<String>),
    /// A `move-disk` operation's disk as the store has it (`None`:
    /// deleted), the message of its last `MoveFailed` event since the
    /// operation started, and the names its messages use (D24).
    Disk(
        Option<Box<crate::images::Disk>>,
        Option<String>,
        super::move_disk::Names,
    ),
    /// An `import-image` operation's image and, for a catalog pull, its
    /// kernel image, as the store has them (`None`: deleted), and the member
    /// the runner runs on (D29, O11, O12).
    Image {
        image: Option<Box<crate::images::Image>>,
        kernel: Option<Box<crate::images::Image>>,
        member: String,
    },
    /// A `detach` operation's departure plan as the store has it (`None`:
    /// gone), and the names its messages use (D36).
    Plan(
        Option<Box<crate::cluster::departure::Plan>>,
        super::detach::Names,
    ),
    /// A `rotate-ca` operation's CA state, nodes and renewals (D37).
    Rotation(Box<super::rotate_ca::Rotation>),
    /// An `evacuate` operation's VMs, children and starts (D33, D35).
    Evacuation(Box<super::evacuate::Evacuation>),
}

/// What a step asks the runner to do outside the store, before it steps
/// again; recorded as done with [`acted`].
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    /// Cancel VM `vm`'s migration, as `by` asked (D21): today's cancel,
    /// which writes `Cancelling` before the guest has moved and does
    /// nothing after (decision 14). Only while the record names
    /// `operation`.
    CancelMigration {
        vm: String,
        by: String,
        operation: String,
    },
    /// Cancel disk `disk`'s move (D26): the leader sets `moving.cancel_asked`,
    /// which its mover acts on, up to the point of no return. Only while
    /// the move names `operation`.
    CancelMove {
        disk: String,
        by: String,
        operation: String,
    },
    /// Abort departure plan `plan` (D36): `abort_plan`, which returns the
    /// node to `Active`, refused past the commit. Only while the plan is
    /// frozen: an abort repeated by a new leader changes nothing.
    AbortDeparture {
        plan: String,
        by: String,
        operation: String,
    },
    /// Start VM `vm`'s migration as a child of evacuation `parent`, as `by`,
    /// its start marked at `at_ms` (D33, D35): `POST /vms/{id}/migrate`'s
    /// path with no node, the scheduler choosing. What it gave is recorded
    /// in the parent's cursor ([`super::evacuate::record_start`]).
    StartMigration {
        parent: String,
        vm: String,
        by: String,
        at_ms: u64,
    },
    /// Cancel evacuation `parent`'s running children through their own
    /// operations, as `by` (D34), then record that in its cursor.
    CancelChildren {
        parent: String,
        children: Vec<String>,
        by: String,
    },
}

/// The cursor of a following kind once it has asked its work to stop.
pub const STOP_ASKED: &[u8] = b"stop-asked";

/// What the runner does next with an operation.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    /// This call ended it: audit the end.
    Ended(Box<Op>),
    /// It isn't running (ended before, or gone): nothing to do.
    Over,
    /// Step again after this long, or sooner if the store changes (a
    /// cancel).
    After(Duration),
    /// Step again now.
    Now,
    /// Do this, record it with [`acted`], then step again.
    Act(Act),
}

/// One step of operation `id` at Unix ms `now`.
pub fn advance(ops: &Operations, id: &str, now: u64) -> Result<Next, super::Error> {
    let Some(op) = ops.get(id)? else {
        return Ok(Next::Over);
    };
    if !op.running() {
        return Ok(Next::Over);
    }
    // A cancel is honoured at the next step (D5), and a deadline ends it
    // as failed (D4), each after the kind's compensation. A kind that
    // follows its work asks it to stop, once, and follows it on (D21).
    if op.cancelling() {
        match (op.spec.work.on_cancel(), stop(&op)) {
            (OnCancel::Follow, Some(act)) if op.status.cursor != STOP_ASKED => {
                return Ok(Next::Act(act));
            }
            // Asked once: it follows its work on to the end.
            (OnCancel::Follow, _) => {}
            (OnCancel::Undo, _) => {
                let m = format!("cancelled; {}", undo(&op));
                return finish(ops, id, State::Cancelled, m, None, now);
            }
        }
    }
    if op.past_deadline(now) {
        let mut m = format!("deadline passed; {}", undo(&op));
        if op.status.attempts > 0 {
            m.push_str(&format!(
                " ({} failed tries, the last: {})",
                op.status.attempts, op.status.last_error
            ));
        }
        return finish(ops, id, State::Failed, m, None, now);
    }
    if op.status.next_try_ms > now {
        return Ok(Next::After(wait(&op, op.status.next_try_ms, now)));
    }
    let read = op.status.clone();
    // The write applies only to the record it was decided from: still
    // running, at the same step.
    let same = move |o: &Op| {
        o.running()
            && o.status.done == read.done
            && o.status.phase == read.phase
            && o.status.cursor == read.cursor
            && o.status.attempts == read.attempts
    };
    let seen = look(ops, &op)?;
    match step(&op, &seen, now) {
        Step::Wait(due) => Ok(Next::After(wait(&op, due, now))),
        Step::Progress {
            phase,
            done,
            total,
            message,
            cursor,
        } => {
            // Progress never goes back, except a pull's restarted from zero
            // (O12).
            let back = op.spec.work.progress_may_go_back();
            ops.update(id, |o| {
                if same(o) && (back || done >= o.status.done) {
                    o.status.phase = phase;
                    o.status.done = done;
                    o.status.total = total;
                    o.status.message = message;
                    o.status.cursor = cursor;
                }
            })?;
            Ok(Next::Now)
        }
        Step::Retry(e) => {
            let mut next = None;
            ops.update(id, |o| {
                if same(o) {
                    o.retry(e, now);
                    next = Some(o.status.next_try_ms);
                }
            })?;
            Ok(match next {
                Some(at) => Next::After(wait(&op, at, now)),
                None => Next::Now,
            })
        }
        Step::Done(m) => finish(ops, id, State::Done, m, None, now),
        Step::DoneOf {
            message,
            done,
            total,
        } => finish(ops, id, State::Done, message, Some((done, total)), now),
        Step::Fail(e) => finish(ops, id, State::Failed, e, None, now),
        Step::Cancelled(m) => finish(ops, id, State::Cancelled, m, None, now),
        Step::Act(a) => Ok(Next::Act(a)),
    }
}

/// Records that what [`Next::Act`] asked of running operation `id` is done,
/// so it isn't asked again (a new leader may ask once more: each act is
/// idempotent). Its new self, if it is still running.
pub fn acted(ops: &Operations, id: &str) -> Result<Option<Op>, super::Error> {
    let mut marked = false;
    let o = ops.update(id, |o| {
        if o.cancelling() {
            o.status.cursor = STOP_ASKED.to_vec();
            marked = true;
        }
    })?;
    Ok(o.filter(|_| marked))
}

/// What the kind reads besides the record, read after it.
fn look(ops: &Operations, op: &Op) -> Result<Seen, super::Error> {
    Ok(match &op.spec.work {
        Work::Migrate { vm, .. } => {
            let vm = ops.vm(vm)?;
            let node = vm.as_ref().and_then(|v| {
                v.status
                    .migration
                    .as_ref()
                    .map(|m| m.target.clone())
                    .or_else(|| v.status.placement.as_ref().map(|p| p.node.clone()))
            });
            let name = node.and_then(|n| ops.node_name(&n));
            Seen::Vm(vm.map(Box::new), name)
        }
        Work::MoveDisk {
            disk, datastore, ..
        } => {
            let (d, failed) = ops.disk_and_failure(disk, op.meta.created_ms)?;
            let names = super::move_disk::Names {
                destination: ops.datastore_name(datastore),
                current: d.as_ref().and_then(|d| ops.datastore_name(&d.datastore)),
                mover: d
                    .as_ref()
                    .and_then(|d| d.moving.as_ref())
                    .and_then(|m| ops.node_name(&m.mover)),
            };
            Seen::Disk(d.map(Box::new), failed, names)
        }
        Work::ImportImage { image, kernel } => {
            let (image, kernel) = ops.images(image, kernel.as_deref())?;
            Seen::Image {
                image: image.map(Box::new),
                kernel: kernel.map(Box::new),
                member: ops.member(),
            }
        }
        Work::Detach { node, plan, .. } => {
            let p = ops.plan(plan);
            Seen::Plan(
                p.map(Box::new),
                super::detach::Names {
                    node: ops.node_name(node),
                    server: ops.node_is_server(node),
                },
            )
        }
        Work::RotateCa { .. } => Seen::Rotation(Box::new(ops.rotation())),
        Work::Evacuate { node } => Seen::Evacuation(Box::new(ops.evacuation(op, node)?)),
        _ => Seen::Nothing,
    })
}

/// How a following kind asks its work to stop (D21).
fn stop(op: &Op) -> Option<Act> {
    match &op.spec.work {
        Work::Migrate { vm, .. } => Some(Act::CancelMigration {
            vm: vm.clone(),
            by: op.spec.cancel.as_ref().map(|c| c.by.clone())?,
            operation: op.meta.id.clone(),
        }),
        Work::MoveDisk { disk, .. } => Some(Act::CancelMove {
            disk: disk.clone(),
            by: op.spec.cancel.as_ref().map(|c| c.by.clone())?,
            operation: op.meta.id.clone(),
        }),
        Work::Detach { plan, .. } => Some(Act::AbortDeparture {
            plan: plan.clone(),
            by: op.spec.cancel.as_ref().map(|c| c.by.clone())?,
            operation: op.meta.id.clone(),
        }),
        _ => None,
    }
}

/// Ends `id` as `state`, unless it has ended already.
fn finish(
    ops: &Operations,
    id: &str,
    state: State,
    message: String,
    count: Option<(u64, u64)>,
    now: u64,
) -> Result<Next, super::Error> {
    let mut ended = false;
    let o = ops.update(id, |o| {
        ended = o.finish(state, message, now);
        // `Op::finish` counts every unit of a `done` end; a step that
        // ended short of its total says how far it got.
        if let (true, Some((done, total))) = (ended, count) {
            (o.status.done, o.status.total) = (done, total);
        }
        // The phase it ended in, for a kind whose last phase its step
        // can't see (a migration's record is cleared by its commit).
        if ended {
            match o.spec.work {
                Work::Migrate { .. } => {
                    o.status.phase = super::migrate::end_phase(state).to_string()
                }
                Work::MoveDisk { .. } => {
                    o.status.phase = super::move_disk::end_phase(state).to_string()
                }
                Work::ImportImage { .. } => {
                    o.status.phase = super::import_image::end_phase(state).to_string()
                }
                Work::Detach { .. } => o.status.phase = super::detach::end_phase(state).to_string(),
                Work::RotateCa { .. } => {
                    o.status.phase = super::rotate_ca::end_phase(state).to_string()
                }
                Work::Evacuate { .. } => {
                    o.status.phase = super::evacuate::end_phase(state).to_string()
                }
                _ => {}
            }
        }
    })?;
    Ok(match o {
        Some(o) if ended => Next::Ended(Box::new(o)),
        _ => Next::Over,
    })
}

/// How long to wait for `due`: no later than the deadline, and no longer
/// than [`LOOK_AGAIN`].
fn wait(op: &Op, due: u64, now: u64) -> Duration {
    let until = op.spec.deadline_ms.map_or(due, |d| d.min(due));
    Duration::from_millis(until.saturating_sub(now).max(1)).min(LOOK_AGAIN)
}

/// The kind's step, from the record and what it follows (D3).
fn step(op: &Op, seen: &Seen, now: u64) -> Step {
    match op.spec.work {
        Work::None => Step::Fail("no such kind".into()),
        Work::Migrate { .. } => match seen {
            Seen::Vm(vm, node) => super::migrate::step(op, vm.as_deref(), node.as_deref(), now),
            _ => Step::Fail("the VM wasn't read".into()),
        },
        Work::MoveDisk { .. } => match seen {
            Seen::Disk(d, failed, names) => {
                super::move_disk::step(op, d.as_deref(), failed.as_deref(), names, now)
            }
            _ => Step::Fail("the disk wasn't read".into()),
        },
        Work::ImportImage { .. } => match seen {
            Seen::Image {
                image,
                kernel,
                member,
            } => super::import_image::step(op, image.as_deref(), kernel.as_deref(), member, now),
            _ => Step::Fail("the image wasn't read".into()),
        },
        Work::Detach { .. } => match seen {
            Seen::Plan(p, names) => super::detach::step(op, p.as_deref(), names, now),
            _ => Step::Fail("the departure plan wasn't read".into()),
        },
        Work::RotateCa { .. } => match seen {
            Seen::Rotation(r) => super::rotate_ca::step(op, r, now),
            _ => Step::Fail("the CA state wasn't read".into()),
        },
        Work::Evacuate { .. } => match seen {
            Seen::Evacuation(e) => super::evacuate::step(op, e, now),
            _ => Step::Fail("the node's VMs weren't read".into()),
        },
        #[cfg(feature = "test-kinds")]
        Work::Sleep { ms, steps, fail } => {
            // The cursor is when the next step is due.
            let due = cursor_ms(&op.status.cursor);
            if due > now {
                return Step::Wait(due);
            }
            let done = op.status.done;
            if done >= u64::from(steps) {
                return Step::Done(format!("slept {steps} steps"));
            }
            if op.status.attempts < fail {
                return Step::Retry(format!("step {} failed", done + 1));
            }
            Step::Progress {
                phase: "sleeping".into(),
                done: done + 1,
                total: steps.into(),
                message: format!("step {} of {steps}", done + 1),
                cursor: now.saturating_add(ms).to_be_bytes().to_vec(),
            }
        }
    }
}

/// What the kind undoes when cancelled or past its deadline (D5), and says
/// in the end's message.
fn undo(op: &Op) -> String {
    match op.spec.work {
        Work::None => "nothing to undo".into(),
        Work::Migrate { .. } => "the migration was asked to cancel".into(),
        Work::MoveDisk { .. } => "the move runs to its end".into(),
        Work::ImportImage { .. } => "the pull runs to its end".into(),
        Work::Detach { .. } => "the departure plan was asked to abort".into(),
        Work::RotateCa { .. } => "a CA rotation runs to its end".into(),
        Work::Evacuate { .. } => "its running migrations were asked to cancel".into(),
        #[cfg(feature = "test-kinds")]
        Work::Sleep { steps, .. } => {
            format!("stopped after step {} of {steps}", op.status.done)
        }
    }
}

#[cfg(feature = "test-kinds")]
fn cursor_ms(c: &[u8]) -> u64 {
    <[u8; 8]>::try_from(c).map_or(0, u64::from_be_bytes)
}

/// The audit line of an operation's step that acts outside its record, or
/// of its end (D9, D18): as `system:<controller>`, under the action that
/// starts the kind, with the operation id and who started it.
pub fn audit(m: &VmManager, op: &Op, what: &str, details: serde_json::Value) {
    let mut d = serde_json::json!({
        "operation": op.meta.id,
        "kind": op.spec.work.kind(),
        "started_by": op.meta.created_by,
        "step": what,
    });
    if let (Some(o), serde_json::Value::Object(extra)) = (d.as_object_mut(), details) {
        o.extend(extra);
    }
    crate::store::audit_system(
        &m.database(),
        op.spec.work.controller(),
        op.spec.work.start_action(),
        op.meta.scope.project.as_deref(),
        &op.spec.target,
        d,
    );
}

/// The end's audit line.
fn audit_end(m: &VmManager, op: &Op) {
    let state = match op.status.state {
        State::Done => "done",
        State::Failed => "failed",
        State::Cancelled => "cancelled",
        State::Running => "running",
    };
    let mut details = serde_json::json!({
        "state": state,
        "message": op.status.message,
        "attempts": op.status.attempts,
    });
    if let Some(c) = &op.spec.cancel {
        details["cancelled_by"] = serde_json::json!(c.by);
    }
    audit(m, op, "end", details);
}

/// The operations this member follows; an entry goes when its task does,
/// aborted or not.
type Following = Arc<Mutex<HashSet<String>>>;

struct Followed(Following, String);

impl Drop for Followed {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.1);
    }
}

/// Whether this member may run operations now: it leads (or stands alone)
/// and every server has the table.
fn may_run(m: &VmManager) -> bool {
    m.database().can_write() && m.operations_supported()
}

/// Steps operation `id` until it ends, or until this member can't write it.
async fn follow(m: Arc<VmManager>, id: String, _f: Followed) {
    let ops = m.operations().clone();
    ops.set_member(&m.local_node_id());
    let mut bell = m.changed.subscribe();
    loop {
        if !may_run(&m) {
            return;
        }
        bell.borrow_and_update();
        let (o, i) = (ops.clone(), id.clone());
        let next = tokio::task::spawn_blocking(move || advance(&o, &i, glidex_ops::now_ms())).await;
        match next {
            Ok(Ok(Next::Now)) => {}
            Ok(Ok(Next::After(d))) => {
                tokio::select! {
                    _ = tokio::time::sleep(d) => {}
                    // A cancel (or any write): look again.
                    _ = bell.changed() => {}
                }
            }
            Ok(Ok(Next::Ended(op))) => {
                let m2 = m.clone();
                let _ = tokio::task::spawn_blocking(move || audit_end(&m2, &op)).await;
                return;
            }
            Ok(Ok(Next::Over)) => return,
            Ok(Ok(Next::Act(act))) => {
                if !perform(&m, &id, act).await {
                    return;
                }
            }
            Ok(Err(e)) => {
                // Another leader (or this one's next scan) carries on.
                if !super::not_leader(&e) {
                    tracing::warn!(operation = %id, "operation step: {e}");
                }
                return;
            }
            Err(_) => return,
        }
    }
}

/// Does what a step asked (D21), then records it done and audits it as a
/// step that acts outside the record (D9). `false`: it couldn't, and the
/// task lets the operation go (this member's next scan, or another
/// leader's, carries on).
async fn perform(m: &Arc<VmManager>, id: &str, act: Act) -> bool {
    let details = match &act {
        Act::StartMigration {
            parent,
            vm,
            by,
            at_ms,
        } => return start_child(m, parent, vm, by, *at_ms).await,
        Act::CancelChildren {
            parent,
            children,
            by,
        } => return cancel_children(m, parent, children, by).await,
        Act::CancelMigration { vm, by, operation } => {
            match m.cancel_migration_of(vm, by, Some(operation)).await {
                // Ended, gone, or another's: the step sees which.
                Ok(_) | Err(VmManagerError::NotMigrating(_) | VmManagerError::VmNotFound(_)) => {}
                Err(e) => {
                    tracing::warn!(operation = %id, "cancelling the migration: {e}");
                    return false;
                }
            }
            serde_json::json!({ "cancelled_by": by })
        }
        Act::CancelMove {
            disk,
            by,
            operation,
        } => {
            // Ended, gone, or another's: the step sees which.
            if let Err(e) = m.cancel_move_of(disk, operation).await {
                tracing::warn!(operation = %id, "cancelling the disk move: {e}");
                return false;
            }
            serde_json::json!({ "cancelled_by": by })
        }
        Act::AbortDeparture {
            plan,
            by,
            operation,
        } => {
            let (db, p) = (m.database(), plan.clone());
            let r = tokio::task::spawn_blocking(move || abort_departure(&db, &p)).await;
            match r {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!(operation = %operation, "aborting the departure: {e}");
                    return false;
                }
                Err(_) => return false,
            }
            serde_json::json!({ "cancelled_by": by, "plan": plan })
        }
    };
    let (ops, i) = (m.operations().clone(), id.to_string());
    match tokio::task::spawn_blocking(move || acted(&ops, &i)).await {
        Ok(Ok(Some(op))) => {
            let m2 = m.clone();
            let _ = tokio::task::spawn_blocking(move || audit(&m2, &op, "cancel", details)).await;
            true
        }
        Ok(Ok(None)) => true,
        Ok(Err(e)) => {
            if !super::not_leader(&e) {
                tracing::warn!(operation = %id, "operation step: {e}");
            }
            false
        }
        Err(_) => false,
    }
}

/// An evacuation's start of VM `vm`'s migration, as `by` (D33, D35): the
/// path `POST /vms/{id}/migrate` takes with no node. A new child's start is
/// audited under `migrateVm` with `details.parent`. What it gave is
/// recorded in the parent's cursor. `false`: it couldn't be told (a store
/// error, the VM's last migration's operation still ending), and the task
/// lets the operation go; the next scan starts it again.
async fn start_child(m: &Arc<VmManager>, parent: &str, vm: &str, by: &str, at_ms: u64) -> bool {
    use super::evacuate::Started;
    use crate::hypervisor::HypervisorError;
    let started = match m.start_migration(vm, None, None, by).await {
        Ok(s) => match s.operation {
            Some((child, new)) => {
                if new {
                    let (m2, c, p) = (m.clone(), child.clone(), parent.to_string());
                    let _ = tokio::task::spawn_blocking(move || {
                        crate::store::audit_system(
                            &m2.database(),
                            "evacuate",
                            c.spec.work.start_action(),
                            c.meta.scope.project.as_deref(),
                            &c.spec.target,
                            serde_json::json!({
                                "operation": c.meta.id,
                                "parent": p,
                                "started_by": c.meta.created_by,
                                "step": "start",
                            }),
                        )
                    })
                    .await;
                }
                Started::Child(child.meta.id)
            }
            None => Started::Untracked,
        },
        Err(VmManagerError::HypervisorError(HypervisorError::InvalidConfig(why))) => {
            Started::Left(why)
        }
        Err(VmManagerError::VmNotFound(_)) => Started::Gone,
        Err(e) => {
            tracing::warn!(operation = %parent, vm = %vm, "starting a migration: {e}");
            return false;
        }
    };
    let (ops, p, v) = (m.operations().clone(), parent.to_string(), vm.to_string());
    match tokio::task::spawn_blocking(move || {
        super::evacuate::record_start(&ops, &p, &v, at_ms, &started)
    })
    .await
    {
        Ok(Ok(_)) => true,
        Ok(Err(e)) => {
            if !super::not_leader(&e) {
                tracing::warn!(operation = %parent, "operation step: {e}");
            }
            false
        }
        Err(_) => false,
    }
}

/// An evacuation's cancel (D34): each running child's cancel, through its
/// own operation, as `by`; then recorded in the parent's cursor, and the
/// step audited.
async fn cancel_children(m: &Arc<VmManager>, parent: &str, children: &[String], by: &str) -> bool {
    let (ops, cs, b) = (m.operations().clone(), children.to_vec(), by.to_string());
    let p = parent.to_string();
    let r = tokio::task::spawn_blocking(move || -> Result<Option<Op>, super::Error> {
        let now = glidex_ops::now_ms();
        for c in &cs {
            // One that has ended is answered as it is.
            ops.cancel(c, &b, now)?;
        }
        super::evacuate::record_cancels(&ops, &p, &cs)
    })
    .await;
    match r {
        Ok(Ok(Some(op))) => {
            let (m2, d) = (
                m.clone(),
                serde_json::json!({ "cancelled_by": by, "children": children }),
            );
            let _ = tokio::task::spawn_blocking(move || audit(&m2, &op, "cancel", d)).await;
            true
        }
        Ok(Ok(None)) => true,
        Ok(Err(e)) => {
            if !super::not_leader(&e) {
                tracing::warn!(operation = %parent, "cancelling its children: {e}");
            }
            false
        }
        Err(_) => false,
    }
}

/// A detach's cancel (D36): aborts plan `plan` while it is frozen. Past the
/// commit (refused), already aborted (by the deadline, or the old route
/// first), or gone, there is nothing to ask: the step sees which.
pub fn abort_departure(
    db: &crate::store::Db,
    plan: &str,
) -> Result<(), crate::cluster::departure::DepartureError> {
    use crate::cluster::departure::{DepartureError, abort_plan};
    match abort_plan(db, plan) {
        Ok(()) | Err(DepartureError::Conflict(_) | DepartureError::NotFound(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// The runner: while this member leads, follows every running operation
/// (resuming those a former leader ran) and prunes finished ones. Runs
/// for as long as the task lives; aborting it aborts the tasks it started.
pub async fn run(m: Arc<VmManager>) {
    let following: Following = Arc::default();
    let mut tasks = tokio::task::JoinSet::new();
    let mut last_prune: Option<tokio::time::Instant> = None;
    let ops = m.operations().clone();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(SCAN) => {}
            _ = ops.woken() => {}
        }
        while tasks.try_join_next().is_some() {}
        if !may_run(&m) {
            continue;
        }
        let o = ops.clone();
        let Ok(Ok(running)) = tokio::task::spawn_blocking(move || o.running()).await else {
            continue;
        };
        for op in running {
            let id = op.meta.id;
            if !following
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone())
            {
                continue;
            }
            let f = Followed(following.clone(), id.clone());
            tasks.spawn(follow(m.clone(), id, f));
        }
        if last_prune.is_none_or(|t| t.elapsed() >= PRUNE) {
            last_prune = Some(tokio::time::Instant::now());
            let o = ops.clone();
            match tokio::task::spawn_blocking(move || o.prune(glidex_ops::now_ms())).await {
                Ok(Ok(n)) if n > 0 => tracing::info!("pruned {n} finished operations"),
                Ok(Err(e)) if !super::not_leader(&e) => {
                    tracing::warn!("pruning operations: {e}")
                }
                _ => {}
            }
        }
    }
}
