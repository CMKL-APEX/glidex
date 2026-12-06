//! Long operations (spec/34-operations.md §5, D8): `OperationService` and
//! its REST twins, and the start path every kind takes.
//!
//! Each operation's RPCs are `authenticated`; what the caller may do is
//! decided per operation (D17). Seeing one takes reading its target (the
//! kind says with which action): one the caller can't see is not found,
//! and lists leave it out. Cancelling one takes the action that starts its
//! kind (a pull's, which deletes its image, `deleteImage`), and is audited
//! under that action.
//!
//! Until every server has the operations table (D15) there are none: lists
//! are empty, and a start answers `503`.

use super::{Call, ServiceError, ServiceResult};
use crate::operations::{Op, Scope, State, Work};
use axum::http::StatusCode;
use glidex_api::proto::glidex::operation::v1 as pb;
use std::time::Duration;

/// The longest `wait_secs` of `GetOperation`.
pub const MAX_WAIT: Duration = Duration::from_secs(300);
/// A watch with nothing new resends the operation this often, so a
/// proxy's idle timeout doesn't cut it.
const KEEPALIVE: Duration = Duration::from_secs(15);

fn err(status: StatusCode, code: &str, message: impl Into<String>) -> ServiceError {
    ServiceError::new(status, code, message)
}

fn store_err(e: crate::operations::Error) -> ServiceError {
    if crate::operations::not_leader(&e) {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "not_leader",
            "this server doesn't lead the cluster now; retry",
        );
    }
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "persistence_error",
        e.to_string(),
    )
}

fn not_found(id: &str) -> ServiceError {
    err(
        StatusCode::NOT_FOUND,
        "not_found",
        format!("operation {id} not found"),
    )
}

fn secs(ms: u64) -> u64 {
    ms / 1000
}

pub fn state_pb(s: State) -> pb::OperationState {
    match s {
        State::Running => pb::OperationState::OPERATION_STATE_RUNNING,
        State::Done => pb::OperationState::OPERATION_STATE_DONE,
        State::Failed => pb::OperationState::OPERATION_STATE_FAILED,
        State::Cancelled => pb::OperationState::OPERATION_STATE_CANCELLED,
    }
}

/// `None` for unspecified (any state).
pub fn state_of(s: pb::OperationState) -> Option<State> {
    match s {
        pb::OperationState::OPERATION_STATE_RUNNING => Some(State::Running),
        pb::OperationState::OPERATION_STATE_DONE => Some(State::Done),
        pb::OperationState::OPERATION_STATE_FAILED => Some(State::Failed),
        pb::OperationState::OPERATION_STATE_CANCELLED => Some(State::Cancelled),
        pb::OperationState::OPERATION_STATE_UNSPECIFIED => None,
    }
}

/// An operation as the API shows it.
pub fn op_pb(o: &Op) -> pb::Operation {
    pb::Operation {
        id: o.meta.id.clone(),
        kind: o.spec.work.kind().into(),
        target: o.spec.target.clone(),
        state: state_pb(o.status.state).into(),
        done: o.status.done,
        total: o.status.total,
        message: o.status.message.clone(),
        started_unix: secs(o.meta.created_ms),
        finished_unix: secs(o.status.finished_ms),
        created_by: o.meta.created_by.clone(),
        phase: o.status.phase.clone(),
        unit: o.spec.work.unit().into(),
        attempts: o.status.attempts,
        last_error: o.status.last_error.clone(),
        next_try_unix: secs(o.status.next_try_ms),
        deadline_unix: o.spec.deadline_ms.map_or(0, secs),
        project: o.meta.scope.project.clone(),
        tenant: o.meta.scope.tenant.clone(),
        cancel_requested_by: o.spec.cancel.as_ref().map(|c| c.by.clone()),
        cancel_requested_unix: o.spec.cancel.as_ref().map_or(0, |c| secs(c.at_ms)),
        ..Default::default()
    }
}

