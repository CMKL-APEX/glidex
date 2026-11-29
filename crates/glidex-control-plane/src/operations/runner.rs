//! The leader's runner of long operations (spec/34-operations.md D3, D4,
//! D5): one task per running operation, which steps it from its record.
//!
//! A step is [`advance`]: it reads the record and, in one write conditional
//! on what it read, ends it (cancelled, past its deadline, done or failed),
//! records a failed try to retry after a backoff, or records the kind's
//! progress. Each kind's step only looks at the record, so it is safe to
//! repeat, and a new leader carries on where the record says.
//!
//! [`run`] runs while this member is a server: whenever it leads (and every
//! server has the operations table, D15) it follows every running operation
//! it doesn't follow yet, so a new leader resumes them, and prunes finished
//! ones past a week. Writes are `Origin::Operations`: on a member that no
//! longer leads they fail, and its task lets the operation go.

use super::{Op, Operations, State, Work};
use crate::state::VmManager;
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
    /// This try failed and is tried again after a backoff (D4).
    Retry(String),
    /// It failed for good.
    Fail(String),
}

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
    // as failed (D4), each after the kind's compensation.
    if op.cancelling() {
        let m = format!("cancelled; {}", undo(&op));
        return finish(ops, id, State::Cancelled, m, now);
    }
    if op.past_deadline(now) {
        let mut m = format!("deadline passed; {}", undo(&op));
        if op.status.attempts > 0 {
            m.push_str(&format!(
                " ({} failed tries, the last: {})",
                op.status.attempts, op.status.last_error
            ));
        }
        return finish(ops, id, State::Failed, m, now);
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
    match step(&op, now) {
        Step::Wait(due) => Ok(Next::After(wait(&op, due, now))),
        Step::Progress {
            phase,
            done,
            total,
            message,
            cursor,
        } => {
            ops.update(id, |o| {
                if same(o) && done >= o.status.done {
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
        Step::Done(m) => finish(ops, id, State::Done, m, now),
        Step::Fail(e) => finish(ops, id, State::Failed, e, now),
    }
}

/// Ends `id` as `state`, unless it has ended already.
fn finish(
    ops: &Operations,
    id: &str,
    state: State,
    message: String,
    now: u64,
) -> Result<Next, super::Error> {
    let mut ended = false;
    let o = ops.update(id, |o| ended = o.finish(state, message, now))?;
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

/// The kind's step, from the record (D3).
#[cfg_attr(not(feature = "test-kinds"), allow(unused_variables))]
fn step(op: &Op, now: u64) -> Step {
    match op.spec.work {
        Work::None => Step::Fail("no such kind".into()),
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
