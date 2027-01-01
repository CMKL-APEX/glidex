//! REST twins of `glidex.storage.v1` (spec/10-images.md §8,
//! spec/08-credentials.md): the proto messages as JSON, path and query
//! parameters merged in, and the same `service::storage` functions as the
//! RPCs. Status codes say what the RPCs put in their answers (`202` for a
//! write still under way, `204` once a deletion is done).

use super::{ApiErr, Caller, Proto, proto_body, proto_no_content};
use crate::service::storage::{self as svc, DiskReply};
use axum::{
    Json,
    extract::{Path, Query},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use glidex_api::proto::glidex::storage::v1 as pb;
use serde_json::Value;

#[derive(Debug, serde::Deserialize, Default)]
pub struct ProjectQuery {
    #[serde(default)]
    project: Option<String>,
}

#[derive(Debug, serde::Deserialize, Default)]
pub struct WaitQuery {
    #[serde(default)]
    pub(crate) wait: Option<u64>,
}

impl WaitQuery {
    fn secs(&self) -> Option<u32> {
        self.wait.map(|w| w.min(u64::from(u32::MAX)) as u32)
    }
}

fn body<T: serde::de::DeserializeOwned + buffa::MessageName>(v: Value) -> Result<T, ApiErr> {
    proto_body(v)
}

// ---- guest credentials ----------------------------------------------------

pub async fn list_credentials(
    c: Caller,
    Query(q): Query<ProjectQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::ListCredentialsRequest {
        project: q.project,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::list_credentials(&c, req)?))
}

pub async fn create_credential(
    c: Caller,
    Json(v): Json<Value>,
) -> Result<impl IntoResponse, ApiErr> {
    let req: pb::CreateCredentialRequest = body(v)?;
    Ok(Proto(StatusCode::CREATED, svc::create_credential(&c, req)?))
}

pub async fn get_credential(
    c: Caller,
    Path(username): Path<String>,
    Query(q): Query<ProjectQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::GetCredentialRequest {
        username,
        project: q.project,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::get_credential(&c, req)?))
}

/// `PUT /credentials/{username}`: the fields present are the ones changed
/// (an empty `ssh_authorized_keys` clears the keys), unless the body names
/// an `update_mask`.
pub async fn update_credential(
    c: Caller,
    Path(username): Path<String>,
    Query(q): Query<ProjectQuery>,
    Json(v): Json<Value>,
) -> Result<impl IntoResponse, ApiErr> {
    let present: Vec<String> = v
        .as_object()
        .map(|o| {
            o.keys()
                .filter(|k| *k == "password" || *k == "ssh_authorized_keys")
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let mut req: pb::UpdateCredentialRequest = body(v)?;
    req.username = username;
    if req.project.is_none() {
        req.project = q.project;
    }
    if req
        .update_mask
        .as_option()
        .is_none_or(|m| m.paths.is_empty())
    {
        req.update_mask = buffa_types::google::protobuf::FieldMask {
            paths: present,
            ..Default::default()
        }
        .into();
    }
    Ok(Proto(StatusCode::OK, svc::update_credential(&c, req)?))
}

pub async fn delete_credential(
    c: Caller,
    Path(username): Path<String>,
    Query(q): Query<ProjectQuery>,
) -> Result<Response, ApiErr> {
    let req = pb::DeleteCredentialRequest {
        username,
        project: q.project,
        ..Default::default()
    };
    svc::delete_credential(&c, req).await?;
    Ok(proto_no_content())
}

// ---- images (a shared, read-only library) --------------------------------

#[derive(serde::Deserialize, Default)]
pub struct ArchQuery {
    /// `x86_64` or `aarch64` (or `ARCH_…`); default: this host's
    /// (spec/14-clustering.md §9.2.1).
    #[serde(default)]
    arch: Option<String>,
}

fn arch_of(q: &ArchQuery) -> Result<glidex_api::proto::glidex::common::v1::Arch, ApiErr> {
    use glidex_api::proto::glidex::common::v1::Arch;
    match q
        .arch
        .as_deref()
        .map(|a| a.trim_start_matches("ARCH_").to_ascii_lowercase())
    {
        None => Ok(Arch::ARCH_UNSPECIFIED),
        Some(a) if a == "x86_64" => Ok(Arch::ARCH_X86_64),
        Some(a) if a == "aarch64" => Ok(Arch::ARCH_AARCH64),
        Some(a) => Err(super::err(
            StatusCode::BAD_REQUEST,
            "invalid",
            format!("unknown arch {a}: x86_64 or aarch64"),
        )),
    }
}

pub async fn image_catalog(
    c: Caller,
    Query(q): Query<ArchQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::GetImageCatalogRequest {
        arch: arch_of(&q)?.into(),
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::image_catalog(&c, req)?))
}

pub async fn firmware_catalog(
    c: Caller,
    Query(q): Query<ArchQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::GetFirmwareCatalogRequest {
        arch: arch_of(&q)?.into(),
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::firmware_catalog(&c, req)?))
}

