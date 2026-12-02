//! `glidex.operation.v1` over RPC; the logic is in `service::operation`.
//! `WatchOperation` is a server stream: opening it is checked and audited
//! like any call, and a refusal (not found, too many watchers) is the
//! call's error, before any message.

use super::{Svc, unary};
use crate::api::AppState;
use crate::service::operation as svc;
use connectrpc::{RequestContext, ServiceRequest, ServiceResult, ServiceStream};
use glidex_api::proto::glidex::operation::v1::*;

pub(super) fn register(app: &AppState, router: connectrpc::Router) -> connectrpc::Router {
    OperationServiceExt::register(Svc::new(app), router)
}

// The generated traits return `impl Encodable<_>`; the concrete message is fine.
#[allow(refining_impl_trait)]
impl OperationService for Svc {
    async fn get_operation(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, GetOperationRequest>,
    ) -> ServiceResult<GetOperationResponse> {
        let req = req.to_owned_message();
        unary(&self.app, &ctx, |c| async move {
            svc::get_operation(&c.expect("authenticated operation"), req).await
        })
        .await
    }

    async fn list_operations(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, ListOperationsRequest>,
    ) -> ServiceResult<ListOperationsResponse> {
        let req = req.to_owned_message();
        unary(&self.app, &ctx, |c| async move {
            svc::list_operations(&c.expect("authenticated operation"), req)
        })
        .await
    }

    async fn watch_operation(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, WatchOperationRequest>,
    ) -> ServiceResult<ServiceStream<WatchOperationResponse>> {
        let req = req.to_owned_message();
        unary(&self.app, &ctx, |c| async move {
            let c = c.expect("authenticated operation");
            let rx = svc::open_watch(c, req.id).await?;
            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|o| {
                    (
                        Ok(WatchOperationResponse {
                            operation: o.into(),
                            ..Default::default()
                        }),
                        rx,
                    )
                })
            });
            Ok(Box::pin(stream) as ServiceStream<WatchOperationResponse>)
        })
        .await
    }

    async fn cancel_operation(
        &self,
        ctx: RequestContext,
        req: ServiceRequest<'_, CancelOperationRequest>,
    ) -> ServiceResult<CancelOperationResponse> {
        let req = req.to_owned_message();
        unary(&self.app, &ctx, |c| async move {
            svc::cancel_operation(&c.expect("authenticated operation"), req).await
        })
        .await
    }
}
