//! `glidex.storage.v1` (spec/10-images.md §8, spec/08-credentials.md): guest
//! credentials, images and disks, scoped to projects. The REST twins in
//! `api/storage.rs` and the RPC adapter in `api/rpc/storage.rs` both call
//! these.

use super::common::{arch_of, arch_pb, condition_pb, event_pb, hypervisor_of, hypervisor_pb, ts};
use super::{Call, ServiceError, ServiceResult};
use crate::api::{credential_entities, disk_entities, project_entities};
use crate::authz::{Ent, EntitySet};
use crate::images::{self as img, DiskResponse, ImageResponse};
use axum::http::StatusCode;
use glidex_api::proto::glidex::storage::v1 as pb;

fn manager_err(e: crate::state::VmManagerError) -> ServiceError {
    crate::api::error_to_response(e).into()
}

// ---- conversions ----------------------------------------------------------

fn format_pb(f: img::qemu_img::DiskFormat) -> pb::DiskFormat {
    match f {
        img::qemu_img::DiskFormat::Qcow2 => pb::DiskFormat::DISK_FORMAT_QCOW2,
        img::qemu_img::DiskFormat::Raw => pb::DiskFormat::DISK_FORMAT_RAW,
    }
}

fn format_of(f: pb::DiskFormat) -> Option<img::qemu_img::DiskFormat> {
    match f {
        pb::DiskFormat::DISK_FORMAT_QCOW2 => Some(img::qemu_img::DiskFormat::Qcow2),
        pb::DiskFormat::DISK_FORMAT_RAW => Some(img::qemu_img::DiskFormat::Raw),
        pb::DiskFormat::DISK_FORMAT_UNSPECIFIED => None,
    }
}

fn clone_pb(m: img::CloneMode) -> pb::CloneMode {
    match m {
        img::CloneMode::Linked => pb::CloneMode::CLONE_MODE_LINKED,
        img::CloneMode::Full => pb::CloneMode::CLONE_MODE_FULL,
    }
}

fn clone_of(m: pb::CloneMode) -> Option<img::CloneMode> {
    match m {
        pb::CloneMode::CLONE_MODE_LINKED => Some(img::CloneMode::Linked),
        pb::CloneMode::CLONE_MODE_FULL => Some(img::CloneMode::Full),
        pb::CloneMode::CLONE_MODE_UNSPECIFIED => None,
    }
}

fn kind_pb(k: img::ImageKind) -> pb::ImageKind {
    match k {
        img::ImageKind::Disk => pb::ImageKind::IMAGE_KIND_DISK,
        img::ImageKind::Firmware => pb::ImageKind::IMAGE_KIND_FIRMWARE,
        img::ImageKind::Kernel => pb::ImageKind::IMAGE_KIND_KERNEL,
    }
}

fn info_pb(i: &img::qemu_img::ImgInfo) -> pb::ImgInfo {
    pb::ImgInfo {
        format: i.format.clone(),
        virtual_size: i.virtual_size,
        actual_size: i.actual_size,
        backing_filename: i.backing_filename.clone(),
        backing_format: i.backing_format.clone(),
        ..Default::default()
    }
}

pub fn credential_pb(c: &crate::credentials::CredentialInfo) -> pb::Credential {
    pb::Credential {
        username: c.username.clone(),
        project: c.project.clone(),
        has_password: Some(c.has_password),
        ssh_authorized_keys: c.ssh_authorized_keys.clone(),
        created_at: ts(c.created_at).into(),
        updated_at: ts(c.updated_at).into(),
        ..Default::default()
    }
}

pub fn image_pb(i: &ImageResponse) -> pb::Image {
    use pb::__buffa::oneof::image_source::Source;
    let source = match &i.source {
        img::ImageSource::Catalog { key, url, version } => {
            Source::Catalog(Box::new(pb::CatalogSource {
                key: key.clone(),
                url: url.clone(),
                version: version.clone(),
                ..Default::default()
            }))
        }
        img::ImageSource::Firmware { key, url, version } => {
            Source::Firmware(Box::new(pb::CatalogSource {
                key: key.clone(),
                url: url.clone(),
                version: version.clone(),
                ..Default::default()
            }))
        }
        img::ImageSource::Url {
            url,
            expected_sha256,
        } => Source::Url(Box::new(pb::UrlSource {
            url: url.clone(),
            expected_sha256: expected_sha256.clone(),
            ..Default::default()
        })),
        img::ImageSource::Host { path } => Source::Host(Box::new(pb::HostSource {
            path: path.clone(),
            ..Default::default()
        })),
        img::ImageSource::Upload { declared_sha256 } => {
            Source::Upload(Box::new(pb::UploadSource {
                declared_sha256: declared_sha256.clone(),
                ..Default::default()
            }))
        }
        img::ImageSource::Extracted {
            image_id,
            disk_id,
            image_sha256,
            path,
            ..
        } => Source::Extracted(Box::new(pb::ExtractedSource {
            image_id: image_id.clone(),
            disk_id: disk_id.clone(),
            image_sha256: image_sha256.clone(),
            path: path.clone(),
            ..Default::default()
        })),
        img::ImageSource::Published {
            image_id, project, ..
        } => Source::Published(Box::new(pb::PublishedSource {
            image_id: image_id.clone(),
            project: project.clone(),
            ..Default::default()
        })),
    };
    let status = match &i.status {
        img::ImageStatus::Downloading {
            received_bytes,
            total_bytes,
        } => pb::ImageStatus {
            state: pb::ImageState::IMAGE_STATE_DOWNLOADING.into(),
            received_bytes: *received_bytes,
            total_bytes: *total_bytes,
            ..Default::default()
        },
        img::ImageStatus::Verifying => pb::ImageStatus {
            state: pb::ImageState::IMAGE_STATE_VERIFYING.into(),
            ..Default::default()
        },
        img::ImageStatus::Uploading => pb::ImageStatus {
            state: pb::ImageState::IMAGE_STATE_UPLOADING.into(),
            ..Default::default()
        },
        img::ImageStatus::Extracting => pb::ImageStatus {
            state: pb::ImageState::IMAGE_STATE_EXTRACTING.into(),
            ..Default::default()
        },
        img::ImageStatus::Ready => pb::ImageStatus {
            state: pb::ImageState::IMAGE_STATE_READY.into(),
            ..Default::default()
        },
        img::ImageStatus::Failed { reason } => pb::ImageStatus {
            state: pb::ImageState::IMAGE_STATE_FAILED.into(),
            reason: reason.clone(),
            ..Default::default()
        },
        img::ImageStatus::Missing => pb::ImageStatus {
            state: pb::ImageState::IMAGE_STATE_MISSING.into(),
            ..Default::default()
        },
    };
    pb::Image {
        id: i.id.clone(),
        name: i.name.clone(),
        kind: kind_pb(i.kind).into(),
        hypervisor: i.hypervisor.map(hypervisor_pb).unwrap_or_default().into(),
        source: pb::ImageSource {
            source: Some(source),
            ..Default::default()
        }
        .into(),
        status: status.into(),
        format: format_pb(i.format).into(),
        virtual_size_bytes: i.virtual_size_bytes,
        file_size_bytes: i.file_size_bytes,
        sha256: i.sha256.clone(),
        arch: arch_pb(i.arch).into(),
        created_at: ts(i.created_at).into(),
        verified: Some(i.verified),
        path: i.path.clone(),
        linked_disks: i.linked_disks.clone(),
        vars_template: i.vars_template.then_some(true),
        used_by_vms: i.used_by_vms.clone(),
        copies: i
            .copies
            .iter()
            .map(|c| pb::ImageCopy {
                node: c.node.clone(),
                node_name: c.node_name.clone(),
                state: c.state.clone(),
                bytes: c.bytes,
                error: c.error.clone(),
                pinned: c.pinned.then_some(true),
                datastore: c.datastore.clone(),
                datastore_name: c.datastore_name.clone(),
                home: c.home.then_some(true),
                raw_sha256: c.raw_sha256.clone(),
                derived: c.derived.then_some(true),
                idle: c.idle.then_some(true),
                ..Default::default()
            })
            .collect(),
        info: i.info.as_ref().map(info_pb).into(),
        deleting: i.deleting.then_some(true),
        for_image: i.for_image.clone(),
        operation: i.operation.clone(),
        project: i.project.clone(),
        shared_with: i.shared_with.clone(),
        upload: i
            .upload
            .as_ref()
            .map(|u| pb::ImageUpload {
                node: u.node.clone(),
                size_bytes: u.size_bytes,
                kernel_bytes: u.kernel_bytes,
                ..Default::default()
            })
            .into(),
        owner: i.owner.clone(),
        kernel: i
            .kernel
            .as_ref()
            .map(|k| pb::KernelInfo {
                release: k.release.clone(),
                cmdline: k.cmdline.clone(),
                initrd: k
                    .initrd
                    .as_ref()
                    .map(|f| pb::FileInfo {
                        sha256: f.sha256.clone(),
                        size_bytes: f.size_bytes,
                        ..Default::default()
                    })
                    .into(),
                ..Default::default()
            })
            .into(),
        ..Default::default()
    }
}

