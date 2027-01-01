//! A directory's signing keys (spec/19-tenancy.md D52, D53):
//! `glidex.directory.v1.SigningKeyService`. The keys themselves are
//! `directory::issuer`; only their public facts come out here.

use super::{Call, ServiceError, ServiceResult};
use crate::authz::EntitySet;
use crate::directory::issuer::{RETAIN_SECS, SigningKey};
use axum::http::StatusCode;
use buffa_types::google::protobuf::Timestamp;
use glidex_api::proto::glidex::directory::v1 as pb;

fn ts(secs: u64) -> Timestamp {
    Timestamp {
        seconds: secs as i64,
        ..Default::default()
    }
}

fn internal(m: impl ToString) -> ServiceError {
    ServiceError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", m.to_string())
}

fn key_pb(k: &SigningKey) -> pb::SigningKey {
    pb::SigningKey {
        kid: k.kid.clone(),
        alg: k.alg.clone(),
        created_at: ts(k.created_at).into(),
        retired_at: k.retired_at.map(ts).into(),
        published_until: k.retired_at.map(|r| ts(r + RETAIN_SECS)).into(),
        active: k.retired_at.is_none(),
        ..Default::default()
    }
}

pub fn list_signing_keys(
    call: &Call,
    _req: pb::ListSigningKeysRequest,
) -> ServiceResult<pb::ListSigningKeysResponse> {
    call.require(call.directory_ent(), EntitySet::new())?;
    let now = crate::auth::store::now();
    let keys = call
        .auth()
        .connectors
        .signing_keys(call.p.directory_id())
        .map_err(internal)?;
    let d = call
        .auth()
        .tenants
        .get_directory(call.p.directory_id())
        .map_err(internal)?
        .ok_or_else(|| {
            ServiceError::new(StatusCode::NOT_FOUND, "not_found", "no such directory")
        })?;
    Ok(pb::ListSigningKeysResponse {
        keys: keys
            .iter()
            .filter(|k| k.published(now))
            .map(key_pb)
            .collect(),
        issuer: crate::api::issuer::issuer_url(call.auth(), call.manager(), &d).unwrap_or_default(),
        issuer_fixed: d.issuer.is_some(),
        ..Default::default()
    })
}

pub fn rotate_signing_key(
    call: &Call,
    _req: pb::RotateSigningKeyRequest,
) -> ServiceResult<pb::RotateSigningKeyResponse> {
    call.require(call.directory_ent(), EntitySet::new())?;
    let k = call
        .auth()
        .connectors
        .rotate_signing_key(call.p.directory_id(), crate::auth::store::now())
        .map_err(internal)?;
    Ok(pb::RotateSigningKeyResponse {
        key: key_pb(&k).into(),
        ..Default::default()
    })
}

/// The caller's directory's issuer URL and trust domain, after checking
/// the caller may read them (W21, W25).
fn issuer_facts(call: &Call) -> ServiceResult<(String, String)> {
    call.require(call.directory_ent(), EntitySet::new())?;
    let d = call
        .auth()
        .tenants
        .get_directory(call.p.directory_id())
        .map_err(internal)?
        .ok_or_else(|| {
            ServiceError::new(StatusCode::NOT_FOUND, "not_found", "no such directory")
        })?;
    let no_issuer = || {
        ServiceError::new(
            StatusCode::CONFLICT,
            "no_issuer",
            "the directory has no issuer URL: the host has no public address (auth.issuer_base)",
        )
    };
    let issuer =
        crate::api::issuer::issuer_url(call.auth(), call.manager(), &d).ok_or_else(no_issuer)?;
    let td =
        crate::api::issuer::trust_domain(call.auth(), call.manager(), &d).ok_or_else(no_issuer)?;
    Ok((issuer, td))
}

/// `GetKubernetesAuthentication` (spec/29-workload-identity.md W21): what
/// a Kubernetes API server needs to trust the caller's directory's VM
/// identity tokens.
pub fn get_kubernetes_authentication(
    call: &Call,
    req: pb::GetKubernetesAuthenticationRequest,
) -> ServiceResult<pb::GetKubernetesAuthenticationResponse> {
    let (issuer, td) = issuer_facts(call)?;
    let project = match (req.tenant.as_str(), req.project.as_str()) {
        ("", "") => None,
        ("", _) | (_, "") => {
            return Err(ServiceError::new(
                StatusCode::BAD_REQUEST,
                "invalid",
                "tenant and project go together",
            ));
        }
        (t, p) => Some((t, p)),
    };
    let ca = Some(req.certificate_authority.as_str()).filter(|c| !c.trim().is_empty());
    let k = crate::directory::workload::kubernetes_authentication(
        &issuer,
        &td,
        req.audience.trim(),
        ca,
        project,
    )
    .map_err(|e| ServiceError::new(StatusCode::BAD_REQUEST, "invalid", e))?;
    Ok(pb::GetKubernetesAuthenticationResponse {
        issuer,
        trust_domain: td,
        authentication_configuration: k.authentication_configuration,
        role_binding: k.role_binding,
        ..Default::default()
    })
}

/// `GetVaultAuthentication` (spec/29-workload-identity.md W23-W25): a
/// Vault or OpenBao JWT auth mount's configuration for the caller's
/// directory, and a role for one project's VMs.
pub fn get_vault_authentication(
    call: &Call,
    req: pb::GetVaultAuthenticationRequest,
) -> ServiceResult<pb::GetVaultAuthenticationResponse> {
    let (issuer, td) = issuer_facts(call)?;
    let ca = Some(req.certificate_authority.as_str()).filter(|c| !c.trim().is_empty());
    let v = crate::directory::workload::vault_authentication(
        &issuer,
        &crate::directory::workload::VaultRole {
            audience: req.audience.trim(),
            tenant: req.tenant.trim(),
            project: req.project.trim(),
            name: req.role.trim(),
            policies: req.policies.trim(),
        },
        ca,
    )
    .map_err(|e| ServiceError::new(StatusCode::BAD_REQUEST, "invalid", e))?;
    Ok(pb::GetVaultAuthenticationResponse {
        issuer,
        trust_domain: td,
        config: v.config,
        role_name: v.role_name,
        role: v.role,
        ..Default::default()
    })
}
