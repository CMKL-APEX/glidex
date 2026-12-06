//! The `evacuate` kind (spec/34-operations.md D33–D35): an operation that
//! moves a node's running VMs off it, one `migrate` operation per VM, its
//! children (D35).
//!
//! The start (`POST /nodes/{id}/evacuate`, O15) marks the node `Draining`
//! and writes the operation in one write, with its plan in the cursor: the
//! node's running VMs, each `waiting`, or `left` when the person who
//! started it may not migrate it (`migrateVm`). The step reads the plan and
//! what it follows, read after the record ([`Evacuation`]): the VMs as the
//! store has them, the children's operations, and for a VM whose start was
//! marked, a `migrate` operation started since. It settles each VM from
//! that, then:
//!
//! - marks the next VMs `starting`, up to `parallel` at once (O17), in a
//!   write of its own, then asks the runner to start each
//!   ([`Act::StartMigration`]), which records the child, or why there is
//!   none, in the cursor ([`record_start`]). A start whose record was lost
//!   to a change of leader finds its child by the VM (`adoptable`), so no VM
//!   is started twice;
//! - follows each child to its end: `done` moved it; `failed` left it, with
//!   the child's reason; `cancelled` left it too (a person may cancel one
//!   child alone, and the evacuation carries on, D35);
//! - after a cancel, asks the runner to cancel each running child through
//!   its own operation ([`Act::CancelChildren`], D34), and ends `cancelled`
//!   once they have ended; VMs not reached are left as they are;
//! - ends `done` when every VM it set out to move has moved (or stopped, or
//!   gone, meanwhile), else `failed`, listing each VM left and why (O16).
//!   Stopped VMs still placed on the node are listed, not moved (O18).
//!
//! The node stays `Draining` at the end (D33).

use super::runner::{Act, Step};
use super::{Op, Operations, State, Work};
use crate::models::{PowerState, Vm};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// How long the step waits when nothing changed: a write (a child's step,
/// a VM's) wakes the runner sooner.
pub const LOOK_AGAIN_MS: u64 = 30_000;

/// How many migrations an evacuation runs at once by default (O17).
pub const DEFAULT_PARALLEL: u32 = 1;

/// Where a VM of the plan is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// Not reached yet.
    Waiting,
    /// Its start is marked (`at_ms`), and asked of the runner.
    Starting,
    /// Its migration runs: `child`, or untracked (a migration without an
    /// operation, D23), followed by the VM's record.
    Migrating,
    /// It moved.
    Moved,
    /// It stays on the node: refused by the check, its migration failed, or
    /// not the starter's to migrate; `reason` says which.
    Left,
    /// Its migration was cancelled: by the evacuation's cancel, or alone.
    Cancelled,
    /// It stopped before its turn: listed with the stopped VMs (O18).
    Stopped,
    /// It was deleted before its migration ended.
    Gone,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Waiting => "waiting",
            Outcome::Starting => "starting",
            Outcome::Migrating => "migrating",
            Outcome::Moved => "moved",
            Outcome::Left => "left",
            Outcome::Cancelled => "cancelled",
            Outcome::Stopped => "stopped",
            Outcome::Gone => "gone",
        }
    }

    /// Being moved now.
    pub fn active(self) -> bool {
        matches!(self, Outcome::Starting | Outcome::Migrating)
    }

    /// Dealt with: what `done` counts (D33).
    pub fn settled(self) -> bool {
        !matches!(
            self,
            Outcome::Waiting | Outcome::Starting | Outcome::Migrating
        )
    }

    /// Left on the node, running: what makes the end `failed` (O16).
    pub fn left(self) -> bool {
        matches!(self, Outcome::Left | Outcome::Cancelled)
    }
}

/// One VM of the plan, with its child (D35).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub vm: String,
    pub name: String,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// When its start was marked (Unix ms): a child started since is its.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub at_ms: u64,
    /// Its child's cancel was asked (D34).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancel_asked: bool,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Entry {
    pub fn waiting(vm: &Vm) -> Entry {
        Entry {
            vm: vm.id.clone(),
            name: vm.name.clone(),
            outcome: Outcome::Waiting,
            child: None,
            reason: String::new(),
            at_ms: 0,
            cancel_asked: false,
        }
    }

    pub fn left(vm: &Vm, reason: String) -> Entry {
        Entry {
            outcome: Outcome::Left,
            reason,
            ..Entry::waiting(vm)
        }
    }
}

/// The parent's cursor: its plan, kept across a change of leader (D35).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// Migrations at once (O17), from the starting leader's configuration.
    #[serde(default)]
    pub parallel: u32,
    #[serde(default)]
    pub vms: Vec<Entry>,
}

impl Cursor {
    pub fn read(bytes: &[u8]) -> Cursor {
        serde_json::from_slice(bytes).unwrap_or_default()
    }