pub fn disk_pb(d: &DiskResponse) -> pb::Disk {
    use pb::__buffa::oneof::disk_origin::Origin;
    let origin = match &d.origin {
        img::DiskOrigin::Blank => Origin::Blank(Box::default()),
        img::DiskOrigin::Image { image_id, mode } => Origin::Image(Box::new(pb::ImageOrigin {
            image_id: image_id.clone(),
            mode: clone_pb(*mode).into(),
            ..Default::default()
        })),
        img::DiskOrigin::Fork {
            checkpoint,
            disk,
            volume,
            epoch,
        } => Origin::Fork(Box::new(pb::ForkOrigin {
            checkpoint: checkpoint.clone(),
            disk: disk.clone(),
            volume: volume.clone(),
            epoch: *epoch,
            ..Default::default()
        })),
    };
    let phase = match d.phase {
        img::DiskPhase::Pending => pb::DiskPhase::DISK_PHASE_PENDING,
        img::DiskPhase::Creating => pb::DiskPhase::DISK_PHASE_CREATING,
        img::DiskPhase::Ready => pb::DiskPhase::DISK_PHASE_READY,
        img::DiskPhase::Resizing => pb::DiskPhase::DISK_PHASE_RESIZING,
        img::DiskPhase::Missing => pb::DiskPhase::DISK_PHASE_MISSING,
        img::DiskPhase::Failed => pb::DiskPhase::DISK_PHASE_FAILED,
    };
    let table = d.partition_table.as_ref().map(|t| pb::PartitionTable {
        kind: match t.kind {
            img::partition::TableKind::Gpt => pb::PartitionTableKind::PARTITION_TABLE_KIND_GPT,
            img::partition::TableKind::Mbr => pb::PartitionTableKind::PARTITION_TABLE_KIND_MBR,
        }
        .into(),
        partitions: t
            .partitions
            .iter()
            .map(|p| pb::Partition {
                number: p.number,
                start_bytes: p.start_bytes,
                size_bytes: p.size_bytes,
                r#type: p.type_id.clone(),
                is_root: Some(p.is_root),
                ..Default::default()
            })
            .collect(),
        free_tail_bytes: t.free_tail_bytes,
        ..Default::default()
    });
    let extend = d.extend_root.map(|o| match o {
        img::ExtendOutcome::Grown => pb::ExtendOutcome::EXTEND_OUTCOME_GROWN,
        img::ExtendOutcome::AlreadyFull => pb::ExtendOutcome::EXTEND_OUTCOME_ALREADY_FULL,
        img::ExtendOutcome::OnBoot => pb::ExtendOutcome::EXTEND_OUTCOME_ON_BOOT,
        img::ExtendOutcome::Skipped => pb::ExtendOutcome::EXTEND_OUTCOME_SKIPPED,
    });
    pb::Disk {
        id: d.id.clone(),
        name: d.name.clone(),
        project: d.project.clone(),
        format: format_pb(d.format).into(),
        size_bytes: d.size_bytes,
        origin: pb::DiskOrigin {
            origin: Some(origin),
            ..Default::default()
        }
        .into(),
        attached_to: d.attached_to.clone(),
        node: d.node.clone(),
        node_name: d.node_name.clone(),
        pending_growpart: Some(d.pending_growpart),
        status: d.status.clone(),
        phase: phase.into(),
        conditions: d.conditions.iter().map(condition_pb).collect(),
        pending_size_bytes: d.pending_size_bytes,
        owner: d.owner.clone(),
        deleting: d.deleting.then_some(true),
        busy_op: d.busy_op.clone(),
        path: d.path.clone(),
        created_at: ts(d.created_at).into(),
        info: d.info.as_ref().map(info_pb).into(),
        partition_table: table.into(),
        extend_root: extend.unwrap_or_default().into(),
        warnings: d.warnings.clone(),
        datastore: d.datastore.clone(),
        worker: d.worker.clone(),
        worker_name: d.worker_name.clone(),
        moving_to: d.moving_to.clone(),
        operation: d.operation.clone(),
        left_behind: d
            .left_behind
            .iter()
            .map(|l| pb::LeftBehind {
                datastore: l.datastore.clone(),
                node: l.node.clone(),
                reason: l.failed.clone(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

// ---- guest credentials ----------------------------------------------------

pub fn list_credentials(
    call: &Call,
    req: pb::ListCredentialsRequest,
) -> ServiceResult<pb::ListCredentialsResponse> {
    let only = match &req.project {
        Some(p) => Some(call.target_project(Some(p))?),
        None => None,
    };
    let visible = call.visible_projects()?;
    let creds = call
        .manager()
        .list_credentials_in(only.as_deref())
        .map_err(manager_err)?;
    let credentials = creds
        .iter()
        .filter(|cr| visible.contains(&cr.project))
        .filter(|cr| {
            let (e, es) = credential_entities(&cr.project, &cr.username);
            call.allowed("readCredential", e, es)
        })
        .map(|cr| credential_pb(&cr.into()))
        .collect();
    Ok(pb::ListCredentialsResponse {
        credentials,
        ..Default::default()
    })
}

pub fn create_credential(
    call: &Call,
    req: pb::CreateCredentialRequest,
) -> ServiceResult<pb::CreateCredentialResponse> {
    let project = call.target_project(req.project.as_deref())?;
    call.set_project(&project);
    call.set_target(format!("credential:{}", req.username));
    call.require(Ent::Project(project.clone()), project_entities(&project))?;
    let r = crate::credentials::CreateCredentialRequest {
        username: req.username,
        password: req.password,
        ssh_authorized_keys: Some(req.ssh_authorized_keys),
    };
    let cred = call
        .manager()
        .create_credential_in(&project, r)
        .map_err(manager_err)?;
    Ok(pb::CreateCredentialResponse {
        credential: credential_pb(&(&cred).into()).into(),
        ..Default::default()
    })
}

/// A credential in the requested (or default) project the caller may see.
fn visible_credential(call: &Call, project: Option<&str>, username: &str) -> ServiceResult<String> {
    let project = call.target_project(project)?;
    call.set_project(&project);
    call.set_target(format!("credential:{}", username));
    let (e, es) = credential_entities(&project, username);
    call.require_visible("readCredential", e, es, "credential")?;
    Ok(project)
}

pub fn get_credential(
    call: &Call,
    req: pb::GetCredentialRequest,
) -> ServiceResult<pb::GetCredentialResponse> {
    let project = visible_credential(call, req.project.as_deref(), &req.username)?;
    let cred = call
        .manager()
        .get_credential_in(&project, &req.username)
        .map_err(manager_err)?;
    Ok(pb::GetCredentialResponse {
        credential: credential_pb(&(&cred).into()).into(),
        ..Default::default()
    })
}

pub fn update_credential(
    call: &Call,
    req: pb::UpdateCredentialRequest,
) -> ServiceResult<pb::UpdateCredentialResponse> {
    let project = visible_credential(call, req.project.as_deref(), &req.username)?;
    let paths: Vec<String> = req
        .update_mask
        .as_option()
        .map(|m| m.paths.clone())
        .unwrap_or_default();
    let mut r = crate::credentials::UpdateCredentialRequest {
        password: None,
        ssh_authorized_keys: None,
    };
    for p in &paths {
        match p.as_str() {
            "password" => r.password = req.password.clone(),
            "ssh_authorized_keys" => r.ssh_authorized_keys = Some(req.ssh_authorized_keys.clone()),
            other => {
                return Err(ServiceError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid",
                    format!("can't update {other}: password or ssh_authorized_keys"),
                ));
            }
        }
    }
    let cred = call
        .manager()
        .update_credential_in(&project, &req.username, r)
        .map_err(manager_err)?;
    Ok(pb::UpdateCredentialResponse {
        credential: credential_pb(&(&cred).into()).into(),
        ..Default::default()
    })
}

pub async fn delete_credential(
    call: &Call,
    req: pb::DeleteCredentialRequest,
) -> ServiceResult<pb::DeleteCredentialResponse> {
    let project = visible_credential(call, req.project.as_deref(), &req.username)?;
    call.manager()
        .delete_credential_in(&project, &req.username)
        .await
        .map_err(manager_err)?;
    Ok(pb::DeleteCredentialResponse::default())
}

// ---- images ---------------------------------------------------------------

pub fn image_catalog(
    call: &Call,
    req: pb::GetImageCatalogRequest,
) -> ServiceResult<pb::GetImageCatalogResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    let items = call
        .manager()
        .image_catalog(arch_of(req.arch.as_known().unwrap_or_default()))
        .into_iter()
        .map(|i| pb::CatalogItem {
            key: i.key,
            distro: i.distro,
            release: i.release,
            arch: arch_pb(i.arch).into(),
            url: i.url,
            downloaded_image_id: i.downloaded_image_id,
            ..Default::default()
        })
        .collect();
    Ok(pb::GetImageCatalogResponse {
        items,
        ..Default::default()
    })
}

pub fn firmware_catalog(
    call: &Call,
    req: pb::GetFirmwareCatalogRequest,
) -> ServiceResult<pb::GetFirmwareCatalogResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    let items = call
        .manager()
        .firmware_catalog(arch_of(req.arch.as_known().unwrap_or_default()))
        .into_iter()
        .map(|i| pb::FirmwareCatalogItem {
            key: i.key,
            name: i.name,
            hypervisor: hypervisor_pb(i.hypervisor).into(),
            arch: arch_pb(i.arch).into(),
            source: i.source.into(),
            url: i.url,
            version: i.version,
            available: Some(i.available),
            hint: i.hint,
            downloaded_image_id: i.downloaded_image_id,
            ..Default::default()
        })
        .collect();
    Ok(pb::GetFirmwareCatalogResponse {
        items,
        ..Default::default()
    })
}

/// What a caller sees of images. Images are shared, but an image a VM
/// owns (a kernel taken from its disk, spec/23-kernel-boot.md §3) goes with
/// that VM's project, and of the VMs and disks an image names, a caller
/// sees only those it may read.
pub(crate) struct ImageScope {
    /// VM id → whether the caller may read it.
    owners: std::collections::HashMap<String, bool>,
    /// Projects whose shared images the caller lists too
    /// (spec/36-image-service.md I3): a project it may read, given in the
    /// request.
    shared_to: Option<String>,
    vm_names: std::collections::HashSet<String>,
    disk_names: std::collections::HashSet<String>,
}

impl ImageScope {
    pub(crate) async fn new(call: &Call) -> Self {
        let mut s = ImageScope {
            owners: Default::default(),
            shared_to: None,
            vm_names: Default::default(),
            disk_names: Default::default(),
        };
        for vm in call.manager().list_vms().await {
            let (e, es) = crate::api::vm_entities(&vm);
            let ok = call.allowed("readVm", e, es);
            if ok {
                s.vm_names.insert(vm.name.clone());
            }
            s.owners.insert(vm.id.clone(), ok);
        }
        for d in call.manager().list_disks() {
            let (e, es) = disk_entities(&d.id, &d.project);
            if call.allowed("readDisk", e, es) {
                s.disk_names.insert(d.name.clone());
            }
        }
        s
    }

    /// `i` as the caller may see it; `None` if it may not see it at all.
    /// An owned image whose VM is gone is left to those who may delete it.
    /// A project image is seen by those who may read it in its project,
    /// and, when it is shared with [`Self::shared_to`], in that listing.
    pub(crate) fn view(&self, call: &Call, mut i: ImageResponse) -> Option<ImageResponse> {
        if let Some(p) = &i.project {
            let shared = self
                .shared_to
                .as_ref()
                .is_some_and(|to| i.shared_with.contains(to));
            let (e, es) = image_entities(&i.id, Some(p), &i.shared_with);
            if !shared && !call.allowed("readProjectImage", e, es) {
                return None;
            }
        }
        if let Some(owner) = &i.owner {
            let ok = match self.owners.get(owner) {
                Some(ok) => *ok,
                None => {
                    let mut es = EntitySet::new();
                    es.image(&i.id, None, &[]);
                    call.allowed("deleteImage", Ent::Image(i.id.clone()), es)
                }
            };
            if !ok {
                return None;
            }
        }
        i.used_by_vms.retain(|n| self.vm_names.contains(n));
        i.linked_disks.retain(|n| self.disk_names.contains(n));
        Some(i)
    }
}

pub async fn list_images(
    call: &Call,
    req: pb::ListImagesRequest,
) -> ServiceResult<pb::ListImagesResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    let mut scope = ImageScope::new(call).await;
    if let Some(p) = req.project.as_deref() {
        scope.shared_to = Some(call.target_project(Some(p))?);
    }
    Ok(pb::ListImagesResponse {
        images: call
            .manager()
            .list_images()
            .await
            .into_iter()
            .filter_map(|i| scope.view(call, i))
            .map(|i| image_pb(&i))
            .collect(),
        ..Default::default()
    })
}

/// Image `id`'s Cedar entity: a cluster image, or a project image in its
/// project and shared with `shared_with` (spec/36-image-service.md §9).
pub(crate) fn image_entities(
    id: &str,
    project: Option<&str>,
    shared_with: &[String],
) -> (Ent, EntitySet) {
    let mut es = EntitySet::new();
    es.image(id, project, shared_with);
    (Ent::Image(id.into()), es)
}

/// The route's action on image `id` (an id, or a cluster image's name).
/// On a project image, reading and deleting are its project's actions
/// (`readProjectImage`, `deleteProjectImage`), and one the caller can't
/// read is not found.
fn require_image(call: &Call, id: &str) -> ServiceResult<()> {
    call.set_target(format!("image:{}", id));
    let record = call.manager().images.get_image(id).ok();
    let Some((i, p)) = record.and_then(|i| i.project.clone().map(|p| (i, p))) else {
        let (e, es) = image_entities(id, None, &[]);
        call.require(e, es)?;
        return Ok(());
    };
    call.set_project(&p);
    let (e, es) = image_entities(&i.id, Some(&p), &i.shared_with);
    call.require_readable("readProjectImage", e.clone(), es.clone(), "image")?;
    let action = match call.action {
        "readImage" => "readProjectImage",
        "deleteImage" => "deleteProjectImage",
        other => other,
    };
    call.require_action(action, e, es, &[])?;
    Ok(())
}

/// `<project>/<name>` with the project named by id or by name, a name
/// being one of `project`'s tenant (names are unique per tenant,
/// spec/19-tenancy.md D24): as images record it, `<project id>/<name>`.
/// Any other key is returned as it is.
fn qualified_image_key(call: &Call, key: &str, project: &str) -> String {
    let Some((p, name)) = key.split_once('/') else {
        return key.to_string();
    };
    let m = call.manager();
    let in_tenant = m.tenant_scope(project);
    let projects = m.projects().list().unwrap_or_default();
    let id = projects
        .iter()
        .find(|x| x.id == p)
        .or_else(|| projects.iter().find(|x| x.name == p && in_tenant(&x.id)))
        .map_or(p, |x| x.id.as_str());
    format!("{id}/{name}")
}

/// Image `key` as a VM or disk of `project` names it, checked for that
/// project (spec/36-image-service.md I2, I3): a cluster image the caller
/// may read, or a project image of that project or shared with it
/// (`useImage`). What it resolved to is what the create must use.
pub(crate) fn image_for(call: &Call, key: &str, project: &str) -> ServiceResult<img::Image> {
    let key = qualified_image_key(call, key, project);
    let i = call
        .manager()
        .images
        .get_image_in(&key, Some(project))
        .map_err(|_| {
            ServiceError::from(crate::api::err(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("image {key} not found"),
            ))
        })?;
    let (e, es) = image_entities(&i.id, i.project.as_deref(), &i.shared_with);
    if i.project.is_none() {
        call.require_action("readImage", e.clone(), es.clone(), &[])?;
    }
    call.require_action(
        "useImage",
        e,
        es,
        &[("project", Ent::Project(project.to_string()))],
    )?;
    Ok(i)
}

/// An image by id or name, as the caller may see it: one it may not see
/// (another project's VM's own kernel) is not found.
pub(crate) async fn visible_image(call: &Call, key: &str) -> ServiceResult<ImageResponse> {
    let i = call.manager().get_image(key).await.map_err(manager_err)?;
    ImageScope::new(call).await.view(call, i).ok_or_else(|| {
        ServiceError::from(crate::api::err(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("image {key} not found"),
        ))
    })
}

/// A VM in `project` may boot kernel image `key`: a kernel another VM owns
/// (taken from its disk) only in that VM's project.
/// `key` is an id [`image_for`] resolved and checked.
pub(crate) async fn require_kernel_for(call: &Call, key: &str, project: &str) -> ServiceResult<()> {
    let i = call.manager().images.get_image(key).map_err(|_| {
        ServiceError::from(crate::api::err(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("image {key} not found"),
        ))
    })?;
    // A VM's own kernel another project's VM has is not found, as when
    // listing (ImageScope).
    if i.owner.is_some() {
        visible_image(call, key).await?;
    }
    if let Some(owner) = &i.owner {
        let same = call
            .manager()
            .get_vm(owner)
            .await
            .is_ok_and(|vm| vm.project == project);
        if !same {
            return Err(crate::api::err(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!("kernel image {key} is a VM's own and boots only VMs of that VM's project"),
            )
            .into());
        }
    }
    Ok(())
}

pub async fn get_image(
    call: &Call,
    req: pb::GetImageRequest,
) -> ServiceResult<pb::GetImageResponse> {
    let id = image_key(call, &req.id, req.project.as_deref());
    require_image(call, &id)?;
    let i = visible_image(call, &id).await?;
    Ok(pb::GetImageResponse {
        image: image_pb(&i).into(),
        ..Default::default()
    })
}

pub async fn pull_image(
    call: &Call,
    req: pb::PullImageRequest,
) -> ServiceResult<pb::PullImageResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    // A kernel copied from host files (spec/23-kernel-boot.md §4.2).
    if req.kernel_path.is_some() || req.initrd_path.is_some() {
        call.require_action("useHostPath", Ent::Host, EntitySet::new(), &[])?;
    }
    let kind = match req.kind.as_known().unwrap_or_default() {
        pb::ImageKind::IMAGE_KIND_DISK => Some(img::ImageKind::Disk),
        pb::ImageKind::IMAGE_KIND_FIRMWARE => Some(img::ImageKind::Firmware),
        pb::ImageKind::IMAGE_KIND_KERNEL => Some(img::ImageKind::Kernel),
        pb::ImageKind::IMAGE_KIND_UNSPECIFIED => None,
    };
    let r = img::PullImageRequest {
        catalog: req.catalog,
        url: req.url,
        sha256: req.sha256,
        name: req.name,
        firmware: req.firmware,
        kind,
        hypervisor: hypervisor_of(req.hypervisor.as_known().unwrap_or_default()),
        vars_url: req.vars_url,
        vars_sha256: req.vars_sha256,
        arch: arch_of(req.arch.as_known().unwrap_or_default()).map(|a| a.as_str().to_string()),
        nodes: req.nodes,
        keep_server_copy: req.keep_server_copy,
        initrd_url: req.initrd_url,
        initrd_sha256: req.initrd_sha256,
        cmdline: req.cmdline,
        kernel_path: req.kernel_path.map(crate::models::expand_tilde),
        initrd_path: req.initrd_path.map(crate::models::expand_tilde),
        kernel_from: req.kernel_from,
        with_kernel: req.with_kernel,
    };
    let (i, created, op) = call
        .manager()
        .pull_image(r, &call.actor())
        .await
        .map_err(manager_err)?;
    call.set_target(format!("image:{}", i.id));
    if let Some((op, new)) = &op {
        super::operation::started(call, op, *new);
    }
    Ok(pb::PullImageResponse {
        image: image_pb(&i).into(),
        created: Some(created),
        operation: op.map(|(o, _)| super::operation::op_pb(&o)).into(),
        ..Default::default()
    })
}

