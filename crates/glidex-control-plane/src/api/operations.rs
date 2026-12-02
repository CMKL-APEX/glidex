//! `/operations`: REST twins of `glidex.operation.v1.OperationService` (the
//! logic is in `service::operation`, spec/34-operations.md D8), and
//! `/system/operations` (D13).

use super::{ApiErr, Caller, Proto, err};
use crate::authz::{Ent, EntitySet};
use crate::service::operation as svc;
use axum::{
    Json,
    extract::{Path, Query},
    http::StatusCode,
    response::IntoResponse,
};
use glidex_api::proto::glidex::operation::v1 as pb;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    kind: Option<String>,
    target: Option<String>,
    /// `running`, `done`, `failed` or `cancelled`.
    state: Option<String>,
    project: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WaitQuery {
    /// Hold the answer until the operation ends, at most this many
    /// seconds (capped at 300).
    wait: Option<u64>,
}

/// `running` (or `OPERATION_STATE_RUNNING`) as the state.
fn state_word(s: &str) -> Result<pb::OperationState, ApiErr> {
    use pb::OperationState as S;
    let w = s.trim().to_ascii_lowercase();
    let w = w.strip_prefix("operation_state_").unwrap_or(&w);
    Ok(match w {
        "running" => S::OPERATION_STATE_RUNNING,
        "done" => S::OPERATION_STATE_DONE,
        "failed" => S::OPERATION_STATE_FAILED,
        "cancelled" | "canceled" => S::OPERATION_STATE_CANCELLED,
        _ => {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "invalid",
                "state is running, done, failed or cancelled",
            ));
        }
    })
}

pub async fn list(c: Caller, Query(q): Query<ListQuery>) -> Result<impl IntoResponse, ApiErr> {
    let state = match q.state.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => state_word(s)?,
        None => pb::OperationState::OPERATION_STATE_UNSPECIFIED,
    };
    let req = pb::ListOperationsRequest {
        kind: q.kind.filter(|k| !k.is_empty()),
        target: q.target.filter(|t| !t.is_empty()),
        state: state.into(),
        project: q.project.filter(|p| !p.is_empty()),
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::list_operations(&c, req)?))
}

pub async fn get_one(
    c: Caller,
    Path(id): Path<String>,
    Query(w): Query<WaitQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::GetOperationRequest {
        id,
        wait_secs: w.wait.map(|w| w.min(svc::MAX_WAIT.as_secs()) as u32),
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::get_operation(&c, req).await?))
}

pub async fn cancel(c: Caller, Path(id): Path<String>) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::CancelOperationRequest {
        id,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::cancel_operation(&c, req).await?))
}

/// `GET /system/operations` (spec/34-operations.md D13): how operations go,
/// by kind, and the running ones that need a look. `readSystemStatus`, as
/// `/system/reconcile`. REST only, as that one.
pub async fn system(c: Caller) -> Result<impl IntoResponse, ApiErr> {
    c.require(Ent::Host, EntitySet::new())?;
    Ok(Json(svc::summary(c.manager())?))
}
