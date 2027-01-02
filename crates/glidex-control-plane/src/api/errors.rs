//! Mapping of manager errors to REST responses (spec/06-rest-api.md).

use crate::credentials::CredentialError;
use crate::hypervisor::HypervisorError;
use crate::images::ImageError;
use crate::network::NetError;
use crate::state::VmManagerError;
use crate::tenancy::TenancyError;
use axum::{Json, http::StatusCode};
use glidex_netd::proto::ErrorBody;

pub type ApiErr = (StatusCode, Json<ApiError>);

/// A REST error, sent as a `glidex.api.v1.Error`.
#[derive(Debug)]
pub struct ApiError {
    pub error: String,
    pub message: String,
    pub details: serde_json::Value,
}

impl ApiError {
    pub fn new(error: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            message: message.into(),
            details: serde_json::Value::Null,
        }
    }

    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = details;
        self
    }
}

/// The fields of `glidex.api.v1.Error`. `details` is written as the JSON it
/// is rather than through `google.protobuf.Value`, whose numbers are
/// doubles (`33554432.0`): sizes and versions stay integers.
impl serde::Serialize for ApiError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("Error", 3)?;
        st.serialize_field("error", &self.error)?;
        st.serialize_field("message", &self.message)?;
        if !self.details.is_null() {
            st.serialize_field("details", &self.details)?;
        }
        st.end()
    }
}

/// REST status for an error reported by netd (spec §11.3).
pub(crate) fn netd_error_response(body: &ErrorBody) -> (StatusCode, Json<ApiError>) {
    let (status, code) = match body.code.as_str() {
        "invalid_argument" => (StatusCode::BAD_REQUEST, "invalid_network"),
        "not_found" => (StatusCode::NOT_FOUND, "not_found"),
        "not_owned" | "conflict" => (StatusCode::CONFLICT, "conflict"),
        "host_interface_in_use" => (StatusCode::CONFLICT, "host_interface_in_use"),
        "confirmation_required" => (StatusCode::CONFLICT, "confirmation_required"),
        "migration_rolled_back" => (StatusCode::CONFLICT, "migration_rolled_back"),
        "unsupported" => (StatusCode::UNPROCESSABLE_ENTITY, "unsupported_on_host"),
        "permission_denied" => (StatusCode::SERVICE_UNAVAILABLE, "netd_permission_denied"),
        // spec/31-dpu.md §12.4.
        "dpu_unavailable" => (StatusCode::SERVICE_UNAVAILABLE, "dpu_unavailable"),
        "dpu_capacity" => (StatusCode::CONFLICT, "dpu_capacity"),
        _ => (StatusCode::BAD_GATEWAY, "netd_error"),
    };
    (
        status,
        Json(ApiError::new(code, body.message.clone()).with_details(body.details.clone())),
    )
}

fn image_error_response(e: &ImageError) -> (StatusCode, Json<ApiError>) {
    let (status, code) = match e {
        ImageError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
        ImageError::Ambiguous(_) => (StatusCode::CONFLICT, "ambiguous"),
        ImageError::AlreadyExists(_)
        | ImageError::InUse(_)
        | ImageError::Busy(_)
        | ImageError::Stopped(_)
        | ImageError::NotReady(_) => (StatusCode::CONFLICT, "conflict"),
        ImageError::InvalidImage(_) => (StatusCode::BAD_REQUEST, "invalid_image"),
        ImageError::InvalidDisk { .. } => (StatusCode::BAD_REQUEST, "invalid_disk"),
        // A host that is not set up, not a bug (like hypervisor_unavailable).
        ImageError::ToolMissing { .. } => (StatusCode::SERVICE_UNAVAILABLE, "tool_unavailable"),
        ImageError::Io(_) | ImageError::Tool { .. } | ImageError::Download(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "image_error")
        }
        ImageError::Storage(_) => (StatusCode::INTERNAL_SERVER_ERROR, "persistence_error"),
        ImageError::InsufficientStorage { .. } => {
            (StatusCode::INSUFFICIENT_STORAGE, "insufficient_storage")
        }
    };
    (
        status,
        Json(ApiError::new(code, e.to_string()).with_details(e.details())),
    )
}