/// `None` once the image is gone; with `wait_secs`, waits for that.
pub async fn delete_image(
    call: &Call,
    req: pb::DeleteImageRequest,
) -> ServiceResult<pb::DeleteImageResponse> {
    let id = image_key(call, &req.id, req.project.as_deref());
    require_image(call, &id)?;
    let m = call.manager();
    // Deleting an image whose pull runs cancels the pull's operation
    // (spec/34-operations.md D29): the request's audit names it.
    if let Some(op) = m.images.get_image(&id).ok().and_then(|i| i.operation) {
        call.detail("operation", serde_json::json!(op));
    }
    let Some(still) = m
        .delete_image(&id, &call.actor())
        .await
        .map_err(manager_err)?
    else {
        return Ok(pb::DeleteImageResponse::default());
    };
    let still = match req.wait_secs {
        None => Some(still),
        Some(secs) => {
            let id = still.id.clone();
            m.wait_gone(
                std::time::Duration::from_secs(u64::from(secs).min(300)),
                || {
                    m.images
                        .get_image(&id)
                        .ok()
                        .map(|i| m.images.image_response(&i, false))
                },
            )
            .await
        }
    };
    Ok(pb::DeleteImageResponse {
        image: still.as_ref().map(image_pb).into(),
        ..Default::default()
    })
}