/// An `evacuate` operation's VMs and their children, from its cursor
/// (D35); none for other kinds.
pub fn children_pb(o: &Op) -> Vec<pb::OperationChild> {
    if !matches!(o.spec.work, Work::Evacuate { .. }) {
        return Vec::new();
    }
    crate::operations::evacuate::Cursor::read(&o.status.cursor)
        .vms
        .into_iter()
        .map(|e| pb::OperationChild {
            vm: e.vm,
            name: e.name,
            operation: e.child,
            outcome: e.outcome.as_str().into(),
            reason: e.reason,
            ..Default::default()
        })
        .collect()
}

/// Whether the caller may see `op`: read on its target (D17).
fn visible(call: &Call, op: &Op) -> bool {
    let (action, ent, es) = op.spec.work.read_on(&op.meta.scope);
    call.allowed(action, ent, es)
}

/// Operation `id`, if there are operations and the caller may see it;
/// not found otherwise.
fn find(call: &Call, id: &str) -> ServiceResult<Op> {
    if !call.manager().operations_supported() {
        return Err(not_found(id));
    }
    let op = call
        .manager()
        .operations()
        .get(id)
        .map_err(store_err)?
        .ok_or_else(|| not_found(id))?;
    let (action, ent, es) = op.spec.work.read_on(&op.meta.scope);
    call.require_readable(action, ent, es, &format!("operation {id}"))?;
    Ok(op)
}

/// `GetOperation`, `GET /operations/{id}[?wait=N]`: with `wait_secs`, the
/// operation once it has ended, or as it is when the wait runs out.
pub async fn get_operation(
    call: &Call,
    req: pb::GetOperationRequest,
) -> ServiceResult<pb::GetOperationResponse> {
    // Subscribed before the first read, so a change between the read and
    // the wait is seen, not lost (an end landing there would otherwise wait
    // out the whole `wait`).
    let mut bell = call.manager().changed.subscribe();
    let mut op = find(call, &req.id)?;
    if let Some(w) = req.wait_secs.filter(|w| *w > 0) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(w.into()).min(MAX_WAIT);
        while op.running() {
            if tokio::time::timeout_at(deadline, bell.changed())
                .await
                .is_err()
            {
                break;
            }
            op = find(call, &req.id)?;
        }
    }
    Ok(pb::GetOperationResponse {
        operation: op_pb(&op).into(),
        children: children_pb(&op),
        ..Default::default()
    })
}

/// `ListOperations`, `GET /operations`: those the caller may see, newest
/// first, filtered.
pub fn list_operations(
    call: &Call,
    req: pb::ListOperationsRequest,
) -> ServiceResult<pb::ListOperationsResponse> {
    if !call.manager().operations_supported() {
        return Ok(Default::default());
    }
    let project = match req.project.as_deref().filter(|p| !p.is_empty()) {
        // A project the caller can't see matches nothing, as an unknown one.
        Some(p) => match call.find_project(p)? {
            Some(p) => Some(p.id),
            None => return Ok(Default::default()),
        },
        None => None,
    };
    let state = req.state.as_known().and_then(state_of);
    let ops = call.manager().operations().list().map_err(store_err)?;
    let operations = ops
        .iter()
        .filter(|o| req.kind.as_deref().is_none_or(|k| o.spec.work.kind() == k))
        .filter(|o| req.target.as_deref().is_none_or(|t| o.spec.target == t))
        .filter(|o| state.is_none_or(|s| o.status.state == s))
        .filter(|o| {
            project
                .as_deref()
                .is_none_or(|p| o.meta.scope.project.as_deref() == Some(p))
        })
        .filter(|o| visible(call, o))
        .map(op_pb)
        .collect();
    Ok(pb::ListOperationsResponse {
        operations,
        ..Default::default()
    })
}