/// `?project=`: also the project images shared with that project
/// (spec/36-image-service.md I3).
pub async fn list_images(
    c: Caller,
    Query(q): Query<ProjectQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::ListImagesRequest {
        project: q.project,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::list_images(&c, req).await?))
}

/// `?project=`: the project a bare name is looked up in
/// (spec/36-image-service.md I2); likewise for the image routes below.
pub async fn get_image(
    c: Caller,
    Path(id): Path<String>,
    Query(q): Query<ProjectQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::GetImageRequest {
        id,
        project: q.project,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::get_image(&c, req).await?))
}

/// `202` for a new download, `200` for one already in flight.
pub async fn pull_image(c: Caller, Json(v): Json<Value>) -> Result<impl IntoResponse, ApiErr> {
    let req: pb::PullImageRequest = body(v)?;
    let r = svc::pull_image(&c, req).await?;
    let status = if r.created == Some(true) {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok(Proto(status, r))
}

/// `POST /vms/{id}/extract-kernel`: `202` with the kernel image, extracting.
pub async fn extract_vm_kernel(
    c: Caller,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::ExtractVmKernelRequest {
        id,
        ..Default::default()
    };
    Ok(Proto(
        StatusCode::ACCEPTED,
        crate::service::vm::extract_vm_kernel(&c, req).await?,
    ))
}

/// A deletion request the image controller finishes (spec/12-reconciliation.md
/// §6.3): `204` once the image is gone (normally at once, or with `?wait`
/// when it went in time), else `202` with it.
pub async fn delete_image(
    c: Caller,
    Path(id): Path<String>,
    Query(w): Query<WaitQuery>,
    Query(q): Query<ProjectQuery>,
) -> Result<Response, ApiErr> {
    let req = pb::DeleteImageRequest {
        id,
        wait_secs: w.secs(),
        project: q.project,
        ..Default::default()
    };
    let r = svc::delete_image(&c, req).await?;
    Ok(match r.image.as_option() {
        None => proto_no_content(),
        Some(_) => Proto(StatusCode::ACCEPTED, r).into_response(),
    })
}

/// `PATCH /images/{id} {"shared_with": [...]}` (`shareImage`).
pub async fn share_image(
    c: Caller,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> Result<impl IntoResponse, ApiErr> {
    let mut req: pb::ShareImageRequest = body(v)?;
    req.id = id;
    Ok(Proto(StatusCode::OK, svc::share_image(&c, req).await?))
}

/// `POST /images/{id}/publish` (`publishImage`): `{name}`.
pub async fn publish_image(
    c: Caller,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> Result<impl IntoResponse, ApiErr> {
    let mut req: pb::PublishImageRequest = body(v)?;
    req.id = id;
    Ok(Proto(
        StatusCode::CREATED,
        svc::publish_image(&c, req).await?,
    ))
}

pub async fn image_events(
    c: Caller,
    Path(id): Path<String>,
    Query(q): Query<ProjectQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::ListImageEventsRequest {
        id,
        project: q.project,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::image_events(&c, req).await?))
}

/// `POST /images/{id}/retry` (`pullImage`): download a failed image again.
pub async fn retry_image(
    c: Caller,
    Path(id): Path<String>,
    Query(q): Query<ProjectQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::RetryImageRequest {
        id,
        project: q.project,
        ..Default::default()
    };
    Ok(Proto(StatusCode::ACCEPTED, svc::retry_image(&c, req)?))
}

/// `POST /images/{id}/copies` `{node}`: keep a copy on a node ahead of need
/// (spec/14-clustering.md §9.2.2).
pub async fn add_image_copy(
    c: Caller,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> Result<impl IntoResponse, ApiErr> {
    let mut req: pb::AddImageCopyRequest = body(v)?;
    req.id = id;
    Ok(Proto(
        StatusCode::ACCEPTED,
        svc::add_image_copy(&c, req).await?,
    ))
}

/// `DELETE /images/{id}/copies/{node}`: let a node's copy go (§9.2.2).
pub async fn remove_image_copy(
    c: Caller,
    Path((id, node)): Path<(String, String)>,
    Query(q): Query<ProjectQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::RemoveImageCopyRequest {
        id,
        node,
        project: q.project,
        ..Default::default()
    };
    Ok(Proto(
        StatusCode::ACCEPTED,
        svc::remove_image_copy(&c, req).await?,
    ))
}

// ---- disks -------------------------------------------------------------

pub async fn list_disks(
    c: Caller,
    Query(q): Query<ProjectQuery>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::ListDisksRequest {
        project: q.project,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::list_disks(&c, req)?))
}

pub async fn get_disk(c: Caller, Path(id): Path<String>) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::GetDiskRequest {
        id,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::get_disk(&c, req).await?))
}