pub fn retry_image(
    call: &Call,
    req: pb::RetryImageRequest,
) -> ServiceResult<pb::RetryImageResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    let id = image_key(call, &req.id, req.project.as_deref());
    call.set_target(format!("image:{}", id));
    let (i, op) = call
        .manager()
        .retry_image(&id, &call.actor())
        .map_err(manager_err)?;
    if let Some((op, new)) = &op {
        super::operation::started(call, op, *new);
    }
    Ok(pb::RetryImageResponse {
        image: image_pb(&i).into(),
        operation: op.map(|(o, _)| super::operation::op_pb(&o)).into(),
        ..Default::default()
    })
}

pub async fn add_image_copy(
    call: &Call,
    req: pb::AddImageCopyRequest,
) -> ServiceResult<pb::AddImageCopyResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    let id = image_key(call, &req.id, req.project.as_deref());
    call.set_target(format!("image:{}", id));
    let i = call
        .manager()
        .add_image_copy(&id, &req.node)
        .await
        .map_err(manager_err)?;
    Ok(pb::AddImageCopyResponse {
        image: image_pb(&i).into(),
        ..Default::default()
    })
}

pub async fn remove_image_copy(
    call: &Call,
    req: pb::RemoveImageCopyRequest,
) -> ServiceResult<pb::RemoveImageCopyResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    let id = image_key(call, &req.id, req.project.as_deref());
    call.set_target(format!("image:{}", id));
    let i = call
        .manager()
        .remove_image_copy(&id, &req.node)
        .await
        .map_err(manager_err)?;
    Ok(pb::RemoveImageCopyResponse {
        image: image_pb(&i).into(),
        ..Default::default()
    })
}

