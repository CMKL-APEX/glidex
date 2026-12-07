//! `GET /metrics` (spec/37-metrics.md §4): REST only (D11), host-local and
//! served without a quorum (D8).

use super::{ApiErr, Caller};
use crate::authz::{Ent, EntitySet};
use axum::http::header;
use axum::response::IntoResponse;

pub async fn metrics(c: Caller) -> Result<impl IntoResponse, ApiErr> {
    c.require(Ent::Host, EntitySet::new())?;
    let body = crate::metrics::body(c.manager()).await;
    Ok((
        [(header::CONTENT_TYPE, crate::metrics::CONTENT_TYPE)],
        (*body).clone(),
    ))
}