/// Opens `WatchOperation`: the operation now, then each change, until it
/// has ended (that one sent last), it is gone, or the caller may no longer
/// see it; an evacuation's with its children (D35). A refusal is the
/// call's error.
pub async fn open_watch(
    call: Call,
    id: String,
) -> ServiceResult<tokio::sync::mpsc::Receiver<pb::WatchOperationResponse>> {
    let slot = super::watch::Slot::take()?;
    // Subscribed before each read is due, as in `get_operation`: a change
    // between a read and the wait wakes it at once.
    let mut bell = call.manager().changed.subscribe();
    let first = find(&call, &id)?;
    let (tx, rx) = tokio::sync::mpsc::channel::<pb::WatchOperationResponse>(16);
    tokio::spawn(async move {
        let _slot = slot;
        let mut op = first;
        let mut sent: Option<pb::WatchOperationResponse> = None;
        loop {
            let now = pb::WatchOperationResponse {
                operation: op_pb(&op).into(),
                children: children_pb(&op),
                ..Default::default()
            };
            if sent.as_ref() != Some(&now) {
                if tx.send(now.clone()).await.is_err() {
                    return;
                }
                sent = Some(now);
            }
            if !op.running() {
                return;
            }
            tokio::select! {
                _ = bell.changed() => {}
                _ = tokio::time::sleep(KEEPALIVE) => {
                    // Nothing new: the same again, as a keep-alive.
                    sent = None;
                }
                _ = tx.closed() => return,
            }
            op = match find(&call, &id) {
                Ok(o) => o,
                Err(_) => return,
            };
        }
    });
    Ok(rx)
}

/// `CancelOperation`, `POST /operations/{id}/cancel` (D5): asks it to stop;
/// its runner ends it. Takes the action that cancels its kind (the one that
/// starts it, but `deleteImage` for a pull), and is audited under it, as the
/// caller. One that has ended is answered as it is.
///
/// A pull's cancel is today's, deleting its image (D29): the request deletes
/// it as the caller, which asks the operation's cancel first
/// ([`crate::state::VmManager::delete_image`]); a delete refused (a disk
/// waiting for the image) is the answer, and cancels nothing.
pub async fn cancel_operation(
    call: &Call,
    req: pb::CancelOperationRequest,
) -> ServiceResult<pb::CancelOperationResponse> {
    let op = find(call, &req.id)?;
    let action = op.spec.work.cancel_action();
    call.audit_as(action);
    call.set_target(op.spec.target.clone());
    if let Some(p) = &op.meta.scope.project {
        call.set_project(p);
    }
    call.detail("operation", serde_json::json!(op.meta.id));
    call.detail("operation_kind", serde_json::json!(op.spec.work.kind()));
    let (ent, es) = op.spec.work.target_entity(&op.meta.scope);
    call.require_action(action, ent, es, &[])?;
    // Going back to the old CA after nodes renewed would cut them off, and
    // steps 1 and 2 are done before the operation exists (D38).
    if let Work::RotateCa { .. } = &op.spec.work {
        let mut e = err(
            StatusCode::CONFLICT,
            "conflict",
            "a CA rotation can't be cancelled".to_string(),
        );
        e.details = serde_json::json!({ "operation": op.meta.id });
        return Err(e);
    }
    if let Work::ImportImage { image, .. } = &op.spec.work
        && op.running()
    {
        match call.manager().delete_image(image, &call.actor()).await {
            // Gone already: the cancel below ends it.
            Ok(_)
            | Err(crate::state::VmManagerError::Image(crate::images::ImageError::NotFound(_))) => {}
            Err(e) => return Err(crate::api::error_to_response(e).into()),
        }
    }
    let op = call
        .manager()
        .operations()
        .cancel(&req.id, &call.actor(), glidex_ops::now_ms())
        .map_err(store_err)?
        .ok_or_else(|| not_found(&req.id))?;
    Ok(pb::CancelOperationResponse {
        operation: op_pb(&op).into(),
        ..Default::default()
    })
}

