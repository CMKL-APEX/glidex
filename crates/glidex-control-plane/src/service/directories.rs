//! The directories a host serves (spec/19-tenancy.md D27, D59):
//! `glidex.tenancy.v1.DirectoryService`, for the host's operator. It sees
//! that a directory exists, never what is inside it. Who holds a
//! directory's roles is its owners' business (D101).

use super::{Call, ServiceError, ServiceResult};
use crate::authz::{DIRECTORY_ROLES, Ent, EntitySet};
use crate::service::tenancy::tenant_error;
use crate::tenants::{Directory, LOCAL_DIRECTORY};
use axum::http::StatusCode;
use buffa_types::google::protobuf::Timestamp;
use glidex_api::proto::glidex::tenancy::v1 as pb;

fn err(status: StatusCode, code: &str, message: impl Into<String>) -> ServiceError {
    ServiceError::new(status, code, message)
}

fn directory_pb(call: &Call, d: &Directory) -> pb::HostedDirectory {
    pb::HostedDirectory {
        id: d.id.clone(),
        name: d.name.clone(),
        issuer: crate::api::issuer::issuer_url(call.auth(), call.manager(), d).unwrap_or_default(),
        trust_domain: crate::api::issuer::trust_domain(call.auth(), call.manager(), d)
            .unwrap_or_default(),
        created_at: Timestamp {
            seconds: d.created_at as i64,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    }
}

pub fn list_directories(
    call: &Call,
    _req: pb::ListDirectoriesRequest,
) -> ServiceResult<pb::ListDirectoriesResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    let all = call.auth().tenants.directories().map_err(tenant_error)?;
    Ok(pb::ListDirectoriesResponse {
        directories: all.iter().map(|d| directory_pb(call, d)).collect(),
        ..Default::default()
    })
}

pub fn create_directory(
    call: &Call,
    req: pb::CreateDirectoryRequest,
) -> ServiceResult<pb::CreateDirectoryResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    if req.admin_email.trim().is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "invalid",
            "admin_email is required",
        ));
    }
    if let Some(td) = &req.trust_domain
        && !crate::directory::workload::valid_trust_domain(td)
    {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "invalid",
            format!("invalid trust domain '{td}': lowercase letters, digits, '.', '-' and '_'"),
        ));
    }
    let name = if req.name.trim().is_empty() {
        req.id.clone()
    } else {
        req.name.clone()
    };
    let (d, owner) = call
        .auth()
        .tenants
        .create_directory(&req.id, &name, &req.owner)
        .map_err(tenant_error)?;
    call.set_target(format!("directory:{}", d.id));
    let d = match &req.trust_domain {
        Some(td) => call
            .auth()
            .tenants
            .set_trust_domain(&d.id, td)
            .map_err(tenant_error)?,
        None => d,
    };
    // Its keys now, so its discovery document is complete from the start.
    let now = crate::auth::store::now();
    let made = call
        .auth()
        .connectors
        .maintain_signing_keys(&d.id, now)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()));
    let by = call.p.user_id().unwrap_or("-").to_string();
    // D59, D60: the first administrator comes in with a passkey.
    let inv = made.and_then(|_| {
        call.auth()
            .invitations
            .create(
                &owner.id,
                &req.admin_email,
                "role.tenant-admin",
                crate::auth::passkeys::PROVIDER,
                &by,
                req.days.map(u64::from),
            )
            .map_err(|e| err(StatusCode::BAD_REQUEST, "invalid", e.to_string()))
    });
    let (inv, token) = match inv {
        Ok(v) => v,
        Err(e) => {
            let _ = call.auth().tenants.delete_directory(&d.id);
            let _ = call.auth().connectors.forget_directory_keys(&d.id);
            return Err(e);
        }
    };
    call.detail("owner", serde_json::json!(owner.slug));
    call.detail("invitation", serde_json::json!(inv.id));
    let origin = call
        .manager()
        .ui_url()
        .or_else(|| call.auth().config.auth.allowed_origins.first().cloned())
        .unwrap_or_else(|| "https://localhost:5173".into());
    let (id, secret) = token.split_once('.').expect("id.secret");
    Ok(pb::CreateDirectoryResponse {
        directory: directory_pb(call, &d).into(),
        invitation_link: format!("{}/invite/{id}#{secret}", origin.trim_end_matches('/')),
        ..Default::default()
    })
}