pub async fn image_events(
    call: &Call,
    req: pb::ListImageEventsRequest,
) -> ServiceResult<pb::ListImageEventsResponse> {
    let id = image_key(call, &req.id, req.project.as_deref());
    require_image(call, &id)?;
    let i = visible_image(call, &id).await?;
    let events = call
        .manager()
        .object_events("image", &i.id)
        .map_err(manager_err)?;
    Ok(pb::ListImageEventsResponse {
        events: events.iter().map(event_pb).collect(),
        ..Default::default()
    })
}

// ---- disks ----------------------------------------------------------------

pub fn list_disks(call: &Call, req: pb::ListDisksRequest) -> ServiceResult<pb::ListDisksResponse> {
    let only = match &req.project {
        Some(p) => Some(call.target_project(Some(p))?),
        None => None,
    };
    let visible = call.visible_projects()?;
    let disks = call
        .manager()
        .list_disks()
        .into_iter()
        .filter(|d| only.as_ref().is_none_or(|p| *p == d.project) && visible.contains(&d.project))
        .filter(|d| {
            let (e, es) = disk_entities(&d.id, &d.project);
            call.allowed("readDisk", e, es)
        })
        .map(|d| disk_pb(&d))
        .collect();
    Ok(pb::ListDisksResponse {
        disks,
        ..Default::default()
    })
}

/// Disk `key` (an id, or a name in the tenants of the projects the caller
/// sees, spec/19-tenancy.md D24) if the caller may see it, else not found.
async fn visible_disk(call: &Call, key: &str) -> ServiceResult<DiskResponse> {
    let not_found = || ServiceError::new(StatusCode::NOT_FOUND, "not_found", "disk not found");
    let visible = call.visible_projects()?;
    let d = call
        .manager()
        .images
        .get_disk_in(key, |p| visible.contains(p))
        .map_err(|e| match e {
            img::ImageError::Ambiguous(m) => {
                ServiceError::new(StatusCode::CONFLICT, "ambiguous", m)
            }
            _ => not_found(),
        })?;
    let d = call
        .manager()
        .get_disk(&d.id)
        .await
        .map_err(|_| not_found())?;
    call.set_project(&d.project);
    call.set_target(format!("disk:{}", d.id));
    let (e, es) = disk_entities(&d.id, &d.project);
    call.require_visible("readDisk", e, es, "disk")?;
    Ok(d)
}

pub async fn get_disk(call: &Call, req: pb::GetDiskRequest) -> ServiceResult<pb::GetDiskResponse> {
    Ok(pb::GetDiskResponse {
        disk: disk_pb(&visible_disk(call, &req.id).await?).into(),
        ..Default::default()
    })
}

/// Where a disk write left the disk (spec/12-reconciliation.md §12.3).
pub enum DiskReply {
    /// Not waited for: the disk as it is now.
    Now(DiskResponse),
    /// Waited for, and it settled.
    Settled(DiskResponse),
    /// Waited for, and the time ran out.
    Pending(DiskResponse),
    Gone,
}

impl DiskReply {
    /// The disk and whether it settled, for an RPC answer.
    pub fn parts(&self) -> (Option<pb::Disk>, Option<bool>) {
        match self {
            DiskReply::Now(d) => (Some(disk_pb(d)), None),
            DiskReply::Settled(d) => (Some(disk_pb(d)), Some(true)),
            DiskReply::Pending(d) => (Some(disk_pb(d)), Some(false)),
            DiskReply::Gone => (None, Some(true)),
        }
    }
}

/// The answer to a disk write: at once, or with `wait` once the disk
/// settled, failed (the error the call would have returned synchronously),
/// or the time ran out.
async fn disk_reply(call: &Call, id: &str, wait: Option<u32>) -> ServiceResult<DiskReply> {
    let m = call.manager();
    let Some(secs) = wait else {
        return Ok(match m.get_disk(id).await {
            Ok(d) => DiskReply::Now(d),
            Err(_) => DiskReply::Gone,
        });
    };
    match m
        .wait_disk(id, std::time::Duration::from_secs(u64::from(secs).min(300)))
        .await
    {
        (_, None) => Ok(DiskReply::Gone),
        (false, Some(d)) => Ok(DiskReply::Pending(d)),
        (true, Some(d)) => {
            let ready = d.conditions.iter().find(|c| c.kind == "Ready").cloned();
            match ready.as_ref().map(|c| c.reason.as_str()) {
                Some("InvalidDisk") | Some("ResizeInvalid") => Err(ServiceError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_disk",
                    ready.map(|c| c.message).unwrap_or_default(),
                )),
                _ if d.phase == img::DiskPhase::Failed || d.phase == img::DiskPhase::Missing => {
                    Err(ServiceError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "image_error",
                        ready.map(|c| c.message).unwrap_or_default(),
                    ))
                }
                _ => Ok(DiskReply::Settled(d)),
            }
        }
    }
}

pub async fn create_disk(call: &Call, req: pb::CreateDiskRequest) -> ServiceResult<DiskReply> {
    let project = call.target_project(req.project.as_deref())?;
    call.set_project(&project);
    call.require(Ent::Project(project.clone()), project_entities(&project))?;
    call.require_admitted(&project)?;
    let mut req = req;
    if let Some(image) = &req.image {
        req.image = Some(image_for(call, image, &project)?.id);
    }
    let datastore = disk_datastore(call, req.datastore.as_deref())?;
    let r = img::CreateDiskRequest {
        name: req.name,
        project: Some(project.clone()),
        size_gib: req.size_gib,
        size_bytes: req.size_bytes,
        image: req.image,
        clone: clone_of(req.clone.as_known().unwrap_or_default()),
        format: format_of(req.format.as_known().unwrap_or_default()),
        extend_root: req.extend_root,
        node: req.node,
        datastore: Some(datastore),
    };
    let quota = call.quota_mode(&project);
    let (disk, over) = call
        .manager()
        .create_disk_in(&project, r, quota)
        .await
        .map_err(manager_err)?;
    call.note_overruns(&over);
    call.set_target(format!("disk:{}", disk.id));
    disk_reply(call, &disk.id, req.wait_secs).await
}

pub async fn resize_disk(call: &Call, req: pb::ResizeDiskRequest) -> ServiceResult<DiskReply> {
    let d = visible_disk(call, &req.id).await?;
    let quota = call.quota_mode(&d.project);
    let r = img::ResizeDiskRequest {
        size_gib: req.size_gib,
        size_bytes: req.size_bytes,
        extend_root: req.extend_root,
    };
    let (disk, over) = call
        .manager()
        .resize_disk_with(&d.id, r, quota)
        .await
        .map_err(manager_err)?;
    call.note_overruns(&over);
    disk_reply(call, &disk.id, req.wait_secs).await
}