/// Starts an operation of `work` on `target` for the caller: the start
/// path of request handlers (§4). The caller has checked the request and
/// Cedar. As [`begin`], and the start goes in the request's audit entry.
pub fn start(
    call: &Call,
    work: Work,
    target: String,
    scope: Scope,
    deadline: Option<Duration>,
) -> ServiceResult<(Op, bool)> {
    let (op, new) = begin(call.manager(), work, target, scope, deadline, call.actor())?;
    started(call, &op, new);
    Ok((op, new))
}

/// Puts the start of `op` in the request's audit entry (D18): its target,
/// project and id, and whether it was running already (`new` false, D6).
/// For a start that records the operation with its target itself (a
/// migration's, D20).
pub fn started(call: &Call, op: &Op, new: bool) {
    call.set_target(op.spec.target.clone());
    if let Some(p) = &op.meta.scope.project {
        call.set_project(p);
    }
    call.detail("operation", serde_json::json!(op.meta.id));
    call.detail("operation_kind", serde_json::json!(op.spec.work.kind()));
    if !new {
        call.detail("operation_running", serde_json::json!(true));
    }
}

/// Records a new operation of `work` on `target`, started by `created_by`,
/// with `deadline` (else its kind's), and wakes the runner. Refused with
/// `503` until every server has the operations table (D15). A running
/// operation that does the same work answers instead, with `false`: the
/// API answers it with `200`, a new one with `202` (D6). Tests start the
/// test kind with it directly.
pub fn begin(
    m: &crate::state::VmManager,
    work: Work,
    target: String,
    scope: Scope,
    deadline: Option<Duration>,
    created_by: String,
) -> ServiceResult<(Op, bool)> {
    if !m.operations_supported() {
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "operations_unavailable",
            format!(
                "every server must run a release with long operations (feature level {}) first",
                crate::operations::OPERATIONS_FEATURE_LEVEL
            ),
        ));
    }
    let op = crate::operations::new_op(
        work,
        target,
        created_by,
        scope,
        deadline,
        glidex_ops::now_ms(),
    );
    m.operations().begin(&op).map_err(store_err)
}

/// The answer of an action that conflicts with `op`, running on its target
/// (D7): `409` with `details.operation`.
pub fn conflict(op: &Op) -> ServiceError {
    let mut e = err(
        StatusCode::CONFLICT,
        "conflict",
        format!(
            "{} is busy with operation {} ({})",
            op.spec.target,
            op.meta.id,
            op.spec.work.kind()
        ),
    );
    e.details = serde_json::json!({ "operation": op.meta.id });
    e
}

/// How operations go now (D13): what `GET /system/operations` answers, and
/// what `cluster status` takes its slow operations from. Empty, and not
/// enabled, until every server has the operations table (D15). The caller
/// has checked Cedar.
pub fn summary(m: &crate::state::VmManager) -> ServiceResult<crate::operations::summary::Summary> {
    use crate::operations::summary;
    if !m.operations_supported() {
        return Ok(summary::disabled());
    }
    let ops = m.operations().list().map_err(store_err)?;
    Ok(summary::summarize(&ops, glidex_ops::now_ms()))
}

/// The slow operations of `cluster status` (D13): how many, and the first
/// [`SHOWN`](crate::operations::summary::SHOWN), as its JSON; `None` when
/// there are none (or the store can't be read: the status still answers).
pub fn slow_status(m: &crate::state::VmManager) -> Option<serde_json::Value> {
    use crate::operations::summary::SHOWN;
    let s = summary(m).ok()?;
    if s.slow.is_empty() {
        return None;
    }
    let shown: Vec<serde_json::Value> = s
        .slow
        .iter()
        .take(SHOWN)
        .map(|o| {
            serde_json::json!({
                "id": o.id,
                "kind": o.kind,
                "target": o.target,
                "reason": o.reason.as_str(),
                "attempts": o.attempts,
            })
        })
        .collect();
    Some(serde_json::json!({ "count": s.slow.len(), "operations": shown }))
}