/// The error envelope a failed reconcile maps to under `?wait`
/// (spec/12-reconciliation.md §12.3, D20): the one today's synchronous call
/// would have returned, chosen from the `Ready` reason, with the VM in
/// `details.vm`.
pub fn failed_reconcile_response(vm: &crate::models::Vm) -> (StatusCode, Json<ApiError>) {
    let ready = vm.condition("Ready");
    let reason = ready.map(|c| c.reason.as_str()).unwrap_or("");
    let message = ready.map(|c| c.message.clone()).unwrap_or_default();
    let (status, code) = match reason {
        "NetdUnavailable" => (StatusCode::SERVICE_UNAVAILABLE, "netd_unavailable"),
        "ToolUnavailable" => (StatusCode::SERVICE_UNAVAILABLE, "tool_unavailable"),
        "CredentialError" => (StatusCode::INTERNAL_SERVER_ERROR, "credential_error"),
        "DiskBusy" | "DiskMoving" => (StatusCode::CONFLICT, "conflict"),
        "DiskMissing" | "DiskNotReady" | "ImageNotCached" => {
            (StatusCode::INTERNAL_SERVER_ERROR, "image_error")
        }
        _ if message.contains("is not installed") => {
            (StatusCode::SERVICE_UNAVAILABLE, "hypervisor_unavailable")
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "hypervisor_error"),
    };
    // The VM in the proto shape, as the VM routes answer (spec/18-grpc.md §9.1).
    let details = serde_json::json!({
        "reason": reason,
        "vm": serde_json::to_value(crate::service::vm::vm_pb_plain(vm)).unwrap_or_default(),
    });
    (
        status,
        Json(ApiError::new(code, message).with_details(details)),
    )
}