    pub fn bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    fn parallel(&self) -> usize {
        self.parallel.max(1) as usize
    }
}

/// A VM as the step sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct VmNow {
    pub name: String,
    /// Placed on the node being evacuated.
    pub on_node: bool,
    /// Asked to run (`spec.power` running).
    pub running: bool,
    /// Its migration is in progress.
    pub migrating: bool,
}

/// A child's operation as the step sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChildNow {
    pub state: State,
    pub message: String,
}

/// What an `evacuate` step reads besides its record, read after it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Evacuation {
    /// The node's name, when known.
    pub node: Option<String>,
    /// The VMs placed on the node, and those of the plan wherever they are;
    /// a VM deleted (or being deleted) is absent.
    pub vms: BTreeMap<String, VmNow>,
    /// The children's operations, by id; one that is gone is absent.
    pub children: BTreeMap<String, ChildNow>,
    /// For a VM whose start was marked, a `migrate` operation on it started
    /// since: its child, whose record was lost (a change of leader).
    pub adoptable: BTreeMap<String, String>,
}

/// The phase an ended `evacuate` operation shows.
pub fn end_phase(state: State) -> &'static str {
    match state {
        State::Done => "evacuated",
        State::Cancelled => "cancelled",
        _ => "left",
    }
}

fn vms(n: usize) -> String {
    if n == 1 {
        "1 VM".into()
    } else {
        format!("{n} VMs")
    }
}

/// Settles each VM from what the step sees (pure).
fn settle(c: &mut Cursor, seen: &Evacuation, cancelling: bool) {
    for e in &mut c.vms {
        let vm = seen.vms.get(&e.vm);
        match e.outcome {
            Outcome::Waiting => match vm {
                None => e.outcome = Outcome::Gone,
                Some(v) if !v.running => e.outcome = Outcome::Stopped,
                Some(v) if !v.on_node && !v.migrating => {
                    e.outcome = Outcome::Moved;
                    e.reason = "it moved off meanwhile".into();
                }
                Some(_) => {}
            },
            Outcome::Starting => {
                if let Some(op) = seen.adoptable.get(&e.vm) {
                    e.outcome = Outcome::Migrating;
                    e.child = Some(op.clone());
                } else if cancelling {
                    // Not started: not reached (D34).
                    e.outcome = Outcome::Waiting;
                    e.at_ms = 0;
                }
            }
            Outcome::Migrating => match e.child.as_ref().map(|c| seen.children.get(c)) {
                Some(Some(ch)) => match ch.state {
                    State::Running => {}
                    State::Done => e.outcome = Outcome::Moved,
                    State::Failed => {
                        e.outcome = Outcome::Left;
                        e.reason = format!("its migration failed: {}", ch.message);
                    }
                    State::Cancelled => {
                        e.outcome = Outcome::Cancelled;
                        e.reason = "its migration was cancelled".into();
                    }
                },
                // Its operation is gone, or it has none: the VM says.
                _ => match vm {
                    None => e.outcome = Outcome::Gone,
                    Some(v) if v.migrating => {}
                    Some(v) if !v.on_node => e.outcome = Outcome::Moved,
                    Some(_) => {
                        e.outcome = Outcome::Left;
                        e.reason = "its migration ended and it stays".into();
                    }
                },
            },
            _ => {}
        }
    }
}

/// A progress step for cursor `c`, or a wait when the record says it
/// already.
fn progress(op: &Op, c: &Cursor, phase: &str, message: String, now: u64) -> Step {
    let done = c.vms.iter().filter(|e| e.outcome.settled()).count() as u64;
    let total = c.vms.len() as u64;
    let cursor = c.bytes();
    let s = &op.status;
    if s.phase == phase
        && s.done == done
        && s.total == total
        && s.message == message
        && s.cursor == cursor
    {
        return Step::Wait(now.saturating_add(LOOK_AGAIN_MS));
    }
    Step::Progress {
        phase: phase.into(),
        done,
        total,
        message,
        cursor,
    }
}

/// Whether the record's counts are cursor `c`'s: the end keeps them.
fn counted(op: &Op, c: &Cursor) -> bool {
    op.status.done == c.vms.iter().filter(|e| e.outcome.settled()).count() as u64
        && op.status.total == c.vms.len() as u64
}

/// The stopped VMs still placed on the node, by name (O18).
fn stopped_here(seen: &Evacuation) -> Vec<String> {
    let mut v: Vec<String> = seen
        .vms
        .values()
        .filter(|v| v.on_node && !v.running)
        .map(|v| v.name.clone())
        .collect();
    v.sort();
    v
}