pub fn delete_directory(
    call: &Call,
    req: pb::DeleteDirectoryRequest,
) -> ServiceResult<pb::DeleteDirectoryResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    call.set_target(format!("directory:{}", req.id));
    if req.id == LOCAL_DIRECTORY {
        return Err(err(
            StatusCode::CONFLICT,
            "conflict",
            "the host's own directory stays",
        ));
    }
    let a = call.auth();
    if a.tenants
        .get_directory(&req.id)
        .map_err(tenant_error)?
        .is_none()
    {
        return Err(err(StatusCode::NOT_FOUND, "not_found", "no such directory"));
    }
    let internal = |e: String| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e);
    let users = a.store.users().map_err(|e| internal(e.to_string()))?;
    let connectors = a.connectors.list().map_err(|e| internal(e.to_string()))?;
    let tenants: Vec<_> = a
        .tenants
        .list()
        .map_err(tenant_error)?
        .into_iter()
        .filter(|t| t.directory_id == req.id)
        .collect();
    let mut projects = false;
    for t in &tenants {
        projects |= a.tenants.has_projects(&t.id).map_err(tenant_error)?;
    }
    if users.iter().any(|u| u.directory_id == req.id)
        || connectors.iter().any(|c| c.directory_id == req.id)
        || projects
    {
        return Err(err(
            StatusCode::CONFLICT,
            "directory_not_empty",
            "the directory has users, connectors or projects; its administrators remove them first",
        ));
    }
    for t in &tenants {
        for i in a.invitations.list(Some(&t.id)).unwrap_or_default() {
            let _ = a.invitations.revoke(&i.id);
        }
    }
    a.tenants.delete_directory(&req.id).map_err(tenant_error)?;
    a.connectors
        .forget_directory_keys(&req.id)
        .map_err(|e| internal(e.to_string()))?;
    // Its own audit goes with it (D74); the cluster's keeps what was done here.
    a.store
        .remove_directory_audit(&req.id)
        .map_err(|e| internal(e.to_string()))?;
    Ok(pb::DeleteDirectoryResponse::default())
}

// ---- directory roles (D101) -------------------------------------------------

/// Directory `id`, existing here, with its owner tenant; `404` when there
/// is none or the caller can't read its roles, so another directory's
/// people learn nothing of it.
fn bound_directory(call: &Call, id: &str) -> ServiceResult<String> {
    call.set_target(format!("directory:{id}"));
    let snap = call.auth().tenants.snapshot().map_err(tenant_error)?;
    let owner = match snap.owner_of(id) {
        Some(o) => o.to_string(),
        None if id == LOCAL_DIRECTORY => snap.owner().to_string(),
        None => {
            return Err(err(
                StatusCode::NOT_FOUND,
                "not_found",
                "directory not found",
            ));
        }
    };
    call.require_visible(
        "readDirectoryBindings",
        Ent::Directory(id.to_string()),
        EntitySet::new(),
        "directory",
    )?;
    Ok(owner)
}

fn links_on(call: &Call, id: &str) -> ServiceResult<Vec<crate::auth::store::LinkRecord>> {
    let mine = Ent::Directory(id.to_string());
    Ok(call
        .auth()
        .store
        .links()
        .map_err(|e| crate::api::auth_error(e.into()))?
        .into_iter()
        .filter(|l| l.link.resource == mine)
        .collect())
}

pub fn list_directory_bindings(
    call: &Call,
    req: pb::ListDirectoryBindingsRequest,
) -> ServiceResult<pb::ListDirectoryBindingsResponse> {
    bound_directory(call, &req.id)?;
    Ok(pb::ListDirectoryBindingsResponse {
        bindings: links_on(call, &req.id)?
            .iter()
            .map(|l| crate::service::tenancy::binding_pb(call, l))
            .collect::<ServiceResult<_>>()?,
        ..Default::default()
    })
}

pub fn add_directory_binding(
    call: &Call,
    req: pb::AddDirectoryBindingRequest,
) -> ServiceResult<pb::AddDirectoryBindingResponse> {
    let owner = bound_directory(call, &req.id)?;
    if !DIRECTORY_ROLES.contains(&req.role.as_str()) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "invalid",
            format!("directory roles are {}", DIRECTORY_ROLES.join(", ")),
        ));
    }
    let principal =
        crate::service::tenancy::member_principal(call, req.principal.as_option(), &req.id)?;
    // Directory roles go to the owner tenant's people only (D7).
    if !call
        .auth()
        .is_member(&principal, &owner)
        .map_err(crate::api::auth_error)?
    {
        return Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_owner_member",
            format!(
                "{principal} isn't a member of tenant {owner}, which owns directory {}: add them there first",
                req.id
            ),
        ));
    }
    call.detail("role", serde_json::json!(req.role));
    call.detail("principal", serde_json::json!(principal));
    let by = call.p.user_id().unwrap_or("-").to_string();
    let l = call
        .auth()
        .add_link(&req.role, principal, Ent::Directory(req.id.clone()), &by)
        .map_err(crate::api::auth_error)?;
    Ok(pb::AddDirectoryBindingResponse {
        binding: crate::service::tenancy::binding_pb(call, &l)?.into(),
        ..Default::default()
    })
}

pub fn remove_directory_binding(
    call: &Call,
    req: pb::RemoveDirectoryBindingRequest,
) -> ServiceResult<pb::RemoveDirectoryBindingResponse> {
    bound_directory(call, &req.id)?;
    let links = links_on(call, &req.id)?;
    let Some(l) = links.iter().find(|l| l.link.id == req.link) else {
        return Err(err(
            StatusCode::NOT_FOUND,
            "not_found",
            "no such binding on this directory",
        ));
    };
    // A directory keeps an administrator (as deleting its last one, D101).
    if l.link.template == "role.directory-admin"
        && !links
            .iter()
            .any(|o| o.link.id != l.link.id && o.link.template == l.link.template)
    {
        return Err(err(
            StatusCode::CONFLICT,
            "last_admin",
            format!(
                "this is the last role.directory-admin of directory {}: give the role to someone else first",
                req.id
            ),
        ));
    }
    call.detail("link", serde_json::json!(l.link));
    call.auth()
        .remove_link(&req.link)
        .map_err(crate::api::auth_error)?;
    Ok(pb::RemoveDirectoryBindingResponse::default())
}