/// `POST /disks/{id}/move` (spec/24-storage.md §8.3); the destination must be
/// one the caller may put disks on. With operations on, the move's
/// `move-disk` operation, new or (`false`) the running one a repeated start
/// answers (spec/34-operations.md D25), in the request's audit entry.
pub async fn move_disk(
    call: &Call,
    req: pb::MoveDiskRequest,
) -> ServiceResult<(DiskReply, Option<(crate::operations::Op, bool)>)> {
    let d = visible_disk(call, &req.id).await?;
    let datastore = disk_datastore(call, Some(&req.datastore))?;
    let started = call
        .manager()
        .move_disk(
            &d.id,
            &datastore,
            req.node.as_deref(),
            req.flatten.unwrap_or(false),
            &call.actor(),
        )
        .await
        .map_err(manager_err)?;
    if let Some((op, new)) = &started.operation {
        super::operation::started(call, op, *new);
    }
    Ok((
        disk_reply(call, &d.id, req.wait_secs).await?,
        started.operation,
    ))
}

pub async fn extend_root(call: &Call, req: pb::ExtendRootRequest) -> ServiceResult<DiskReply> {
    let d = visible_disk(call, &req.id).await?;
    let mode = match req.mode.as_known().unwrap_or_default() {
        pb::ExtendMode::EXTEND_MODE_ON_BOOT => img::ExtendMode::OnBoot,
        _ => img::ExtendMode::Offline,
    };
    let disk = call
        .manager()
        .extend_root(&d.id, mode)
        .await
        .map_err(manager_err)?;
    disk_reply(call, &disk.id, req.wait_secs).await
}

/// `None` once the disk is gone (normally at once); the disk while an
/// operation on it finishes first.
pub async fn delete_disk(
    call: &Call,
    req: pb::DeleteDiskRequest,
) -> ServiceResult<Option<DiskResponse>> {
    let d = visible_disk(call, &req.id).await?;
    let purge = req.purge.unwrap_or(false);
    if purge {
        require_purge(call, &d.id, &d.project)?;
    }
    call.manager()
        .delete_disk_purging(&d.id, purge)
        .await
        .map_err(manager_err)?;
    Ok(call.manager().get_disk(&d.id).await.ok())
}

/// May `call` purge disk `id` from its datastore's trash (spec/24-storage.md
/// S46, S47): refused until every server honours it, and without
/// `purgeDisk`.
pub fn require_purge(call: &Call, id: &str, project: &str) -> ServiceResult<()> {
    if !call.manager().disk_purge_supported() {
        return Err(ServiceError::new(
            StatusCode::CONFLICT,
            "conflict",
            format!(
                "not every server of the cluster can purge a disk yet (feature level {})",
                crate::images::DISK_PURGE_FEATURE_LEVEL
            ),
        ));
    }
    let (e, es) = disk_entities(id, project);
    call.require_action("purgeDisk", e, es, &[])?;
    Ok(())
}

/// Give up on a deleted disk's storage (spec/24-storage.md S45). Asked of
/// the datastore, not the disk's project, which the host's administrator
/// may not see: so the disk is named by its id, and one that doesn't exist
/// is said only to who may do this.
pub async fn abandon_disk(
    call: &Call,
    req: pb::AbandonDiskRequest,
) -> ServiceResult<pb::AbandonDiskResponse> {
    let found = call.manager().images.get_disk(&req.id).ok();
    let Some(d) = found.filter(|d| d.id == req.id) else {
        call.require(Ent::Cluster, EntitySet::new())?;
        return Err(ServiceError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "no disk with this id",
        ));
    };
    require_datastore(call, &d.datastore)?;
    call.set_target(format!("disk:{}", d.id));
    let left = call
        .manager()
        .abandon_disk(&d.id)
        .await
        .map_err(manager_err)?;
    Ok(pb::AbandonDiskResponse {
        storage: left,
        datastore_name: call.manager().datastore_name(&d.datastore),
        datastore: d.datastore,
        ..Default::default()
    })
}

pub async fn disk_events(
    call: &Call,
    req: pb::ListDiskEventsRequest,
) -> ServiceResult<pb::ListDiskEventsResponse> {
    let d = visible_disk(call, &req.id).await?;
    let events = call
        .manager()
        .object_events("disk", &d.id)
        .map_err(manager_err)?;
    Ok(pb::ListDiskEventsResponse {
        events: events.iter().map(event_pb).collect(),
        ..Default::default()
    })
}

// ---- datastores (spec/24-storage.md §13) -------------------------------------

/// The datastore a new disk goes to (the one asked for, else the default
/// for disks), which the caller must be allowed to use. Its id.
pub fn disk_datastore(call: &Call, key: Option<&str>) -> ServiceResult<String> {
    use crate::datastore::record;
    let db = call.manager().database();
    let ds = match key {
        Some(k) => record::find(&db, k)
            .map_err(|e| manager_err(e.into()))?
            .ok_or_else(|| {
                ServiceError::new(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    format!("no datastore {k}"),
                )
            })?,
        None => record::default_for_disks(&db).map_err(|e| manager_err(e.into()))?,
    };
    let mut es = EntitySet::new();
    es.datastore(&ds.id);
    call.require_action("useDatastore", Ent::Datastore(ds.id.clone()), es, &[])?;
    Ok(ds.id)
}

pub fn datastore_pb(v: &crate::datastore::manage::DatastoreView) -> pb::Datastore {
    use crate::datastore::record::DriverSpec;
    let d = &v.datastore;
    let (path, node_paths) = d.driver.paths();
    let (driver, topology) = match d.driver {
        DriverSpec::Dir { .. } => (
            pb::DatastoreDriver::DATASTORE_DRIVER_DIR,
            pb::DatastoreTopology::DATASTORE_TOPOLOGY_NODE_LOCAL,
        ),
        DriverSpec::SharedDir { .. } => (
            pb::DatastoreDriver::DATASTORE_DRIVER_SHARED_DIR,
            pb::DatastoreTopology::DATASTORE_TOPOLOGY_SHARED,
        ),
        DriverSpec::Lvm { .. } => (
            pb::DatastoreDriver::DATASTORE_DRIVER_LVM,
            pb::DatastoreTopology::DATASTORE_TOPOLOGY_NODE_LOCAL,
        ),
        DriverSpec::Hyperstor { .. } => (
            pb::DatastoreDriver::DATASTORE_DRIVER_HYPERSTOR,
            pb::DatastoreTopology::DATASTORE_TOPOLOGY_SHARED,
        ),
    };
    let (hyperstor_api, hyperstor_pool, hyperstor_identity, expires, hyperstor_mgmt_url, checked) =
        match &d.driver {
            DriverSpec::Hyperstor {
                api,
                pool,
                identity,
                mgmt_url,
                addresses_checked,
                ..
            } => (
                api.clone(),
                *pool,
                identity
                    .as_ref()
                    .map(|i| i.name.clone())
                    .unwrap_or_default(),
                identity.as_ref().map(|i| i.not_after),
                mgmt_url.clone().unwrap_or_default(),
                *addresses_checked,
            ),
            _ => (Vec::new(), 0, String::new(), None, String::new(), None),
        };
    let (path, volume_group, thin_pool) = match &d.driver {
        DriverSpec::Lvm { vg, thin_pool, .. } => (String::new(), vg.clone(), thin_pool.clone()),
        _ => (path.clone(), String::new(), String::new()),
    };
    pb::Datastore {
        id: d.id.clone(),
        name: d.name.clone(),
        driver: driver.into(),
        topology: topology.into(),
        path,
        volume_group,
        thin_pool,
        node_paths: node_paths.clone().into_iter().collect(),
        nodes: d.nodes.clone(),
        default_for_disks: v.is_default,
        default_for_vms: d.default_for_vms,
        overcommit: d.overcommit,
        builtin: d.is_builtin(),
        created_at: crate::service::common::ts_opt(d.created_at).into(),
        node_status: v
            .rows
            .iter()
            .map(|(n, r)| pb::DatastoreNode {
                node: n.clone(),
                node_name: v.node_names.get(n).cloned(),
                reachable: r.reachable,
                reason: r.reason.clone(),
                message: r.message.clone(),
                path: r.path.clone(),
                total_bytes: r.total_bytes,
                free_bytes: r.free_bytes,
                checked_at: crate::service::common::ts_opt(r.checked_at).into(),
                warnings: r.warnings.clone(),
                image_volumes: r.image_volumes.clone(),
                live_migration: r.live_migration,
                standby_hold: r.standby_hold,
                ..Default::default()
            })
            .collect(),
        disks: v.disks,
        hyperstor_api,
        hyperstor_pool,
        hyperstor_identity,
        hyperstor_identity_expires: crate::service::common::ts_opt(expires.unwrap_or(0)).into(),
        hyperstor_mgmt_url,
        hyperstor_addresses_checked: crate::service::common::ts_opt(checked.unwrap_or(0)).into(),
        ..Default::default()
    }
}