/// The running VMs placed on the node that the plan doesn't name: started
/// there during the evacuation (the node is unschedulable, but a VM pinned
/// to it can start there).
fn started_here(c: &Cursor, seen: &Evacuation) -> Vec<String> {
    let planned: BTreeSet<&str> = c.vms.iter().map(|e| e.vm.as_str()).collect();
    let mut v: Vec<String> = seen
        .vms
        .iter()
        .filter(|(id, v)| v.on_node && v.running && !planned.contains(id.as_str()))
        .map(|(_, v)| v.name.clone())
        .collect();
    v.sort();
    v
}

fn stopped_clause(seen: &Evacuation) -> String {
    let s = stopped_here(seen);
    if s.is_empty() {
        String::new()
    } else {
        format!(
            "; stopped, still placed here: {} (`gxctl place` moves one)",
            s.join(", ")
        )
    }
}

/// One step of an `evacuate` operation, from its plan (the cursor) and
/// what it follows, read after it.
pub fn step(op: &Op, seen: &Evacuation, now: u64) -> Step {
    let Work::Evacuate { node } = &op.spec.work else {
        return Step::Fail("not an evacuation".into());
    };
    let name = seen.node.as_deref().unwrap_or(node);
    let before = Cursor::read(&op.status.cursor);
    let mut c = before.clone();
    let cancel = op.spec.cancel.as_ref();
    settle(&mut c, seen, cancel.is_some());

    if let Some(cancel) = cancel {
        let to_cancel: Vec<String> = c
            .vms
            .iter()
            .filter(|e| e.outcome == Outcome::Migrating && !e.cancel_asked)
            .filter_map(|e| e.child.clone())
            .collect();
        let running: Vec<&str> = c
            .vms
            .iter()
            .filter(|e| e.outcome.active())
            .map(|e| e.name.as_str())
            .collect();
        let m = if running.is_empty() {
            "cancelling".to_string()
        } else {
            format!(
                "cancelling: waiting for the migration of {} to end",
                running.join(", ")
            )
        };
        // What settled is recorded first; then the cancels are asked.
        if c != before {
            return progress(op, &c, "cancelling", m, now);
        }
        if !to_cancel.is_empty() {
            return Step::Act(Act::CancelChildren {
                parent: op.meta.id.clone(),
                children: to_cancel,
                by: cancel.by.clone(),
            });
        }
        if !running.is_empty() || !counted(op, &c) {
            return progress(op, &c, "cancelling", m, now);
        }
        let moved = c.vms.iter().filter(|e| e.outcome == Outcome::Moved).count();
        let left = c.vms.iter().filter(|e| e.outcome.left()).count();
        let waiting = c
            .vms
            .iter()
            .filter(|e| e.outcome == Outcome::Waiting)
            .count();
        return Step::Cancelled(format!(
            "cancelled; {} moved off {name}, {} left there, {} not reached",
            vms(moved),
            vms(left),
            vms(waiting)
        ));
    }

    // A start marked and recorded: ask it of the runner.
    if c == before
        && let Some(e) = c.vms.iter().find(|e| e.outcome == Outcome::Starting)
    {
        return Step::Act(Act::StartMigration {
            parent: op.meta.id.clone(),
            vm: e.vm.clone(),
            by: op.meta.created_by.clone(),
            at_ms: e.at_ms,
        });
    }
    // The next ones, up to `parallel` at once (O17).
    let mut active = c.vms.iter().filter(|e| e.outcome.active()).count();
    let parallel = c.parallel();
    for e in &mut c.vms {
        if active >= parallel {
            break;
        }
        if e.outcome == Outcome::Waiting {
            e.outcome = Outcome::Starting;
            e.at_ms = now.max(1);
            active += 1;
        }
    }
    let moving: Vec<&str> = c
        .vms
        .iter()
        .filter(|e| e.outcome.active())
        .map(|e| e.name.as_str())
        .collect();
    if !moving.is_empty() {
        let done = c.vms.iter().filter(|e| e.outcome.settled()).count();
        let m = format!(
            "migrating {} off {name}; {done} of {} dealt with",
            moving.join(", "),
            c.vms.len()
        );
        return progress(op, &c, "migrating", m, now);
    }
    if c != before || !counted(op, &c) {
        // Settled only (here, or by a start's record): record it, with its
        // counts, before the end.
        return progress(op, &c, "migrating", format!("evacuating {name}"), now);
    }

    // Every VM dealt with: the end (O16).
    let moved = c.vms.iter().filter(|e| e.outcome == Outcome::Moved).count();
    let left: Vec<String> = c
        .vms
        .iter()
        .filter(|e| e.outcome.left())
        .map(|e| format!("{} ({})", e.name, e.reason))
        .collect();
    let extra = started_here(&c, seen);
    let stopped = stopped_clause(seen);
    if left.is_empty() && extra.is_empty() {
        if c.vms.is_empty() {
            return Step::Done(format!("{name} had no running VMs{stopped}"));
        }
        let gone = c.vms.iter().filter(|e| e.outcome == Outcome::Gone).count();
        let mut m = format!("{name} has no running VMs left: {} moved", vms(moved));
        if gone > 0 {
            m.push_str(&format!(", {} deleted meanwhile", vms(gone)));
        }
        m.push_str(&stopped);
        return Step::Done(m);
    }
    let mut parts = Vec::new();
    if !left.is_empty() {
        parts.push(left.join("; "));
    }
    if !extra.is_empty() {
        parts.push(format!(
            "started here during the evacuation: {}",
            extra.join(", ")
        ));
    }
    Step::Fail(format!(
        "{} still running on {name}: {}; {} moved{stopped}",
        vms(left.len() + extra.len()),
        parts.join("; "),
        vms(moved)
    ))
}