pub fn error_to_response(error: VmManagerError) -> (StatusCode, Json<ApiError>) {
    match &error {
        VmManagerError::Image(e) => image_error_response(e),
        VmManagerError::Network(NetError::Netd(body)) => netd_error_response(body),
        VmManagerError::Network(NetError::Unavailable(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiError::new("netd_unavailable", error.to_string())),
        ),
        VmManagerError::Network(NetError::Protocol(_)) => (
            StatusCode::BAD_GATEWAY,
            Json(ApiError::new("netd_error", error.to_string())),
        ),
        VmManagerError::Network(NetError::Invalid(_)) => (
            StatusCode::BAD_REQUEST,
            Json(ApiError::new("invalid_network", error.to_string())),
        ),
        VmManagerError::Network(NetError::NotFound(_)) => (
            StatusCode::NOT_FOUND,
            Json(ApiError::new("not_found", error.to_string())),
        ),
        VmManagerError::Network(NetError::Conflict(_)) => (
            StatusCode::CONFLICT,
            Json(ApiError::new("conflict", error.to_string())),
        ),
        VmManagerError::Network(NetError::AddressRefused(_)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ApiError::new("address_refused", error.to_string())),
        ),
        VmManagerError::Network(NetError::Ambiguous(_)) => (
            StatusCode::CONFLICT,
            Json(ApiError::new("ambiguous", error.to_string())),
        ),
        VmManagerError::Network(NetError::ExternalPoolExhausted) => (
            StatusCode::CONFLICT,
            Json(ApiError::new("external_pool_exhausted", error.to_string())),
        ),
        VmManagerError::Network(NetError::Storage(_)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError::new("persistence_error", error.to_string())),
        ),
        VmManagerError::VmNotFound(_) => (
            StatusCode::NOT_FOUND,
            Json(ApiError::new("not_found", error.to_string())),
        ),
        VmManagerError::VmAlreadyExists(_) => (
            StatusCode::CONFLICT,
            Json(ApiError::new("conflict", error.to_string())),
        ),
        VmManagerError::InvalidState { .. } => (
            StatusCode::BAD_REQUEST,
            Json(ApiError::new("invalid_state", error.to_string())),
        ),
        VmManagerError::HypervisorError(HypervisorError::InvalidConfig(_)) => (
            StatusCode::BAD_REQUEST,
            Json(ApiError::new("invalid_config", error.to_string())),
        ),
        VmManagerError::HypervisorError(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError::new("hypervisor_error", error.to_string())),
        ),
        VmManagerError::PersistenceError(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError::new("persistence_error", error.to_string())),
        ),
        VmManagerError::Credential(CredentialError::NotFound(_)) => (
            StatusCode::NOT_FOUND,
            Json(ApiError::new("not_found", error.to_string())),
        ),
        VmManagerError::Credential(CredentialError::AlreadyExists(_))
        | VmManagerError::CredentialInUse { .. } => (
            StatusCode::CONFLICT,
            Json(ApiError::new("conflict", error.to_string())),
        ),
        VmManagerError::Credential(CredentialError::Invalid(_)) => (
            StatusCode::BAD_REQUEST,
            Json(ApiError::new("invalid_credential", error.to_string())),
        ),
        VmManagerError::Credential(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError::new("credential_error", error.to_string())),
        ),
        VmManagerError::HypervisorNotAvailable(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiError::new("hypervisor_unavailable", error.to_string())),
        ),
        VmManagerError::QuotaExceeded(over) => (
            StatusCode::FORBIDDEN,
            Json(
                ApiError::new("quota_exceeded", error.to_string())
                    .with_details(serde_json::json!({ "quota": over })),
            ),
        ),
        VmManagerError::TenantQuotaExceeded(over) => (
            StatusCode::FORBIDDEN,
            Json(
                ApiError::new("tenant_quota_exceeded", error.to_string())
                    .with_details(serde_json::json!({ "quota": over })),
            ),
        ),
        VmManagerError::Deleting(_) => (
            StatusCode::CONFLICT,
            Json(ApiError::new("conflict", error.to_string())),
        ),
        // spec/34-operations.md D7, D22: the operation the VM is busy with,
        // over REST and RPC alike (RPC sends `details` as ErrorDetails).
        VmManagerError::Migrating { operation, .. } => {
            let mut e = ApiError::new("migrating", error.to_string());
            if let Some(op) = operation {
                e = e.with_details(serde_json::json!({ "operation": op }));
            }
            (StatusCode::CONFLICT, Json(e))
        }
        // spec/34-operations.md D25: a disk that moves, with the operation
        // that follows its move. `conflict`, the code these refusals had.
        VmManagerError::DiskMoving { operation, .. } => {
            let mut e = ApiError::new("conflict", error.to_string());
            if let Some(op) = operation {
                e = e.with_details(serde_json::json!({ "operation": op }));
            }
            (StatusCode::CONFLICT, Json(e))
        }
        // spec/34-operations.md D29: what waits for an image's pull, with the
        // operation that follows it.
        VmManagerError::ImagePulling { operation, .. } => {
            let mut e = ApiError::new("conflict", error.to_string());
            if let Some(op) = operation {
                e = e.with_details(serde_json::json!({ "operation": op }));
            }
            (StatusCode::CONFLICT, Json(e))
        }
        VmManagerError::NotMigrating(_) => (
            StatusCode::CONFLICT,
            Json(ApiError::new("not_migrating", error.to_string())),
        ),
        VmManagerError::PreconditionFailed { actual, .. } => (
            StatusCode::PRECONDITION_FAILED,
            Json(
                ApiError::new("precondition_failed", error.to_string())
                    .with_details(serde_json::json!({ "resource_version": actual })),
            ),
        ),
        VmManagerError::Datastore(e) => {
            use crate::datastore::record::DatastoreError as D;
            let (status, code) = match e {
                D::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
                D::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid_datastore"),
                D::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
                D::Storage(_) => (StatusCode::INTERNAL_SERVER_ERROR, "persistence_error"),
                D::Unavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
            };
            (status, Json(ApiError::new(code, error.to_string())))
        }
        VmManagerError::FolderUnreachable(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiError::new("unavailable", error.to_string())),
        ),
        VmManagerError::Tenancy(e) => {
            let (status, code) = match e {
                TenancyError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
                TenancyError::AlreadyExists(_) => (StatusCode::CONFLICT, "conflict"),
                TenancyError::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid_project"),
                TenancyError::Storage(_) => {
                    (StatusCode::INTERNAL_SERVER_ERROR, "persistence_error")
                }
            };
            (status, Json(ApiError::new(code, error.to_string())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// spec/34-operations.md D22: `migrating` keeps its code and adds the
    /// operation, when the migration has one.
    #[test]
    fn migrating_names_the_operation_when_there_is_one() {
        let (s, Json(e)) = error_to_response(VmManagerError::Migrating {
            vm: "web".into(),
            operation: Some("op-1".into()),
        });
        assert_eq!(s, StatusCode::CONFLICT);
        assert_eq!(e.error, "migrating");
        assert_eq!(e.details, serde_json::json!({ "operation": "op-1" }));
        assert!(e.message.contains("operation op-1"), "{}", e.message);
        let (s, Json(e)) = error_to_response(VmManagerError::Migrating {
            vm: "web".into(),
            operation: None,
        });
        assert_eq!((s, e.error.as_str()), (StatusCode::CONFLICT, "migrating"));
        assert!(e.details.is_null(), "{:?}", e.details);
    }

    /// spec/34-operations.md D29: a refusal because an image's pull runs is
    /// `409 conflict`, with the operation when the pull has one.
    #[test]
    fn image_pulling_names_the_operation_when_there_is_one() {
        let (s, Json(e)) = error_to_response(VmManagerError::ImagePulling {
            message: "kernel k is not ready (downloading)".into(),
            operation: Some("op-3".into()),
        });
        assert_eq!((s, e.error.as_str()), (StatusCode::CONFLICT, "conflict"));
        assert_eq!(e.details, serde_json::json!({ "operation": "op-3" }));
        assert_eq!(
            e.message,
            "kernel k is not ready (downloading) (operation op-3)"
        );
        let (s, Json(e)) = error_to_response(VmManagerError::ImagePulling {
            message: "kernel k is not ready".into(),
            operation: None,
        });
        assert_eq!((s, e.error.as_str()), (StatusCode::CONFLICT, "conflict"));
        assert!(e.details.is_null(), "{:?}", e.details);
    }

    /// spec/34-operations.md D25, O9: a refusal because a disk moves is
    /// `409 conflict`, with the operation when the move has one.
    #[test]
    fn disk_moving_names_the_operation_when_there_is_one() {
        let (s, Json(e)) = error_to_response(VmManagerError::DiskMoving {
            disk: "d1".into(),
            datastore: "nfs".into(),
            operation: Some("op-2".into()),
        });
        assert_eq!((s, e.error.as_str()), (StatusCode::CONFLICT, "conflict"));
        assert_eq!(e.details, serde_json::json!({ "operation": "op-2" }));
        assert!(
            e.message.contains("datastore nfs (operation op-2)"),
            "{}",
            e.message
        );
        let (s, Json(e)) = error_to_response(VmManagerError::DiskMoving {
            disk: "d1".into(),
            datastore: "nfs".into(),
            operation: None,
        });
        assert_eq!((s, e.error.as_str()), (StatusCode::CONFLICT, "conflict"));
        assert!(e.details.is_null(), "{:?}", e.details);
    }

    #[test]
    fn a_rest_error_is_a_glidex_api_v1_error() {
        let e = ApiError::new("quota_exceeded", "over")
            .with_details(serde_json::json!({"bytes": 33554432}));
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(
            glidex_api::unknown_field("glidex.api.v1.Error", &v),
            None,
            "{v}"
        );
        let other = serde_json::json!({"bogus": 1});
        assert!(glidex_api::unknown_field("glidex.api.v1.Error", &other).is_some());
        assert_eq!(
            v["details"]["bytes"], 33554432,
            "integers stay integers: {v}"
        );
        let v = serde_json::to_value(ApiError::new("not_found", "no such vm")).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"error": "not_found", "message": "no such vm"})
        );
    }
}