/// A hyperstor datastore's management UI from a request: empty is none.
fn mgmt_url_of(s: &str) -> ServiceResult<Option<String>> {
    if s.trim().is_empty() {
        return Ok(None);
    }
    crate::datastore::record::web_origin(s)
        .map(Some)
        .map_err(|e| {
            ServiceError::new(
                StatusCode::BAD_REQUEST,
                "invalid_datastore",
                format!("hyperstor_mgmt_url: {e}"),
            )
        })
}

/// A hyperstor `host` token for a node (spec/24-storage.md S36).
pub async fn create_host_token(
    call: &Call,
    req: pb::CreateHostTokenRequest,
) -> ServiceResult<pb::CreateHostTokenResponse> {
    let id = call
        .manager()
        .get_datastore(&req.id)
        .map_err(manager_err)?
        .datastore
        .id;
    require_datastore(call, &id)?;
    let t = call
        .manager()
        .create_hyperstor_host_token(&id, &req.node, req.ttl_seconds)
        .await
        .map_err(manager_err)?;
    Ok(pb::CreateHostTokenResponse {
        token: t.token.to_string(),
        node: t.node,
        host_name: t.host_name,
        api_address: t.api_address,
        expires_at: crate::service::common::ts_opt(t.expires_unix).into(),
        command: t.command,
        ..Default::default()
    })
}

fn require_datastore(call: &Call, id: &str) -> ServiceResult<()> {
    let mut es = EntitySet::new();
    es.datastore(id);
    call.set_target(format!("datastore:{id}"));
    call.require(Ent::Datastore(id.into()), es)?;
    Ok(())
}

pub fn list_datastores(
    call: &Call,
    _req: pb::ListDatastoresRequest,
) -> ServiceResult<pb::ListDatastoresResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    Ok(pb::ListDatastoresResponse {
        datastores: call
            .manager()
            .list_datastores()
            .map_err(manager_err)?
            .iter()
            .map(datastore_pb)
            .collect(),
        ..Default::default()
    })
}

pub fn get_datastore(
    call: &Call,
    req: pb::GetDatastoreRequest,
) -> ServiceResult<pb::GetDatastoreResponse> {
    let v = call.manager().get_datastore(&req.id).map_err(manager_err)?;
    require_datastore(call, &v.datastore.id)?;
    Ok(pb::GetDatastoreResponse {
        datastore: datastore_pb(&v).into(),
        ..Default::default()
    })
}

pub async fn create_datastore(
    call: &Call,
    req: pb::CreateDatastoreRequest,
) -> ServiceResult<pb::CreateDatastoreResponse> {
    call.require(Ent::Cluster, EntitySet::new())?;
    let invalid = |m: &str| ServiceError::new(StatusCode::BAD_REQUEST, "invalid_datastore", m);
    let mut hyperstor = None;
    let (shared, lvm) = match req.driver.as_known() {
        Some(pb::DatastoreDriver::DATASTORE_DRIVER_DIR)
        | Some(pb::DatastoreDriver::DATASTORE_DRIVER_UNSPECIFIED) => (false, None),
        Some(pb::DatastoreDriver::DATASTORE_DRIVER_SHARED_DIR) => (true, None),
        Some(pb::DatastoreDriver::DATASTORE_DRIVER_HYPERSTOR) => {
            if req.hyperstor_api.is_empty()
                || req.hyperstor_token.is_empty()
                || req.hyperstor_pool == 0
                || !req.path.is_empty()
            {
                return Err(invalid(
                    "a hyperstor datastore takes hyperstor_api, hyperstor_pool and hyperstor_token, not path",
                ));
            }
            hyperstor = Some(crate::datastore::manage::NewHyperstor {
                api: req.hyperstor_api.clone(),
                pool: req.hyperstor_pool,
                token: zeroize::Zeroizing::new(req.hyperstor_token.clone()),
                mgmt_url: mgmt_url_of(&req.hyperstor_mgmt_url)?,
            });
            (true, None)
        }
        Some(pb::DatastoreDriver::DATASTORE_DRIVER_LVM) => {
            if req.volume_group.is_empty() || req.thin_pool.is_empty() || !req.path.is_empty() {
                return Err(invalid(
                    "an lvm datastore takes volume_group and thin_pool, not path",
                ));
            }
            (
                false,
                Some((req.volume_group.clone(), req.thin_pool.clone())),
            )
        }
        None => return Err(invalid("driver: dir, shared-dir, lvm or hyperstor")),
    };
    let v = call
        .manager()
        .create_datastore(crate::datastore::manage::NewDatastore {
            name: req.name,
            path: req.path,
            node_paths: req.node_paths.into_iter().collect(),
            nodes: req.nodes,
            default_for_disks: req.default_for_disks.unwrap_or(false),
            default_for_vms: req.default_for_vms.unwrap_or(false),
            overcommit: req.overcommit,
            shared,
            lvm,
            hyperstor,
        })
        .await
        .map_err(manager_err)?;
    call.set_target(format!("datastore:{}", v.datastore.id));
    Ok(pb::CreateDatastoreResponse {
        datastore: datastore_pb(&v).into(),
        ..Default::default()
    })
}

pub async fn update_datastore(
    call: &Call,
    req: pb::UpdateDatastoreRequest,
) -> ServiceResult<pb::UpdateDatastoreResponse> {
    let id = call
        .manager()
        .get_datastore(&req.id)
        .map_err(manager_err)?
        .datastore
        .id;
    require_datastore(call, &id)?;
    let paths: Vec<String> = req
        .update_mask
        .as_option()
        .map(|m| m.paths.clone())
        .unwrap_or_default();
    let mut ch = crate::datastore::manage::DatastoreChanges::default();
    for p in &paths {
        match p.as_str() {
            "node_paths" => ch.node_paths = Some(req.node_paths.clone().into_iter().collect()),
            "nodes" => ch.nodes = Some(req.nodes.clone()),
            "default_for_disks" => {
                ch.default_for_disks = Some(req.default_for_disks.unwrap_or(false))
            }
            "default_for_vms" => ch.default_for_vms = Some(req.default_for_vms.unwrap_or(false)),
            "overcommit" => ch.overcommit = Some(req.overcommit.unwrap_or(true)),
            "hyperstor_mgmt_url" => ch.mgmt_url = Some(mgmt_url_of(&req.hyperstor_mgmt_url)?),
            "hyperstor_api" => ch.hyperstor_api = Some(req.hyperstor_api.clone()),
            other => {
                return Err(ServiceError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid",
                    format!(
                        "can't update {other}: node_paths, nodes, default_for_disks, default_for_vms, overcommit, hyperstor_mgmt_url or hyperstor_api"
                    ),
                ));
            }
        }
    }
    let v = call
        .manager()
        .update_datastore(&id, ch)
        .await
        .map_err(manager_err)?;
    Ok(pb::UpdateDatastoreResponse {
        datastore: datastore_pb(&v).into(),
        ..Default::default()
    })
}