/// What the runner's start of a child gave (D35).
#[derive(Debug, Clone, PartialEq)]
pub enum Started {
    /// Its `migrate` operation: new, or the running one answered (D6).
    Child(String),
    /// A migration without an operation (D23): followed by the VM.
    Untracked,
    /// Refused, with why.
    Left(String),
    /// The VM is gone.
    Gone,
}

/// Records in parent `parent`'s cursor what starting `vm`'s migration (its
/// start marked at `at_ms`) gave, if that start is still the one marked.
/// Whether it was recorded.
pub fn record_start(
    ops: &Operations,
    parent: &str,
    vm: &str,
    at_ms: u64,
    started: &Started,
) -> Result<bool, super::Error> {
    let mut recorded = false;
    ops.update(parent, |o| {
        if !o.running() {
            return;
        }
        let mut c = Cursor::read(&o.status.cursor);
        let Some(e) = c
            .vms
            .iter_mut()
            .find(|e| e.vm == vm && e.outcome == Outcome::Starting && e.at_ms == at_ms)
        else {
            return;
        };
        match started {
            Started::Child(id) => {
                e.outcome = Outcome::Migrating;
                e.child = Some(id.clone());
            }
            Started::Untracked => e.outcome = Outcome::Migrating,
            Started::Left(why) => {
                e.outcome = Outcome::Left;
                e.reason = why.clone();
            }
            Started::Gone => e.outcome = Outcome::Gone,
        }
        o.status.cursor = c.bytes();
        recorded = true;
    })?;
    Ok(recorded)
}

/// Records in parent `parent`'s cursor that `children`'s cancels were asked
/// (D34), so they aren't asked again.
pub fn record_cancels(
    ops: &Operations,
    parent: &str,
    children: &[String],
) -> Result<Option<Op>, super::Error> {
    let mut changed = false;
    let o = ops.update(parent, |o| {
        if !o.running() {
            return;
        }
        let mut c = Cursor::read(&o.status.cursor);
        for e in &mut c.vms {
            if e.child.as_ref().is_some_and(|ch| children.contains(ch)) && !e.cancel_asked {
                e.cancel_asked = true;
                changed = true;
            }
        }
        o.status.cursor = c.bytes();
    })?;
    Ok(o.filter(|_| changed))
}

/// Whether `vm` is placed on `node`.
pub fn placed_on(vm: &Vm, node: &str) -> bool {
    vm.status.placement.as_ref().is_some_and(|p| p.node == node)
}

/// Whether `vm` is asked to run.
fn running(vm: &Vm) -> bool {
    vm.spec.power == PowerState::Running
}