/// The answer to a disk write (spec/12-reconciliation.md §12.3): at once with
/// `immediate` (`201` for a create, else `202`); with `?wait`, `ok` once
/// the disk settled, `202` when the time ran out; `204` once it's gone.
/// The body is `{disk, settled}` (every write's response has that shape).
fn disk_reply(r: DiskReply, ok: StatusCode, immediate: StatusCode) -> Response {
    let status = match &r {
        DiskReply::Gone => return proto_no_content(),
        DiskReply::Now(_) => immediate,
        DiskReply::Settled(_) => ok,
        DiskReply::Pending(_) => StatusCode::ACCEPTED,
    };
    let (disk, settled) = r.parts();
    let body = pb::CreateDiskResponse {
        disk: disk.into(),
        settled,
        ..Default::default()
    };
    Proto(status, body).into_response()
}

pub async fn create_disk(
    c: Caller,
    Query(w): Query<WaitQuery>,
    Json(v): Json<Value>,
) -> Result<Response, ApiErr> {
    let mut req: pb::CreateDiskRequest = body(v)?;
    req.wait_secs = req.wait_secs.or(w.secs());
    let r = svc::create_disk(&c, req).await?;
    Ok(disk_reply(r, StatusCode::CREATED, StatusCode::CREATED))
}

pub async fn resize_disk(
    c: Caller,
    Path(id): Path<String>,
    Query(w): Query<WaitQuery>,
    Json(v): Json<Value>,
) -> Result<Response, ApiErr> {
    let mut req: pb::ResizeDiskRequest = body(v)?;
    req.id = id;
    req.wait_secs = req.wait_secs.or(w.secs());
    let r = svc::resize_disk(&c, req).await?;
    Ok(disk_reply(r, StatusCode::OK, StatusCode::ACCEPTED))
}