pub async fn delete_datastore(
    call: &Call,
    req: pb::DeleteDatastoreRequest,
) -> ServiceResult<pb::DeleteDatastoreResponse> {
    let id = call
        .manager()
        .get_datastore(&req.id)
        .map_err(manager_err)?
        .datastore
        .id;
    require_datastore(call, &id)?;
    call.manager()
        .delete_datastore(&id)
        .await
        .map_err(manager_err)?;
    Ok(pb::DeleteDatastoreResponse::default())
}

/// `POST /images/{id}/publish` (`publishImage`, and reading the project
/// image): a project image as a cluster image (spec/36-image-service.md §4).
pub async fn publish_image(
    call: &Call,
    req: pb::PublishImageRequest,
) -> ServiceResult<pb::PublishImageResponse> {
    let id = image_id_of(call, &req.id, req.project.as_deref())?;
    require_image(call, &id)?;
    let i = call
        .manager()
        .publish_image(&id, req.name.trim())
        .await
        .map_err(manager_err)?;
    Ok(pb::PublishImageResponse {
        image: image_pb(&i).into(),
        ..Default::default()
    })
}

/// Image `key` as [`image_id_of`] resolves it in `project`, or `key` as
/// given when it names no image: the call then answers for an unknown key
/// as it always has.
fn image_key(call: &Call, key: &str, project: Option<&str>) -> String {
    image_id_of(call, key, project).unwrap_or_else(|_| key.to_string())
}

/// Image `key`'s id: an id, a cluster image's name, `<project>/<name>`
/// (the project by id or name), or, with the request's `project`, a bare
/// name of that project's own image (spec/36-image-service.md I2).
fn image_id_of(call: &Call, key: &str, project: Option<&str>) -> ServiceResult<String> {
    call.manager()
        .images
        .get_image(key)
        .or_else(|e| {
            let (p, name) = match key.split_once('/') {
                Some((p, _)) => (Some(p), key),
                None => (project, key),
            };
            p.and_then(|p| call.target_project(Some(p)).ok())
                .and_then(|p| call.manager().images.get_image_in(name, Some(&p)).ok())
                .ok_or(e)
        })
        .map(|i| i.id)
        .map_err(|_| {
            ServiceError::from(crate::api::err(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("image {key} not found"),
            ))
        })
}

pub async fn share_image(
    call: &Call,
    req: pb::ShareImageRequest,
) -> ServiceResult<pb::ShareImageResponse> {
    let id = image_id_of(call, &req.id, req.project.as_deref())?;
    require_image(call, &id)?;
    let targets = req
        .shared_with
        .iter()
        .map(|p| call.target_project(Some(p)))
        .collect::<Result<Vec<_>, _>>()?;
    let i = call
        .manager()
        .share_image(&id, targets)
        .await
        .map_err(manager_err)?;
    Ok(pb::ShareImageResponse {
        image: image_pb(&i).into(),
        ..Default::default()
    })
}

// ---- uploads (spec/36-image-service.md §4, §5) ---------------------------

fn upload_state_pb(u: &img::upload::UploadState) -> pb::GetImageUploadResponse {
    pb::GetImageUploadResponse {
        size_bytes: u.size_bytes,
        received_bytes: u.received_bytes,
        received: u
            .received
            .iter()
            .map(|&(start, end)| pb::ImageUploadRange {
                start,
                end,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

pub async fn create_image_upload(
    call: &Call,
    req: pb::CreateImageUploadRequest,
) -> ServiceResult<pb::CreateImageUploadResponse> {
    // An empty project: the caller's default one.
    let project = call.target_project(Some(req.project.as_str()).filter(|p| !p.is_empty()))?;
    call.set_project(&project);
    call.require(Ent::Project(project.clone()), project_entities(&project))?;
    call.require_admitted(&project)?;
    let arch = arch_of(req.arch.as_known().unwrap_or_default())
        .or_else(img::catalog::Arch::host)
        .unwrap_or(img::catalog::Arch::X86_64);
    let kind = match req.kind.as_known().unwrap_or_default() {
        pb::ImageKind::IMAGE_KIND_KERNEL => img::ImageKind::Kernel,
        pb::ImageKind::IMAGE_KIND_FIRMWARE => img::ImageKind::Firmware,
        pb::ImageKind::IMAGE_KIND_DISK | pb::ImageKind::IMAGE_KIND_UNSPECIFIED => {
            img::ImageKind::Disk
        }
    };
    let new = crate::state::NewUpload {
        name: req.name,
        size_bytes: req.size_bytes,
        sha256: req.sha256,
        arch,
        kind,
        initrd_size_bytes: req.initrd_size_bytes,
        initrd_sha256: req.initrd_sha256,
        cmdline: req.cmdline,
    };
    let quota = call.quota_mode(&project);
    let (i, over) = call
        .manager()
        .create_upload(&project, new, quota)
        .await
        .map_err(manager_err)?;
    call.note_overruns(&over);
    call.set_target(format!("image:{}", i.id));
    Ok(pb::CreateImageUploadResponse {
        image: image_pb(&i).into(),
        max_range_bytes: img::upload::MAX_RANGE,
        ..Default::default()
    })
}

/// The upload `id` names, as the caller may act on it: `createImage` in its
/// project; one it can't read is not found.
fn require_upload(call: &Call, id: &str) -> ServiceResult<img::Image> {
    let not_found = || {
        ServiceError::from(crate::api::err(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("upload {id} not found"),
        ))
    };
    let i = call
        .manager()
        .images
        .get_image(id)
        .map_err(|_| not_found())?;
    let (Some(p), Some(_)) = (i.project.clone(), i.upload.as_ref()) else {
        return Err(not_found());
    };
    call.set_project(&p);
    call.set_target(format!("image:{}", i.id));
    let (e, es) = image_entities(&i.id, Some(&p), &i.shared_with);
    call.require_readable("readProjectImage", e, es, "upload")?;
    call.require(Ent::Project(p.clone()), project_entities(&p))?;
    Ok(i)
}

pub async fn get_image_upload(
    call: &Call,
    req: pb::GetImageUploadRequest,
) -> ServiceResult<pb::GetImageUploadResponse> {
    let i = require_upload(call, &req.id)?;
    let u = call
        .manager()
        .upload_state(&i.id)
        .await
        .map_err(manager_err)?;
    Ok(upload_state_pb(&u))
}

/// A range of an upload (`PUT /images/uploads/{id}`, REST only).
pub async fn upload_image_range(
    call: &Call,
    id: &str,
    offset: u64,
    bytes: axum::body::Bytes,
) -> ServiceResult<pb::GetImageUploadResponse> {
    let i = require_upload(call, id)?;
    let u = call
        .manager()
        .upload_range(&i.id, offset, bytes)
        .await
        .map_err(manager_err)?;
    Ok(upload_state_pb(&u))
}

pub async fn finish_image_upload(
    call: &Call,
    req: pb::FinishImageUploadRequest,
) -> ServiceResult<pb::FinishImageUploadResponse> {
    let i = require_upload(call, &req.id)?;
    let i = call
        .manager()
        .finish_upload(&i.id)
        .await
        .map_err(manager_err)?;
    Ok(pb::FinishImageUploadResponse {
        image: image_pb(&i).into(),
        ..Default::default()
    })
}