/// The running VMs placed on `node`, by name: an evacuation's plan (D33).
pub fn running_on(vms: &[Vm], node: &str) -> Vec<Vm> {
    let mut v: Vec<Vm> = vms
        .iter()
        .filter(|v| v.deletion_requested_at.is_none() && placed_on(v, node) && running(v))
        .cloned()
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

impl Operations {
    /// What an `evacuate` step of `op`, on node `node`, follows, read after
    /// its record (D33, D35).
    pub fn evacuation(&self, op: &Op, node: &str) -> Result<Evacuation, super::Error> {
        let c = Cursor::read(&op.status.cursor);
        let planned: BTreeSet<&str> = c.vms.iter().map(|e| e.vm.as_str()).collect();
        let mut out = Evacuation {
            node: self.node_name(node),
            ..Default::default()
        };
        for vm in crate::store::stored_vms(&self.db)? {
            if vm.deletion_requested_at.is_some() {
                continue;
            }
            let on_node = placed_on(&vm, node);
            if !on_node && !planned.contains(vm.id.as_str()) {
                continue;
            }
            out.vms.insert(
                vm.id.clone(),
                VmNow {
                    name: vm.name.clone(),
                    on_node,
                    running: running(&vm),
                    migrating: vm.status.migrating().is_some(),
                },
            );
        }
        let starting: BTreeMap<&str, u64> = c
            .vms
            .iter()
            .filter(|e| e.outcome == Outcome::Starting)
            .map(|e| (e.vm.as_str(), e.at_ms))
            .collect();
        let wanted: BTreeSet<&str> = c.vms.iter().filter_map(|e| e.child.as_deref()).collect();
        if starting.is_empty() {
            for id in wanted {
                if let Some(o) = self.get(id)? {
                    out.children.insert(
                        id.to_string(),
                        ChildNow {
                            state: o.status.state,
                            message: o.status.message,
                        },
                    );
                }
            }
            return Ok(out);
        }
        // One read of every operation, for the children and the starts.
        let all = self.list()?;
        for o in &all {
            if wanted.contains(o.meta.id.as_str()) {
                out.children.insert(
                    o.meta.id.clone(),
                    ChildNow {
                        state: o.status.state,
                        message: o.status.message.clone(),
                    },
                );
            }
            if let Work::Migrate { vm, .. } = &o.spec.work
                && let Some(at) = starting.get(vm.as_str())
                && o.meta.created_ms >= *at
            {
                // The newest (the list is newest first).
                out.adoptable
                    .entry(vm.clone())
                    .or_insert_with(|| o.meta.id.clone());
            }
        }
        Ok(out)
    }
}

/// What the start of an evacuation wrote, or the running one it answered
/// (D6).
#[derive(Debug, Clone)]
pub struct EvacuationStart {
    pub node: crate::node::Node,
    pub operation: Op,
    pub new: bool,
}

impl crate::state::VmManager {
    /// The running VMs placed on node `node` now, by name: what an
    /// evacuation's start plans (D33).
    pub fn evacuation_plan(&self, node: &str) -> Vec<Vm> {
        let vms = crate::store::stored_vms(&self.database()).unwrap_or_default();
        running_on(&vms, node)
    }

    /// `POST /nodes/{id}/evacuate` (O15), on the leader: marks node `node`
    /// (an id) `Draining`, unless it is already, and writes the `evacuate`
    /// operation, with `plan` and `parallel` in its cursor, as `actor`, in
    /// one write (D33). A start while one runs on the node answers it (D6).
    /// The caller has checked OP4's feature level and Cedar.
    pub fn begin_evacuation(
        &self,
        node: &str,
        plan: Vec<Entry>,
        parallel: u32,
        actor: &str,
    ) -> Result<EvacuationStart, crate::cluster::membership::MemberError> {
        use crate::cluster::membership::MemberError;
        use crate::node::{Node, NodePhase};
        use crate::store::{Origin, TableId};
        use redb::ReadableTable;
        let db = self.database();
        if !db.can_write() {
            return Err(MemberError::NotLeader);
        }
        let target = super::node_target(node);
        let cursor = Cursor {
            parallel: parallel.max(1),
            vms: plan,
        };
        let mut op = super::new_op(
            Work::Evacuate {
                node: node.to_string(),
            },
            target.clone(),
            actor.to_string(),
            super::Scope::default(),
            None,
            glidex_ops::now_ms(),
        );
        op.status.cursor = cursor.bytes();
        op.status.total = cursor.vms.len() as u64;
        op.status.done = cursor.vms.iter().filter(|e| e.outcome.settled()).count() as u64;
        enum Out {
            New(Box<Node>),
            Running(Box<Node>, Box<Op>),
            Phase(NodePhase),
            Missing,
        }
        let io = |e: serde_json::Error| {
            crate::store::StoreError::Io(std::io::Error::other(e.to_string()))
        };
        let out = db
            .write(Origin::Api, |tx| -> Result<Out, crate::store::StoreError> {
                let mut nodes = tx.open_table(TableId::Nodes.definition())?;
                let Some(mut n) = nodes
                    .get(node)?
                    .and_then(|v| serde_json::from_slice::<Node>(v.value()).ok())
                else {
                    return Ok(Out::Missing);
                };
                let mut table = tx.open_table(TableId::Operations.definition())?;
                for r in table.iter()? {
                    let (_, v) = r?;
                    if let Ok(o) = serde_json::from_slice::<Op>(v.value())
                        && o.running()
                        && matches!(&o.spec.work, Work::Evacuate { node: x } if x == node)
                    {
                        return Ok(Out::Running(Box::new(n), Box::new(o)));
                    }
                }
                match n.status.phase {
                    NodePhase::Active => {
                        n.status.phase = NodePhase::Draining;
                        n.spec.unschedulable = true;
                        // The evacuation's drain: no report undoes it (§5.9).
                        n.status.awaiting_confirmation = false;
                        n.meta.generation += 1;
                        n.meta.resource_version += 1;
                        nodes.insert(node, serde_json::to_vec(&n).map_err(io)?.as_slice())?;
                    }
                    // Drained by its import only: it stays drained now (§5.9).
                    NodePhase::Draining if n.status.awaiting_confirmation => {
                        n.status.awaiting_confirmation = false;
                        n.meta.resource_version += 1;
                        nodes.insert(node, serde_json::to_vec(&n).map_err(io)?.as_slice())?;
                    }
                    NodePhase::Draining => {}
                    p => return Ok(Out::Phase(p)),
                }
                table.insert(op.meta.id.as_str(), super::row(&op).map_err(io)?.as_slice())?;
                Ok(Out::New(Box::new(n)))
            })
            .map_err(|e| match e {
                crate::store::StoreError::NotLeader { .. } => MemberError::NotLeader,
                e => MemberError::Failed(e.to_string()),
            })?;
        match out {
            Out::New(n) => {
                self.operations().wake();
                Ok(EvacuationStart {
                    node: *n,
                    operation: op,
                    new: true,
                })
            }
            Out::Running(n, o) => Ok(EvacuationStart {
                node: *n,
                operation: *o,
                new: false,
            }),
            Out::Phase(p) => Err(MemberError::Conflict(format!("the node is {p:?}"))),
            Out::Missing => Err(MemberError::NotFound(node.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::Scope;

    const T0: u64 = 1_800_000_000_000;

    fn entry(vm: &str, outcome: Outcome) -> Entry {
        Entry {
            vm: vm.into(),
            name: format!("{vm}-name"),
            outcome,
            child: None,
            reason: String::new(),
            at_ms: 0,
            cancel_asked: false,
        }
    }

    fn op(c: &Cursor) -> Op {
        let mut o = Op::new(
            "ev1".into(),
            Work::Evacuate { node: "n1".into() },
            "node:n1".into(),
            "api:u1".into(),
            Scope::default(),
            T0,
        );
        o.status.cursor = c.bytes();
        o
    }

    fn here(name: &str, running: bool) -> VmNow {
        VmNow {
            name: name.into(),
            on_node: true,
            running,
            migrating: false,
        }
    }

    fn seen(vms: &[(&str, VmNow)]) -> Evacuation {
        Evacuation {
            node: Some("node-a".into()),
            vms: vms
                .iter()
                .map(|(id, v)| (id.to_string(), v.clone()))
                .collect(),
            ..Default::default()
        }
    }

    /// Applies a progress step's cursor to `o`, as the runner records it.
    fn apply(o: &mut Op, s: &Step) -> Cursor {
        match s {
            Step::Progress {
                phase,
                done,
                total,
                message,
                cursor,
            } => {
                o.status.phase = phase.clone();
                o.status.done = *done;
                o.status.total = *total;
                o.status.message = message.clone();
                o.status.cursor = cursor.clone();
                Cursor::read(cursor)
            }
            other => panic!("not a progress step: {other:?}"),
        }
    }

    /// One at a time: the first VM is marked, then started, its child
    /// followed to done, then the next; the end is `done` with the counts.
    #[test]
    fn every_vm_moves_one_at_a_time_and_it_ends_done() {
        let c = Cursor {
            parallel: 1,
            vms: vec![entry("a", Outcome::Waiting), entry("b", Outcome::Waiting)],
        };
        let mut o = op(&c);
        let mut s = seen(&[("a", here("a-name", true)), ("b", here("b-name", true))]);
        let st = step(&o, &s, T0);
        let c = apply(&mut o, &st);
        assert_eq!(c.vms[0].outcome, Outcome::Starting);
        assert_eq!(c.vms[1].outcome, Outcome::Waiting, "one at a time");
        assert_eq!(
            o.status.message,
            "migrating a-name off node-a; 0 of 2 dealt with"
        );
        assert_eq!(
            step(&o, &s, T0 + 1),
            Step::Act(Act::StartMigration {
                parent: "ev1".into(),
                vm: "a".into(),
                by: "api:u1".into(),
                at_ms: T0,
            })
        );
        // The runner recorded its child.
        let mut c = Cursor::read(&o.status.cursor);
        c.vms[0].outcome = Outcome::Migrating;
        c.vms[0].child = Some("m1".into());
        o.status.cursor = c.bytes();
        s.children.insert(
            "m1".into(),
            ChildNow {
                state: State::Running,
                message: String::new(),
            },
        );
        assert!(matches!(step(&o, &s, T0 + 2), Step::Wait(_)));
        // Its child is done: the next one is marked.
        s.children.get_mut("m1").unwrap().state = State::Done;
        s.vms.get_mut("a").unwrap().on_node = false;
        let st = step(&o, &s, T0 + 3);
        let c = apply(&mut o, &st);
        assert_eq!(c.vms[0].outcome, Outcome::Moved);
        assert_eq!(c.vms[1].outcome, Outcome::Starting);
        assert_eq!((o.status.done, o.status.total), (1, 2));
        let mut c = Cursor::read(&o.status.cursor);
        c.vms[1].outcome = Outcome::Moved;
        o.status.cursor = c.bytes();
        s.vms.get_mut("b").unwrap().on_node = false;
        // Its counts recorded first (a start's record doesn't count), then
        // the end.
        let st = step(&o, &s, T0 + 4);
        apply(&mut o, &st);
        assert_eq!((o.status.done, o.status.total), (2, 2));
        assert_eq!(
            step(&o, &s, T0 + 5),
            Step::Done("node-a has no running VMs left: 2 VMs moved".into())
        );
    }

    /// `parallel` 2: two at once.
    #[test]
    fn parallel_starts_that_many_at_once() {
        let c = Cursor {
            parallel: 2,
            vms: vec![
                entry("a", Outcome::Waiting),
                entry("b", Outcome::Waiting),
                entry("c", Outcome::Waiting),
            ],
        };
        let mut o = op(&c);
        let s = seen(&[
            ("a", here("a", true)),
            ("b", here("b", true)),
            ("c", here("c", true)),
        ]);
        let st = step(&o, &s, T0);
        let c = apply(&mut o, &st);
        let starting = c
            .vms
            .iter()
            .filter(|e| e.outcome == Outcome::Starting)
            .count();
        assert_eq!(starting, 2);
    }

    /// Some left: refused by the check, failed, cancelled alone, and one
    /// not the starter's to migrate; the end is `failed`, listing each with
    /// why (O16), and the stopped VMs placed there (O18).
    #[test]
    fn vms_left_behind_fail_it_with_each_reason() {
        let mut refused = entry("a", Outcome::Left);
        refused.reason = "it can't migrate: it passes through PCI devices".into();
        let mut failed = entry("b", Outcome::Migrating);
        failed.child = Some("m2".into());
        let mut alone = entry("c", Outcome::Migrating);
        alone.child = Some("m3".into());
        let mut moved = entry("d", Outcome::Migrating);
        moved.child = Some("m4".into());
        let c = Cursor {
            parallel: 1,
            vms: vec![refused, failed, alone, moved],
        };
        let mut o = op(&c);
        let mut s = seen(&[
            ("a", here("a-name", true)),
            ("b", here("b-name", true)),
            ("c", here("c-name", true)),
            ("s", here("stopped-vm", false)),
        ]);
        for (id, state, msg) in [
            ("m2", State::Failed, "the target's receive failed"),
            ("m3", State::Cancelled, "cancelled"),
            ("m4", State::Done, "moved"),
        ] {
            s.children.insert(
                id.into(),
                ChildNow {
                    state,
                    message: msg.into(),
                },
            );
        }
        let st = step(&o, &s, T0);
        let c = apply(&mut o, &st);
        assert_eq!(c.vms[1].outcome, Outcome::Left);
        assert_eq!(c.vms[2].outcome, Outcome::Cancelled);
        assert_eq!(c.vms[3].outcome, Outcome::Moved);
        assert_eq!(o.status.done, 4);
        assert_eq!(
            step(&o, &s, T0 + 1),
            Step::Fail(
                "3 VMs still running on node-a: a-name (it can't migrate: it passes through PCI devices); b-name (its migration failed: the target's receive failed); c-name (its migration was cancelled); 1 VM moved; stopped, still placed here: stopped-vm (`gxctl place` moves one)"
                    .into()
            )
        );
    }

    /// A VM stopped, deleted or moved by someone before its turn isn't
    /// left; a VM started there meanwhile is, and fails it.
    #[test]
    fn vms_that_stop_or_go_meanwhile_are_dealt_with_and_new_ones_listed() {
        let c = Cursor {
            parallel: 1,
            vms: vec![
                entry("a", Outcome::Waiting),
                entry("b", Outcome::Waiting),
                entry("c", Outcome::Waiting),
            ],
        };
        let mut o = op(&c);
        let mut away = here("c-name", true);
        away.on_node = false;
        let mut s = seen(&[("a", here("a-name", false)), ("c", away)]);
        let st = step(&o, &s, T0);
        let c = apply(&mut o, &st);
        assert_eq!(
            c.vms.iter().map(|e| e.outcome).collect::<Vec<_>>(),
            [Outcome::Stopped, Outcome::Gone, Outcome::Moved]
        );
        assert_eq!(
            step(&o, &s, T0 + 1),
            Step::Done(
                "node-a has no running VMs left: 1 VM moved, 1 VM deleted meanwhile; stopped, still placed here: a-name (`gxctl place` moves one)"
                    .into()
            )
        );
        s.vms.insert("new".into(), here("pinned-new", true));
        assert_eq!(
            step(&o, &s, T0 + 2),
            Step::Fail(
                "1 VM still running on node-a: started here during the evacuation: pinned-new; 1 VM moved; stopped, still placed here: a-name (`gxctl place` moves one)"
                    .into()
            )
        );
        // No running VMs at all.
        let o = op(&Cursor::default());
        assert_eq!(
            step(&o, &seen(&[]), T0),
            Step::Done("node-a had no running VMs".into())
        );
    }

    /// A start recorded lost to a leader change: its child is found by the
    /// VM, not started again.
    #[test]
    fn a_start_whose_record_was_lost_adopts_its_child() {
        let mut e = entry("a", Outcome::Starting);
        e.at_ms = T0;
        let c = Cursor {
            parallel: 1,
            vms: vec![e],
        };
        let mut o = op(&c);
        let mut s = seen(&[("a", here("a-name", true))]);
        s.adoptable.insert("a".into(), "m9".into());
        s.children.insert(
            "m9".into(),
            ChildNow {
                state: State::Running,
                message: String::new(),
            },
        );
        let st = step(&o, &s, T0 + 5);
        let c = apply(&mut o, &st);
        assert_eq!(c.vms[0].outcome, Outcome::Migrating);
        assert_eq!(c.vms[0].child.as_deref(), Some("m9"));
    }

    /// A cancel: the running child's cancel is asked through its operation
    /// as the asker (D34), once; it ends `cancelled` once the child has
    /// ended (here past its switch: moved), with the counts.
    #[test]
    fn a_cancel_cancels_the_running_child_and_waits_for_it() {
        let mut a = entry("a", Outcome::Migrating);
        a.child = Some("m1".into());
        let c = Cursor {
            parallel: 1,
            vms: vec![a, entry("b", Outcome::Waiting)],
        };
        let mut o = op(&c);
        o.spec.cancel = Some(glidex_ops::Cancel {
            by: "api:u2".into(),
            at_ms: T0,
        });
        let mut s = seen(&[("a", here("a-name", true)), ("b", here("b-name", true))]);
        s.children.insert(
            "m1".into(),
            ChildNow {
                state: State::Running,
                message: String::new(),
            },
        );
        assert_eq!(
            step(&o, &s, T0 + 1),
            Step::Act(Act::CancelChildren {
                parent: "ev1".into(),
                children: vec!["m1".into()],
                by: "api:u2".into(),
            })
        );
        let mut c = Cursor::read(&o.status.cursor);
        c.vms[0].cancel_asked = true;
        o.status.cursor = c.bytes();
        let st = step(&o, &s, T0 + 2);
        assert!(matches!(&st, Step::Progress { phase, .. } if phase == "cancelling"));
        apply(&mut o, &st);
        assert!(matches!(step(&o, &s, T0 + 3), Step::Wait(_)));
        // Past its switch, the child finishes: moved.
        s.children.get_mut("m1").unwrap().state = State::Done;
        let st = step(&o, &s, T0 + 4);
        apply(&mut o, &st);
        assert_eq!(
            step(&o, &s, T0 + 5),
            Step::Cancelled(
                "cancelled; 1 VM moved off node-a, 0 VMs left there, 1 VM not reached".into()
            )
        );
        // A start marked but not made when the cancel came: not reached.
        let mut e = entry("a", Outcome::Starting);
        e.at_ms = T0;
        let mut o = op(&Cursor {
            parallel: 1,
            vms: vec![e],
        });
        o.spec.cancel = Some(glidex_ops::Cancel {
            by: "api:u2".into(),
            at_ms: T0,
        });
        let s = seen(&[("a", here("a-name", true))]);
        let st = step(&o, &s, T0 + 1);
        let c = apply(&mut o, &st);
        assert_eq!(c.vms[0].outcome, Outcome::Waiting);
        assert!(matches!(step(&o, &s, T0 + 2), Step::Cancelled(_)));
    }

    /// A migration without an operation is followed by the VM's record.
    #[test]
    fn an_untracked_migration_is_followed_by_the_vm() {
        let c = Cursor {
            parallel: 1,
            vms: vec![entry("a", Outcome::Migrating)],
        };
        let mut o = op(&c);
        let mut v = here("a-name", true);
        v.migrating = true;
        let mut s = seen(&[("a", v)]);
        assert!(matches!(step(&o, &s, T0), Step::Progress { .. }));
        let st = step(&o, &s, T0);
        apply(&mut o, &st);
        let v = s.vms.get_mut("a").unwrap();
        v.migrating = false;
        v.on_node = false;
        let st = step(&o, &s, T0 + 1);
        let c = apply(&mut o, &st);
        assert_eq!(c.vms[0].outcome, Outcome::Moved);
        assert_eq!(end_phase(State::Done), "evacuated");
        assert_eq!(end_phase(State::Failed), "left");
        assert_eq!(end_phase(State::Cancelled), "cancelled");
    }
}