pub async fn move_disk(
    c: Caller,
    Path(id): Path<String>,
    Query(w): Query<WaitQuery>,
    Json(v): Json<Value>,
) -> Result<Response, ApiErr> {
    let mut req: pb::MoveDiskRequest = body(v)?;
    req.id = id;
    req.wait_secs = req.wait_secs.or(w.secs());
    let (r, op) = svc::move_disk(&c, req).await?;
    // A repeated start answers the running move's operation with `200`
    // (spec/34-operations.md D6, D25).
    let repeat = op.as_ref().is_some_and(|(_, new)| !*new);
    let immediate = if repeat {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    let status = match &r {
        DiskReply::Gone => return Ok(proto_no_content()),
        DiskReply::Now(_) => immediate,
        DiskReply::Settled(_) => StatusCode::OK,
        DiskReply::Pending(_) => StatusCode::ACCEPTED,
    };
    let (disk, settled) = r.parts();
    let body = pb::MoveDiskResponse {
        disk: disk.into(),
        settled,
        operation: op.map(|(o, _)| crate::service::operation::op_pb(&o)).into(),
        ..Default::default()
    };
    Ok(Proto(status, body).into_response())
}

pub async fn extend_root(
    c: Caller,
    Path(id): Path<String>,
    Query(w): Query<WaitQuery>,
    v: Option<Json<Value>>,
) -> Result<Response, ApiErr> {
    let v = v.map(|Json(v)| v).unwrap_or_else(|| serde_json::json!({}));
    let mut req: pb::ExtendRootRequest = body(v)?;
    req.id = id;
    req.wait_secs = req.wait_secs.or(w.secs());
    let r = svc::extend_root(&c, req).await?;
    Ok(disk_reply(r, StatusCode::OK, StatusCode::ACCEPTED))
}

/// `204` once the disk is gone (normally at once), `202` while an
/// operation on it finishes first.
pub async fn delete_disk(c: Caller, Path(id): Path<String>) -> Result<Response, ApiErr> {
    let req = pb::DeleteDiskRequest {
        id,
        ..Default::default()
    };
    Ok(match svc::delete_disk(&c, req).await? {
        None => proto_no_content(),
        Some(d) => Proto(
            StatusCode::ACCEPTED,
            pb::DeleteDiskResponse {
                disk: svc::disk_pb(&d).into(),
                ..Default::default()
            },
        )
        .into_response(),
    })
}

/// `POST /disks/{id}/abandon`.
pub async fn abandon_disk(c: Caller, Path(id): Path<String>) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::AbandonDiskRequest {
        id,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::abandon_disk(&c, req).await?))
}

pub async fn disk_events(c: Caller, Path(id): Path<String>) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::ListDiskEventsRequest {
        id,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::disk_events(&c, req).await?))
}

// ---- datastores (spec/24-storage.md §13) -------------------------------------

pub async fn list_datastores(c: Caller) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::ListDatastoresRequest::default();
    Ok(Proto(StatusCode::OK, svc::list_datastores(&c, req)?))
}

pub async fn get_datastore(c: Caller, Path(id): Path<String>) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::GetDatastoreRequest {
        id,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::get_datastore(&c, req)?))
}

pub async fn create_datastore(
    c: Caller,
    Json(v): Json<Value>,
) -> Result<impl IntoResponse, ApiErr> {
    let req: pb::CreateDatastoreRequest = body(v)?;
    Ok(Proto(
        StatusCode::CREATED,
        svc::create_datastore(&c, req).await?,
    ))
}

/// A hyperstor `host` token for a node (spec/24-storage.md S36).
pub async fn create_host_token(
    c: Caller,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> Result<impl IntoResponse, ApiErr> {
    let mut req: pb::CreateHostTokenRequest = body(v)?;
    req.id = id;
    Ok(Proto(
        StatusCode::CREATED,
        svc::create_host_token(&c, req).await?,
    ))
}

/// A deleted disk purged from hyperstor's trash (spec/24-storage.md S46).
pub async fn purge_disk(
    c: Caller,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> Result<impl IntoResponse, ApiErr> {
    let mut req: pb::PurgeDiskRequest = body(v)?;
    req.id = id;
    Ok(Proto(StatusCode::OK, svc::purge_disk(&c, req).await?))
}

/// `PATCH`: changes the fields present.
pub async fn update_datastore(
    c: Caller,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> Result<impl IntoResponse, ApiErr> {
    const FIELDS: [&str; 6] = [
        "node_paths",
        "nodes",
        "default_for_disks",
        "overcommit",
        "hyperstor_mgmt_url",
        "hyperstor_api",
    ];
    let present: Vec<String> = v
        .as_object()
        .map(|o| {
            o.keys()
                .filter(|k| FIELDS.contains(&k.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let mut req: pb::UpdateDatastoreRequest = body(v)?;
    req.id = id;
    if req
        .update_mask
        .as_option()
        .is_none_or(|m| m.paths.is_empty())
    {
        req.update_mask = buffa_types::google::protobuf::FieldMask {
            paths: present,
            ..Default::default()
        }
        .into();
    }
    Ok(Proto(StatusCode::OK, svc::update_datastore(&c, req).await?))
}

pub async fn delete_datastore(c: Caller, Path(id): Path<String>) -> Result<Response, ApiErr> {
    let req = pb::DeleteDatastoreRequest {
        id,
        ..Default::default()
    };
    svc::delete_datastore(&c, req).await?;
    Ok(proto_no_content())
}

// ---- uploads (spec/36-image-service.md §4, §5) ---------------------------

/// `POST /projects/{project}/images/uploads`: `201` with the image,
/// `Uploading`, and the most one range may carry.
pub async fn create_image_upload(
    c: Caller,
    Path(project): Path<String>,
    Json(v): Json<Value>,
) -> Result<impl IntoResponse, ApiErr> {
    let mut req: pb::CreateImageUploadRequest = body(v)?;
    req.project = project;
    Ok(Proto(
        StatusCode::CREATED,
        svc::create_image_upload(&c, req).await?,
    ))
}

pub async fn get_image_upload(
    c: Caller,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::GetImageUploadRequest {
        id,
        ..Default::default()
    };
    Ok(Proto(StatusCode::OK, svc::get_image_upload(&c, req).await?))
}

/// `Content-Range: bytes <first>-<last>/<size or *>`: the first byte's
/// offset, checked against the body's length.
fn range_offset(headers: &axum::http::HeaderMap, len: usize) -> Result<u64, ApiErr> {
    let bad = |m: &str| super::err(StatusCode::BAD_REQUEST, "invalid_range", m.to_string());
    let v = headers
        .get(axum::http::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| bad("Content-Range is required: bytes <first>-<last>/<size>"))?;
    let spec = v
        .strip_prefix("bytes ")
        .and_then(|r| r.split_once('/').map(|(r, _)| r))
        .and_then(|r| r.split_once('-'))
        .ok_or_else(|| bad("Content-Range is bytes <first>-<last>/<size>"))?;
    let (first, last): (u64, u64) = match (spec.0.trim().parse(), spec.1.trim().parse()) {
        (Ok(f), Ok(l)) if l >= f => (f, l),
        _ => {
            return Err(bad(
                "Content-Range's first and last bytes are numbers, first ≤ last",
            ));
        }
    };
    if last - first + 1 != len as u64 {
        return Err(bad("the body's length isn't what Content-Range says"));
    }
    Ok(first)
}

/// `PUT /images/uploads/{id}` with `Content-Range`: a range of an upload,
/// at most `max_range_bytes` (REST only). Answers what it has received.
pub async fn upload_image_range(
    c: Caller,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    bytes: axum::body::Bytes,
) -> Result<impl IntoResponse, ApiErr> {
    let offset = range_offset(&headers, bytes.len())?;
    Ok(Proto(
        StatusCode::OK,
        svc::upload_image_range(&c, &id, offset, bytes).await?,
    ))
}

pub async fn finish_image_upload(
    c: Caller,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiErr> {
    let req = pb::FinishImageUploadRequest {
        id,
        ..Default::default()
    };
    Ok(Proto(
        StatusCode::OK,
        svc::finish_image_upload(&c, req).await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_gives_the_offset() {
        let h = |v: &str| {
            let mut m = axum::http::HeaderMap::new();
            m.insert(axum::http::header::CONTENT_RANGE, v.parse().unwrap());
            m
        };
        assert_eq!(range_offset(&h("bytes 0-9/100"), 10).ok(), Some(0));
        assert_eq!(range_offset(&h("bytes 90-99/*"), 10).ok(), Some(90));
        assert!(
            range_offset(&h("bytes 0-9/100"), 9).is_err(),
            "length differs"
        );
        assert!(range_offset(&h("bytes 9-0/100"), 10).is_err());
        assert!(range_offset(&h("items 0-9/100"), 10).is_err());
        assert!(range_offset(&axum::http::HeaderMap::new(), 10).is_err());
    }
}
