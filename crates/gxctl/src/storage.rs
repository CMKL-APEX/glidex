//! Guest credentials, images and disks (spec/10-images.md, spec/08-credentials.md)
//! on the generated `glidex.storage.v1` clients, over the Connect protocol
//! (spec/18-grpc.md §9.1). Passwords come from hidden prompts and are never
//! shown.

use crate::client::{ApiClient, RpcTransport};
use crate::tenancy::{err, rpc_err, usage};
use crate::{
    chosen_key_files, confirmed, flag_value, flag_values, format_bytes, format_unix_time, has_flag,
    own_public_key_files, prompt, prompt_new_password, prompt_path, read_public_key_files,
    without_yes,
};
use buffa::EnumValue;
use colored::Colorize;
use glidex_api::proto::glidex::common::v1::{Condition, ConditionStatus, Hypervisor};
use glidex_api::proto::glidex::storage::v1::*;
use std::io::{self, Write};
use tabled::{Table, Tabled};

type Source = glidex_api::proto::glidex::storage::v1::__buffa::oneof::image_source::Source;
type Origin = glidex_api::proto::glidex::storage::v1::__buffa::oneof::disk_origin::Origin;

async fn rpc(client: &ApiClient) -> Result<RpcTransport, String> {
    client.rpc_transport().await.map_err(|e| e.message)
}

// ---- guest credentials --------------------------------------------------------

/// The credentials of the selected project (all the caller may see when
/// none is selected).
pub(crate) async fn list_credentials(client: &ApiClient) -> Result<Vec<Credential>, String> {
    let t = rpc(client).await?;
    CredentialServiceClient::new(t.clone(), t.config())
        .list_credentials(ListCredentialsRequest {
            project: client.project(),
            ..Default::default()
        })
        .await
        .map(|r| r.into_owned().credentials)
        .map_err(rpc_err)
}

pub(crate) async fn create_credential(
    client: &ApiClient,
    username: String,
    password: Option<String>,
    ssh_authorized_keys: Vec<String>,
) -> Result<Credential, String> {
    let t = rpc(client).await?;
    CredentialServiceClient::new(t.clone(), t.config())
        .create_credential(CreateCredentialRequest {
            project: client.project(),
            username,
            password,
            ssh_authorized_keys,
            ..Default::default()
        })
        .await
        .map(|r| {
            r.into_owned()
                .credential
                .as_option()
                .cloned()
                .unwrap_or_default()
        })
        .map_err(rpc_err)
}

/// Change the password and/or replace the SSH keys (an empty list clears
/// them); only what is given changes.
pub(crate) async fn update_credential(
    client: &ApiClient,
    username: &str,
    password: Option<String>,
    ssh_authorized_keys: Option<Vec<String>>,
) -> Result<Credential, String> {
    let mut paths = Vec::new();
    if password.is_some() {
        paths.push("password".to_string());
    }
    if ssh_authorized_keys.is_some() {
        paths.push("ssh_authorized_keys".to_string());
    }
    let mask = buffa_types::google::protobuf::FieldMask {
        paths,
        ..Default::default()
    };
    let t = rpc(client).await?;
    CredentialServiceClient::new(t.clone(), t.config())
        .update_credential(UpdateCredentialRequest {
            username: username.to_string(),
            project: client.project(),
            password,
            ssh_authorized_keys: ssh_authorized_keys.unwrap_or_default(),
            update_mask: mask.into(),
            ..Default::default()
        })
        .await
        .map(|r| {
            r.into_owned()
                .credential
                .as_option()
                .cloned()
                .unwrap_or_default()
        })
        .map_err(rpc_err)
}

pub(crate) async fn delete_credential(client: &ApiClient, username: &str) -> Result<(), String> {
    let t = rpc(client).await?;
    CredentialServiceClient::new(t.clone(), t.config())
        .delete_credential(DeleteCredentialRequest {
            username: username.to_string(),
            project: client.project(),
            ..Default::default()
        })
        .await
        .map(|_| ())
        .map_err(rpc_err)
}

#[derive(Tabled)]
struct CredentialRow {
    username: String,
    password: &'static str,
    ssh_keys: usize,
    updated: String,
}

impl From<&Credential> for CredentialRow {
    fn from(c: &Credential) -> Self {
        Self {
            username: c.username.clone(),
            password: if c.has_password == Some(true) {
                "set"
            } else {
                "-"
            },
            ssh_keys: c.ssh_authorized_keys.len(),
            updated: format_unix_time(
                c.updated_at
                    .as_option()
                    .map(|t| t.seconds.max(0) as u64)
                    .unwrap_or(0),
            ),
        }
    }
}

/// `credentials`
pub async fn credentials(client: &ApiClient) {
    match list_credentials(client).await {
        Ok(creds) if creds.is_empty() => println!("No credentials stored."),
        Ok(creds) => {
            let rows: Vec<CredentialRow> = creds.iter().map(CredentialRow::from).collect();
            println!("{}", Table::new(rows));
        }
        Err(e) => err(e),
    }
}

/// `credential-add` (interactive).
pub async fn credential_add(client: &ApiClient) {
    let me = std::env::var("USER").unwrap_or_default();
    let username = if me.is_empty() {
        prompt("Username: ")
    } else {
        let u = prompt(&format!("Username [{}]: ", me));
        if u.is_empty() { me } else { u }
    };
    if username.is_empty() {
        return err("username is required");
    }
    println!(
        "{}",
        "Leave the password empty for SSH-key-only login.".dimmed()
    );
    let password = match prompt_new_password(true) {
        Ok(p) => p,
        Err(e) => return err(e),
    };
    // Offer your own ~/.ssh/*.pub by default.
    let defaults = own_public_key_files();
    let question = if defaults.is_empty() {
        "SSH public key files (optional, comma-separated, e.g. ~/.ssh/id_ed25519.pub): ".to_string()
    } else {
        format!(
            "SSH public key files (comma-separated; 'none' for no keys) [{}]: ",
            defaults.join(", ")
        )
    };
    let keys = match chosen_key_files(&prompt_path(&question), &defaults)
        .map(|s| read_public_key_files(&s))
        .transpose()
    {
        Ok(k) => k.unwrap_or_default(),
        Err(e) => return err(e),
    };
    match create_credential(client, username, password, keys).await {
        Ok(c) => println!(
            "{} {} (password: {}, SSH keys: {})",
            "Credential created:".green(),
            c.username.yellow(),
            if c.has_password == Some(true) {
                "set"
            } else {
                "none"
            },
            c.ssh_authorized_keys.len()
        ),
        Err(e) => err(e),
    }
}

async fn credential_update(
    client: &ApiClient,
    username: &str,
    password: Option<String>,
    keys: Option<Vec<String>>,
) {
    match update_credential(client, username, password, keys).await {
        Ok(c) => {
            println!("{} {}", "Credential updated:".green(), c.username.yellow());
            println!(
                "{} Changes apply to VMs on their first boot only; running or already-provisioned VMs keep their current login.",
                "Note:".dimmed()
            );
        }
        Err(e) => err(e),
    }
}

/// `credential-passwd <user>`
pub async fn credential_passwd(client: &ApiClient, username: Option<&str>) {
    let Some(username) = username else {
        return usage("Usage: credential-passwd <user>");
    };
    match prompt_new_password(false) {
        Ok(password) => credential_update(client, username, password, None).await,
        Err(e) => err(e),
    }
}

/// `credential-keys <user>`
pub async fn credential_keys(client: &ApiClient, username: Option<&str>) {
    let Some(username) = username else {
        return usage("Usage: credential-keys <user>");
    };
    let input = prompt_path("SSH public key files (comma-separated; empty to remove all keys): ");
    match read_public_key_files(&input) {
        Ok(keys) => credential_update(client, username, None, Some(keys)).await,
        Err(e) => err(e),
    }
}

/// `credential-rm <user>`
pub async fn credential_rm(client: &ApiClient, username: Option<&str>) {
    let Some(username) = username else {
        return usage("Usage: credential-rm <user>");
    };
    match delete_credential(client, username).await {
        Ok(()) => println!("{} {}", "Credential deleted:".green(), username),
        Err(e) => err(e),
    }
}

// ---- images -------------------------------------------------------------------

/// All images in the library.
pub(crate) async fn list_images(client: &ApiClient) -> Result<Vec<Image>, String> {
    let t = rpc(client).await?;
    ImageServiceClient::new(t.clone(), t.config())
        .list_images(ListImagesRequest::default())
        .await
        .map(|r| r.into_owned().images)
        .map_err(rpc_err)
}

/// `key` as the server's image calls take it: for a project image named
/// `<name>` in the selected project (`-p`), or `<project>/<name>`, its id.
/// `DeleteImageRequest` has no project, and the server reads a bare name as
/// a cluster image's and `<project>/<name>` only with the project's id
/// (#859). Anything else, or a lookup that fails, is left to the server.
async fn image_key_in_project(
    svc: &ImageServiceClient<RpcTransport>,
    key: &str,
    project: Option<String>,
) -> String {
    let (project, name) = match key.split_once('/') {
        Some((p, n)) => (p.to_string(), n),
        None => match project {
            Some(p) => (p, key),
            None => return key.to_string(),
        },
    };
    let images = svc
        .list_images(ListImagesRequest {
            project: Some(project),
            ..Default::default()
        })
        .await
        .map(|r| r.into_owned().images)
        .unwrap_or_default();
    project_image_id(&images, name).unwrap_or_else(|| key.to_string())
}

/// The id of the one project image called `name` among a project's
/// `images`, if there is exactly one.
fn project_image_id(images: &[Image], name: &str) -> Option<String> {
    let mut found = images
        .iter()
        .filter(|i| i.name == name && i.project.as_deref().is_some_and(|p| !p.is_empty()));
    match (found.next(), found.next()) {
        (Some(i), None) => Some(i.id.clone()),
        _ => None,
    }
}

/// `cloudhypervisor` / `qemu` / `pylon`, as gxctl names hypervisors.
pub(crate) fn hypervisor_name(h: &EnumValue<Hypervisor>) -> &'static str {
    match h.as_known() {
        Some(Hypervisor::HYPERVISOR_CLOUD_HYPERVISOR) => "cloudhypervisor",
        Some(Hypervisor::HYPERVISOR_QEMU) => "qemu",
        Some(Hypervisor::HYPERVISOR_PYLON) => "pylon",
        _ => "",
    }
}

fn parse_hypervisor(s: &str) -> Option<Hypervisor> {
    match s {
        "cloudhypervisor" | "cloud-hypervisor" | "ch" => {
            Some(Hypervisor::HYPERVISOR_CLOUD_HYPERVISOR)
        }
        "qemu" => Some(Hypervisor::HYPERVISOR_QEMU),
        "pylon" => Some(Hypervisor::HYPERVISOR_PYLON),
        _ => None,
    }
}

pub(crate) fn is_firmware(i: &Image) -> bool {
    i.kind.as_known() == Some(ImageKind::IMAGE_KIND_FIRMWARE)
}

pub(crate) fn is_kernel(i: &Image) -> bool {
    i.kind.as_known() == Some(ImageKind::IMAGE_KIND_KERNEL)
}

pub(crate) fn is_ready(i: &Image) -> bool {
    image_state(i) == Some(ImageState::IMAGE_STATE_READY)
}

fn image_state(i: &Image) -> Option<ImageState> {
    i.status.as_option().and_then(|s| s.state.as_known())
}

/// A disk's state in `disk list`. One being deleted keeps its `status` until
/// its storage is gone, which can take a while (spec/24-storage.md S42).
fn disk_state(d: &Disk) -> &str {
    if d.deleting == Some(true) {
        "deleting"
    } else {
        &d.status
    }
}

fn image_status(img: &Image) -> String {
    let st = img.status.as_option().cloned().unwrap_or_default();
    match st.state.as_known() {
        Some(ImageState::IMAGE_STATE_DOWNLOADING) => {
            let got = st.received_bytes;
            match st.total_bytes {
                Some(t) if t > 0 => format!("downloading {:.0}%", got as f64 * 100.0 / t as f64),
                _ => format!("downloading {}", format_bytes(got)),
            }
        }
        Some(ImageState::IMAGE_STATE_FAILED) => format!("failed: {}", st.reason).red().to_string(),
        Some(ImageState::IMAGE_STATE_READY) => "ready".green().to_string(),
        Some(ImageState::IMAGE_STATE_VERIFYING) => "verifying".into(),
        Some(ImageState::IMAGE_STATE_MISSING) => "missing".into(),
        Some(ImageState::IMAGE_STATE_EXTRACTING) => "extracting".into(),
        Some(ImageState::IMAGE_STATE_UPLOADING) => "uploading".into(),
        _ => "?".into(),
    }
}

/// `image …`
pub async fn image(client: &ApiClient, args: &[&str]) {
    let u = "Usage: image catalog | list | pull <catalog-key|url> [--name N] [--sha256 H] [--no-kernel] [--firmware-for <cloudhypervisor|qemu|pylon> [--vars-url U] [--vars-sha256 H]] | pull <url> --kernel [--sha256 H] [--initrd-url U [--initrd-sha256 H]] [--cmdline S] | pull --kernel-path P [--initrd-path P] [--cmdline S] | pull --firmware <key> [--name N] | extract-kernel <image> [--name N] | retry <name|id> [--no-wait] | upload <file> [--name N] [--project P] [--sha256 H] [--arch x86_64|aarch64] [--kernel [--initrd F] [--cmdline S]] [--resume <upload id>] | share <image> [<project>…] | publish <image> --name N | rm <name|id>  (pull waits for the image unless --no-wait)";
    let t = match rpc(client).await {
        Ok(t) => t,
        Err(e) => return err(e),
    };
    let svc = ImageServiceClient::new(t.clone(), t.config());
    match args.first().copied().unwrap_or("list") {
        "catalog" => match svc
            .get_image_catalog(GetImageCatalogRequest::default())
            .await
            .map(|r| r.into_owned())
        {
            Ok(r) => {
                println!("{}", "Cloud images (image pull <key>):".bold());
                for i in &r.items {
                    println!(
                        "  {:<14} {} {}{}",
                        i.key.cyan(),
                        i.distro,
                        i.release,
                        if i.downloaded_image_id.is_none() {
                            String::new()
                        } else {
                            " (downloaded)".green().to_string()
                        }
                    );
                }
                if let Ok(fw) = svc
                    .get_firmware_catalog(GetFirmwareCatalogRequest::default())
                    .await
                    .map(|r| r.into_owned())
                {
                    println!("{}", "UEFI firmware (image pull --firmware <key>):".bold());
                    for i in &fw.items {
                        let note = if i.downloaded_image_id.is_some() {
                            " (downloaded)".green().to_string()
                        } else if let Some(h) = &i.hint {
                            format!(" ({})", h).yellow().to_string()
                        } else {
                            String::new()
                        };
                        println!(
                            "  {:<14} {} [{}] {}{}",
                            i.key.cyan(),
                            i.name,
                            hypervisor_name(&i.hypervisor),
                            i.version,
                            note
                        );
                    }
                }
            }
            Err(e) => err(rpc_err(e)),
        },
        "list" | "ls" => match svc
            .list_images(ListImagesRequest::default())
            .await
            .map(|r| r.into_owned().images)
        {
            Ok(imgs) if imgs.is_empty() => {
                println!("No images. Pull one with 'image pull <key>' (see 'image catalog').")
            }
            Ok(imgs) => {
                for i in &imgs {
                    let from = match i.source.as_option().and_then(|s| s.source.as_ref()) {
                        Some(Source::Catalog(c)) | Some(Source::Firmware(c)) => {
                            format!("{} {}", c.key, c.version)
                        }
                        Some(Source::Url(s)) => s.url.clone(),
                        Some(Source::Host(h)) => h.path.clone(),
                        Some(Source::Extracted(x)) if x.path.is_empty() => "extracting".into(),
                        Some(Source::Extracted(x)) => format!("extracted: {}", x.path),
                        Some(Source::Upload(_)) => "uploaded".into(),
                        Some(Source::Published(p)) => format!("published from {}", p.image_id),
                        None => String::new(),
                    };
                    // A project's own image (spec/36-image-service.md I2, I3).
                    let from = match &i.project {
                        Some(p) if i.shared_with.is_empty() => format!("{from} [project {p}]"),
                        Some(p) => format!(
                            "{from} [project {p}, shared with {}]",
                            i.shared_with.join(", ")
                        ),
                        None => from,
                    };
                    let kind = match hypervisor_name(&i.hypervisor) {
                        h if is_firmware(i) && !h.is_empty() => format!("firmware/{}", h),
                        _ if is_kernel(i) => {
                            match i.kernel.as_option().and_then(|k| k.release.as_deref()) {
                                Some(r) => format!("kernel {r}"),
                                None => "kernel".to_string(),
                            }
                        }
                        _ => "disk".to_string(),
                    };
                    println!(
                        "  {:<20} {:<20} {:<22} {:>9}  {}{}",
                        i.name.cyan(),
                        kind,
                        image_status(i),
                        format_bytes(i.virtual_size_bytes),
                        from.trim(),
                        if i.verified == Some(true) {
                            ""
                        } else {
                            " (unverified)"
                        }
                    );
                }
            }
            Err(e) => err(rpc_err(e)),
        },
        "pull" | "extract-kernel" => {
            let firmware = flag_value(args, "--firmware");
            // A kernel extracted from a disk image (spec/23-kernel-boot.md §10).
            let kernel_from = flag_value(args, "--kernel-from").or_else(|| {
                (args[0] == "extract-kernel")
                    .then(|| args.get(1).copied().filter(|a| !a.starts_with("--")))
                    .flatten()
            });
            // A kernel copied from host files (administrators).
            let kernel_path = flag_value(args, "--kernel-path");
            let Some(what) = firmware
                .or(kernel_from)
                .or(kernel_path)
                .or_else(|| args.get(1).copied().filter(|a| !a.starts_with("--")))
            else {
                return usage(u);
            };
            let mut req = PullImageRequest::default();
            if firmware.is_some() {
                req.firmware = Some(what.into());
            } else if kernel_from.is_some() {
                req.kernel_from = Some(what.into());
            } else if kernel_path.is_some() {
                req.kernel_path = Some(what.into());
                req.initrd_path = flag_value(args, "--initrd-path").map(String::from);
            } else if what.contains("://") {
                req.url = Some(what.into());
            } else {
                req.catalog = Some(what.into());
            }
            if args.contains(&"--kernel") {
                req.kind = ImageKind::IMAGE_KIND_KERNEL.into();
            }
            if req.url.is_some() || req.kernel_path.is_some() {
                req.initrd_url = flag_value(args, "--initrd-url").map(String::from);
                req.initrd_sha256 = flag_value(args, "--initrd-sha256").map(String::from);
                req.cmdline = flag_value(args, "--cmdline").map(String::from);
            }
            if args.contains(&"--no-kernel") {
                req.with_kernel = Some(false);
            }
            // The server extracts a catalog image's kernel unless asked not to.
            let brings_kernel = req.catalog.is_some() && req.with_kernel != Some(false);
            if let Some(h) = flag_value(args, "--firmware-for") {
                let Some(h) = parse_hypervisor(h) else {
                    return err(format!(
                        "unknown hypervisor '{}' (cloudhypervisor, qemu or pylon)",
                        h
                    ));
                };
                req.kind = ImageKind::IMAGE_KIND_FIRMWARE.into();
                req.hypervisor = h.into();
            }
            // A split OVMF build's variable-store template (QEMU).
            req.vars_url = flag_value(args, "--vars-url").map(String::from);
            req.vars_sha256 = flag_value(args, "--vars-sha256").map(String::from);
            req.name = flag_value(args, "--name").map(String::from);
            req.sha256 = flag_value(args, "--sha256").map(String::from);
            let wait = crate::vm::wait_secs(args).is_some();
            let (img, op) = match svc.pull_image(req).await.map(|r| r.into_owned()) {
                Ok(r) => (
                    r.image.as_option().cloned().unwrap_or_default(),
                    r.operation.as_option().map(|o| o.id.clone()),
                ),
                Err(e) => return err(rpc_err(e)),
            };
            // A download that an operation follows (spec/34-operations.md
            // D29): followed through it.
            if let Some(op) = op {
                println!(
                    "{} {} as {} (operation {op})",
                    "Pulling".green(),
                    what,
                    img.name.yellow()
                );
                if wait {
                    follow_pull(client, &img.name, &op).await;
                }
                return;
            }
            if !wait {
                println!(
                    "{} {} as {} (follow it with: image list)",
                    "Pulling".green(),
                    what,
                    img.name.yellow()
                );
                return;
            }
            // Without one (a host file's import, a kernel extraction, an
            // older server): the image's record, as before.
            println!(
                "Pulling {} as {} (Ctrl-C stops watching; the download continues)",
                what,
                img.name.yellow()
            );
            loop {
                match svc
                    .get_image(GetImageRequest {
                        id: img.id.clone(),
                        ..Default::default()
                    })
                    .await
                    .map(|r| r.into_owned())
                {
                    Ok(r) => {
                        let i = r.image.as_option().cloned().unwrap_or_default();
                        let state = image_state(&i);
                        print!("\r  {:<60}", image_status(&i));
                        let _ = io::stdout().flush();
                        if !matches!(
                            state,
                            Some(ImageState::IMAGE_STATE_DOWNLOADING)
                                | Some(ImageState::IMAGE_STATE_VERIFYING)
                                | Some(ImageState::IMAGE_STATE_EXTRACTING)
                        ) {
                            println!();
                            if state == Some(ImageState::IMAGE_STATE_READY) {
                                match i.kernel.as_option() {
                                    Some(k) => println!(
                                        "{} {} ({}{})",
                                        "Kernel ready:".green(),
                                        i.name,
                                        k.release.as_deref().unwrap_or("no release"),
                                        k.cmdline
                                            .as_deref()
                                            .map(|c| format!(", cmdline {c}"))
                                            .unwrap_or_default()
                                    ),
                                    None => println!(
                                        "{} {} ({}, sha256 {})",
                                        "Image ready:".green(),
                                        i.name,
                                        format_bytes(i.virtual_size_bytes),
                                        i.sha256
                                    ),
                                }
                                if brings_kernel {
                                    println!(
                                        "  Its kernel is being extracted as {}-kernel (see 'image list').",
                                        i.name
                                    );
                                }
                            }
                            break;
                        }
                    }
                    Err(e) => {
                        println!();
                        err(rpc_err(e));
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
        "retry" => match args.get(1).filter(|a| !a.starts_with("--")) {
            Some(name) => match svc
                .retry_image(RetryImageRequest {
                    id: name.to_string(),
                    project: client.project(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => match r.operation.as_option().map(|o| o.id.clone()) {
                    Some(op) => {
                        println!("{} {} (operation {op})", "Downloading again:".green(), name);
                        if crate::vm::wait_secs(args).is_some() {
                            let n = r
                                .image
                                .as_option()
                                .map(|i| i.name.clone())
                                .unwrap_or_else(|| name.to_string());
                            follow_pull(client, &n, &op).await;
                        }
                    }
                    None => println!(
                        "{} {} (follow it with: image list)",
                        "Downloading again:".green(),
                        name
                    ),
                },
                Err(e) => err(rpc_err(e)),
            },
            None => usage(u),
        },
        "upload" => upload(client, args, u).await,
        "share" => match args.get(1) {
            Some(name) => match svc
                .share_image(ShareImageRequest {
                    id: name.to_string(),
                    shared_with: args[2..].iter().map(|p| p.to_string()).collect(),
                    project: client.project(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => {
                    let with = r
                        .image
                        .as_option()
                        .map(|i| i.shared_with.join(", "))
                        .unwrap_or_default();
                    if with.is_empty() {
                        println!("{} {} is shared with no project", "Shared:".green(), name);
                    } else {
                        println!("{} {} with {}", "Shared:".green(), name, with);
                    }
                }
                Err(e) => err(rpc_err(e)),
            },
            None => usage(u),
        },
        "publish" => match (
            args.get(1).filter(|a| !a.starts_with("--")),
            flag_value(args, "--name"),
        ) {
            (Some(image), Some(name)) => match svc
                .publish_image(PublishImageRequest {
                    id: image.to_string(),
                    name: name.to_string(),
                    project: client.project(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(_) => println!(
                    "{} {} as cluster image {}",
                    "Published:".green(),
                    image,
                    name
                ),
                Err(e) => err(rpc_err(e)),
            },
            _ => usage(u),
        },
        "rm" | "delete" => match args.get(1) {
            Some(name) => match svc
                .delete_image(DeleteImageRequest {
                    id: image_key_in_project(&svc, name, client.project()).await,
                    wait_secs: Some(60),
                    project: client.project(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) if r.image.is_set() => println!(
                    "{} {} (the control plane finishes it)",
                    "Deleting:".yellow(),
                    name
                ),
                Ok(_) => println!("{} {}", "Image deleted:".green(), name),
                Err(e) => err(rpc_err(e)),
            },
            None => usage(u),
        },
        _ => usage(u),
    }
}

// ---- disks --------------------------------------------------------------------

fn format_name(f: &EnumValue<DiskFormat>) -> &'static str {
    match f.as_known() {
        Some(DiskFormat::DISK_FORMAT_QCOW2) => "qcow2",
        Some(DiskFormat::DISK_FORMAT_RAW) => "raw",
        _ => "",
    }
}

fn clone_name(m: &EnumValue<CloneMode>) -> &'static str {
    match m.as_known() {
        Some(CloneMode::CLONE_MODE_LINKED) => "linked",
        Some(CloneMode::CLONE_MODE_FULL) => "full",
        _ => "",
    }
}

fn table_kind(k: &EnumValue<PartitionTableKind>) -> &'static str {
    match k.as_known() {
        Some(PartitionTableKind::PARTITION_TABLE_KIND_GPT) => "gpt",
        Some(PartitionTableKind::PARTITION_TABLE_KIND_MBR) => "mbr",
        _ => "",
    }
}

/// The `Ready` condition, when it isn't true.
fn not_ready(conditions: &[Condition]) -> Option<&Condition> {
    conditions.iter().find(|c| {
        c.kind == "Ready" && c.status.as_known() != Some(ConditionStatus::CONDITION_STATUS_TRUE)
    })
}

/// A disk after a write the disk controller carries out (spec/
/// 12-reconciliation.md §10.1): its state, and what is still pending.
fn print_disk_result(d: &Disk) {
    println!(
        "  {} {} {} {}",
        if d.name.is_empty() { "?" } else { &d.name }.cyan(),
        format_bytes(d.size_bytes),
        format_name(&d.format),
        d.status
    );
    if let Some(ready) = not_ready(&d.conditions) {
        println!(
            "  {} {}: {}",
            "Not there yet:".yellow(),
            ready.reason,
            ready.message
        );
    }
    for w in &d.warnings {
        println!("  {} {}", "Warning:".yellow(), w);
    }
}

/// The disk of a write's answer; absent when it is gone already.
fn print_written(d: Option<&Disk>, name: &str) {
    match d {
        Some(d) => print_disk_result(d),
        None => println!("  {} is gone", name),
    }
}

/// Follows a disk's move through its `move-disk` operation
/// (`WatchOperation`, spec/34-operations.md D27), printing each change of
/// its phase and progress, to its end: done prints where the disk is;
/// failed or cancelled fail the command, as `op watch` does.
async fn follow_move(client: &ApiClient, id: &str, name: &str, op: &str) {
    let Some(o) = crate::op::follow(client, op, operation_line).await else {
        return;
    };
    match crate::op::state(&o).as_str() {
        "done" => {
            let ds = disk_datastore_name(client, id).await;
            println!("{} {} is on datastore {}", "Moved:".green(), name, ds);
        }
        "cancelled" => {
            println!(
                "{} the move of {}: {}",
                "Cancelled:".yellow(),
                name,
                o.message
            );
            crate::tenancy::set_failed();
        }
        _ => err(format!("the move of {} failed: {}", name, o.message)),
    }
}

/// The name of the datastore disk `id` is on now; its id when that can't
/// be read.
async fn disk_datastore_name(client: &ApiClient, id: &str) -> String {
    let Ok(t) = rpc(client).await else {
        return "?".into();
    };
    let ds = match DiskServiceClient::new(t.clone(), t.config())
        .get_disk(GetDiskRequest {
            id: id.into(),
            ..Default::default()
        })
        .await
    {
        Ok(r) => r.into_owned().disk.as_option().map(|d| d.datastore.clone()),
        Err(_) => None,
    };
    let Some(ds) = ds.filter(|d| !d.is_empty()) else {
        return "?".into();
    };
    datastore_label(&ds, &datastores(&t).await)
}

/// Every datastore, to name them; none when they can't be read.
async fn datastores(t: &RpcTransport) -> Vec<Datastore> {
    DatastoreServiceClient::new(t.clone(), t.config())
        .list_datastores(ListDatastoresRequest::default())
        .await
        .map(|r| r.into_owned().datastores)
        .unwrap_or_default()
}

/// Datastore `id` by its name, from `all`; its id when it isn't there (an
/// older server, or no right to list them). A disk record names `local`,
/// or nothing, for the built-in one.
fn datastore_label(id: &str, all: &[Datastore]) -> String {
    if id.is_empty() {
        return "local".into();
    }
    all.iter()
        .find(|d| d.id == id)
        .map(|d| d.name.clone())
        .unwrap_or_else(|| id.to_string())
}

/// `disk create`'s request, from its arguments: `--node N` binds a disk on
/// a node-local datastore to that node now (spec/24-storage.md §5).
fn create_disk_request(
    name: &str,
    project: Option<String>,
    args: &[&str],
) -> Result<CreateDiskRequest, String> {
    let mut req = CreateDiskRequest {
        name: name.to_string(),
        project,
        image: flag_value(args, "--image").map(String::from),
        datastore: flag_value(args, "--datastore").map(String::from),
        node: flag_value(args, "--node").map(String::from),
        // Making it may wait for its image to download.
        wait_secs: Some(300),
        ..Default::default()
    };
    if let Some(n) = flag_value(args, "--size-gib") {
        req.size_gib = Some(
            n.parse::<u64>()
                .map_err(|_| format!("{} is not a whole number of GiB", n))?,
        );
    }
    if has_flag(args, "--full") {
        req.clone = CloneMode::CLONE_MODE_FULL.into();
    }
    if has_flag(args, "--raw") {
        req.format = DiskFormat::DISK_FORMAT_RAW.into();
    }
    if has_flag(args, "--no-extend") {
        req.extend_root = Some(false);
    }
    Ok(req)
}

/// A `move-disk` or `import-image` operation's line while it runs: its
/// message (the phase, and what it moves or pulls), and the bytes copied of
/// the disk's size (spec/34-operations.md D27), or received of the
/// download's (D29), once there are any; the bytes alone when the size
/// isn't known (a server that didn't say).
fn operation_line(o: &glidex_api::proto::glidex::operation::v1::Operation) -> String {
    let mut l = if o.message.is_empty() {
        o.phase.clone()
    } else {
        o.message.clone()
    };
    if o.unit == "bytes" && o.done > 0 {
        if o.total > 0 {
            l.push_str(&format!(
                " ({} of {})",
                format_bytes(o.done),
                format_bytes(o.total)
            ));
        } else {
            l.push_str(&format!(" ({})", format_bytes(o.done)));
        }
    }
    format!("  {l}")
}

/// Follows a pull through its `import-image` operation (`WatchOperation`,
/// spec/34-operations.md D29), printing each change of its phase and
/// progress, to its end: done prints the image ready (and its kernel's end,
/// for a catalog pull, O11); failed or cancelled fail the command.
async fn follow_pull(client: &ApiClient, name: &str, op: &str) {
    let Some(o) = crate::op::follow(client, op, operation_line).await else {
        return;
    };
    for l in pull_end_lines(name, &o) {
        println!("{l}");
    }
    if crate::op::state(&o) != "done" {
        crate::tenancy::set_failed();
    }
}

/// What a pull's end prints: `Ready: <image>`, and the message when it says
/// more (its kernel); `Cancelled: …` or `Error: …`.
fn pull_end_lines(
    name: &str,
    o: &glidex_api::proto::glidex::operation::v1::Operation,
) -> Vec<String> {
    match crate::op::state(o).as_str() {
        "done" => {
            let mut v = vec![format!("{} {}", "Ready:".green(), name)];
            if !o.message.is_empty() && o.message != format!("{name} is ready") {
                v.push(format!("  {}", o.message));
            }
            v
        }
        "cancelled" => vec![format!(
            "{} the pull of {}: {}",
            "Cancelled:".yellow(),
            name,
            o.message
        )],
        _ => vec![format!(
            "{} the pull of {} failed: {}",
            "Error:".red(),
            name,
            o.message
        )],
    }
}

/// A move without an operation (spec/34-operations.md D30, or an older
/// server): waits up to 300 s for the disk to settle, as the server's wait
/// did before, and prints it.
async fn wait_for_move(svc: &DiskServiceClient<RpcTransport>, name: &str) {
    let t = std::time::Instant::now();
    loop {
        let d = match svc
            .get_disk(GetDiskRequest {
                id: name.to_string(),
                ..Default::default()
            })
            .await
            .map(|r| r.into_owned())
        {
            Ok(r) => r.disk.as_option().cloned(),
            Err(e) => return err(rpc_err(e)),
        };
        let Some(d) = d else {
            return println!("  {} is gone", name);
        };
        if d.moving_to.is_none() {
            println!("{}", "Disk moved:".green());
            return print_disk_result(&d);
        }
        if t.elapsed() >= std::time::Duration::from_secs(300) {
            return println!(
                "{} {} is still moving (watch it with 'disk show {}')",
                "Moving:".yellow(),
                name,
                name
            );
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// `disk move --cancel <disk>`: cancels the disk's move through its
/// operation (spec/34-operations.md D26), as `op cancel` does.
async fn cancel_move(client: &ApiClient, svc: &DiskServiceClient<RpcTransport>, name: &str) {
    let d = match svc
        .get_disk(GetDiskRequest {
            id: name.to_string(),
            ..Default::default()
        })
        .await
        .map(|r| r.into_owned())
    {
        Ok(r) => r.disk.as_option().cloned().unwrap_or_default(),
        Err(e) => return err(rpc_err(e)),
    };
    let op = match cancel_target(&d, name) {
        Ok(op) => op,
        Err(e) => return err(e),
    };
    match crate::op::cancel(client, &op).await {
        Ok(o) => println!("{}", cancel_move_line(name, &o)),
        Err(e) => err(e),
    }
}

/// An old copy a move left, which isn't removed yet, and why.
fn old_copy_line(l: &LeftBehind, datastore: &str) -> String {
    let node = l
        .node
        .as_ref()
        .map(|n| format!(" on node {n}"))
        .unwrap_or_default();
    match &l.reason {
        Some(why) => format!("old copy on datastore {datastore}{node} not removed yet: {why}"),
        None => format!("old copy on datastore {datastore}{node} being removed"),
    }
}

/// The operation a `disk move --cancel` cancels: the disk's move's.
fn cancel_target(d: &Disk, name: &str) -> Result<String, String> {
    match (&d.operation, &d.moving_to) {
        (Some(op), _) => Ok(op.clone()),
        (None, Some(_)) => Err(format!(
            "disk {name}'s move has no operation (started before the upgrade, or its node runs the release before), so it can't be cancelled"
        )),
        (None, None) => Err(format!("disk {name} isn't moving")),
    }
}

/// What a move's cancel did: asked, or too late, the move ended.
fn cancel_move_line(name: &str, o: &glidex_api::proto::glidex::operation::v1::Operation) -> String {
    match crate::op::state(o).as_str() {
        "running" => format!(
            "{} {}: its copy stops, unless it is in place already (operation {}; watch it with 'op watch {}')",
            "Cancelling:".yellow(),
            name,
            o.id,
            o.id
        ),
        s => format!(
            "{} {}: its move has ended, {s} (operation {})",
            "Not cancelled:".yellow(),
            name,
            o.id
        ),
    }
}

/// `disk …`
pub async fn disk(client: &ApiClient, args: &[&str]) {
    let u = "Usage: disk list | show <disk> | create <name> [--size-gib N] [--image I] [--full] [--raw] [--no-extend] [--datastore D] [--node N] | resize <disk> <GiB> [--no-extend] | move <disk> --datastore D [--node N] [--flatten] [--no-wait] | move --cancel <disk> | extend-root <disk> [--on-boot] | rm <disk> [--purge] [--yes] | rm --leave-storage <disk id> [--yes]";
    let gib = |s: &str| {
        s.parse::<u64>()
            .map_err(|_| format!("{} is not a whole number of GiB", s))
    };
    let t = match rpc(client).await {
        Ok(t) => t,
        Err(e) => return err(e),
    };
    let svc = DiskServiceClient::new(t.clone(), t.config());
    match args.first().copied().unwrap_or("list") {
        "list" | "ls" => match svc
            .list_disks(ListDisksRequest {
                project: client.project(),
                ..Default::default()
            })
            .await
            .map(|r| r.into_owned().disks)
        {
            Ok(disks) if disks.is_empty() => println!("No disks."),
            Ok(disks) => {
                let vms = client.list_vms().await.unwrap_or_default();
                for d in &disks {
                    let vm = d.attached_to.as_deref().map(|id| {
                        vms.iter()
                            .find(|v| v.id == id)
                            .map(|v| v.name.clone())
                            .unwrap_or_else(|| id.to_string())
                    });
                    let origin = match d.origin.as_option().and_then(|o| o.origin.as_ref()) {
                        Some(Origin::Image(i)) => format!("image ({})", clone_name(&i.mode)),
                        Some(Origin::Fork(_)) => "fork".to_string(),
                        _ => "blank".to_string(),
                    };
                    println!(
                        "  {:<20} {:>9} {:<6} {:<14} {:<8} {}",
                        d.name.cyan(),
                        format_bytes(d.size_bytes),
                        format_name(&d.format),
                        origin,
                        disk_state(d),
                        vm.map(|v| format!("→ {}", v)).unwrap_or_default()
                    );
                }
            }
            Err(e) => err(rpc_err(e)),
        },
        "show" | "get" => match args.get(1) {
            Some(name) => match svc
                .get_disk(GetDiskRequest {
                    id: name.to_string(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => {
                    let d = r.disk.as_option().cloned().unwrap_or_default();
                    print_disk_result(&d);
                    let all = datastores(&t).await;
                    println!("  datastore: {}", datastore_label(&d.datastore, &all));
                    if let Some(to) = &d.moving_to {
                        println!("  moving to datastore: {}", datastore_label(to, &all));
                    }
                    for l in &d.left_behind {
                        println!(
                            "  {}",
                            old_copy_line(l, &datastore_label(&l.datastore, &all))
                        );
                    }
                    println!("  path: {}", d.path);
                    if let Some(b) = d.info.as_option().and_then(|i| i.backing_filename.as_ref()) {
                        println!("  backing file: {}", b);
                    }
                    if d.pending_growpart == Some(true) {
                        println!("  root partition grows on next boot");
                    }
                    match d.partition_table.as_option() {
                        Some(t) => {
                            println!("  partitions ({}):", table_kind(&t.kind));
                            for p in &t.partitions {
                                println!(
                                    "    {} start {:>9} size {:>9} {}{}",
                                    p.number,
                                    format_bytes(p.start_bytes),
                                    format_bytes(p.size_bytes),
                                    p.r#type,
                                    if p.is_root == Some(true) {
                                        " (root)"
                                    } else {
                                        ""
                                    }
                                );
                            }
                            println!("  free at end: {}", format_bytes(t.free_tail_bytes));
                        }
                        None => println!("  no partition table"),
                    }
                }
                Err(e) => err(rpc_err(e)),
            },
            None => usage(u),
        },
        "create" => {
            let Some(name) = args.get(1).filter(|a| !a.starts_with("--")) else {
                return usage(u);
            };
            let req = match create_disk_request(name, client.project(), args) {
                Ok(r) => r,
                Err(e) => return err(e),
            };
            match svc.create_disk(req).await.map(|r| r.into_owned()) {
                Ok(r) => {
                    println!("{}", "Disk created:".green());
                    print_written(r.disk.as_option(), name);
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "move" if has_flag(args, "--cancel") => {
            match args[1..].iter().find(|a| !a.starts_with("--")) {
                Some(name) => cancel_move(client, &svc, name).await,
                None => usage(u),
            }
        }
        "move" => {
            let (Some(name), Some(ds)) = (
                args.get(1).filter(|a| !a.starts_with("--")),
                flag_value(args, "--datastore"),
            ) else {
                return usage(u);
            };
            let wait = crate::vm::wait_secs(args).is_some();
            let req = MoveDiskRequest {
                id: name.to_string(),
                datastore: ds.to_string(),
                node: flag_value(args, "--node").map(String::from),
                flatten: has_flag(args, "--flatten").then_some(true),
                // Answered at once: the move is followed through its
                // operation (spec/34-operations.md D27), or below.
                wait_secs: None,
                ..Default::default()
            };
            let r = match svc.move_disk(req).await.map(|r| r.into_owned()) {
                Ok(r) => r,
                Err(e) => return err(rpc_err(e)),
            };
            let disk = r.disk.as_option().cloned().unwrap_or_default();
            match r.operation.as_option().map(|o| o.id.clone()) {
                Some(op) => {
                    println!(
                        "{} {} to datastore {} (operation {op})",
                        "Moving:".green(),
                        name,
                        ds
                    );
                    if wait {
                        follow_move(client, &disk.id, name, &op).await;
                    }
                }
                // Without one (an older server, or a mover of the release
                // before, D30): its record, as before.
                None if wait => wait_for_move(&svc, name).await,
                None => println!(
                    "{} {} to datastore {} (watch it with 'disk show {}')",
                    "Moving:".green(),
                    name,
                    ds,
                    name
                ),
            }
        }
        "resize" => match (args.get(1), args.get(2)) {
            (Some(name), Some(size)) => {
                let size = match gib(size) {
                    Ok(n) => n,
                    Err(e) => return err(e),
                };
                let req = ResizeDiskRequest {
                    id: name.to_string(),
                    size_gib: Some(size),
                    extend_root: has_flag(args, "--no-extend").then_some(false),
                    wait_secs: Some(120),
                    ..Default::default()
                };
                match svc.resize_disk(req).await.map(|r| r.into_owned()) {
                    Ok(r) => {
                        println!("{}", "Disk resize:".green());
                        print_written(r.disk.as_option(), name);
                    }
                    Err(e) => err(rpc_err(e)),
                }
            }
            _ => usage(u),
        },
        "extend-root" => match args.get(1) {
            Some(name) => {
                let mode = if has_flag(args, "--on-boot") {
                    ExtendMode::EXTEND_MODE_ON_BOOT
                } else {
                    ExtendMode::EXTEND_MODE_OFFLINE
                };
                let req = ExtendRootRequest {
                    id: name.to_string(),
                    mode: mode.into(),
                    wait_secs: Some(120),
                    ..Default::default()
                };
                match svc.extend_root(req).await.map(|r| r.into_owned()) {
                    Ok(r) => print_written(r.disk.as_option(), name),
                    Err(e) => err(rpc_err(e)),
                }
            }
            None => usage(u),
        },
        "rm" | "delete" => match without_yes(&args[1..])
            .iter()
            .find(|a| **a != "--leave-storage" && **a != "--purge")
        {
            Some(id) if has_flag(args, "--leave-storage") => {
                let q = format!(
                    "Forget deleted disk {id} and leave its file or volume behind? [y/N]: "
                );
                if !confirmed(args, &q) {
                    println!("Cancelled");
                    return;
                }
                let req = AbandonDiskRequest {
                    id: id.to_string(),
                    ..Default::default()
                };
                match svc.abandon_disk(req).await.map(|r| r.into_owned()) {
                    Ok(r) => println!(
                        "{} {}\nLeft on datastore {}, to be removed by hand: {}",
                        "Disk forgotten:".yellow(),
                        id,
                        r.datastore_name,
                        r.storage
                    ),
                    Err(e) => err(rpc_err(e)),
                }
            }
            Some(name) => {
                // Skips the datastore's trash, for good (spec/24-storage.md S46).
                let purge = has_flag(args, "--purge");
                let q = if purge {
                    format!(
                        "Delete disk {} and its data for good, skipping the datastore's trash? [y/N]: ",
                        name
                    )
                } else {
                    format!("Delete disk {} and its data? [y/N]: ", name)
                };
                if !confirmed(args, &q) {
                    println!("Cancelled");
                    return;
                }
                match svc
                    .delete_disk(DeleteDiskRequest {
                        id: name.to_string(),
                        purge: purge.then_some(true),
                        ..Default::default()
                    })
                    .await
                    .map(|r| r.into_owned())
                {
                    Ok(r) if r.disk.is_set() => {
                        // Why it is still there, when its storage couldn't
                        // be removed (spec/24-storage.md S42).
                        let why = r.disk.as_option().and_then(|d| {
                            d.conditions
                                .iter()
                                .find(|c| c.kind == "Ready" && c.reason == "DeleteFailed")
                                .map(|c| format!("{}; it is tried again until it can", c.message))
                        });
                        println!(
                            "{} {} ({})",
                            "Deleting:".green(),
                            name,
                            why.as_deref()
                                .unwrap_or("once the operation on it finishes")
                        )
                    }
                    Ok(_) => println!("{} {}", "Disk deleted:".green(), name),
                    Err(e) => err(rpc_err(e)),
                }
            }
            None => usage(u),
        },
        _ => usage(u),
    }
}

// ---- datastores (spec/24-storage.md §13) -------------------------------------

const DATASTORE_USAGE: &str = "Usage: datastore list | show <datastore> | create <name> (--path P [--shared] | --lvm VG/POOL | --hyperstor API[,API...] --pool N --token-file F [--mgmt-url URL]) [--node-path NODE=P]... [--nodes N,M] [--default] [--vm-folders] [--no-overcommit] | set <datastore> [--node-path NODE=P]... [--nodes N,M | --all-nodes] [--default | --no-default] [--vm-folders | --no-vm-folders] [--overcommit | --no-overcommit] [--mgmt-url URL] [--hyperstor API[,API...]] | rm <datastore> | host-token <datastore> --node NODE [--ttl SECS]";

/// `--node-path NODE=PATH`, repeated.
fn node_paths(args: &[&str]) -> Result<Vec<(String, String)>, String> {
    flag_values(args, "--node-path")
        .into_iter()
        .map(|v| {
            v.split_once('=')
                .map(|(n, p)| (n.to_string(), p.to_string()))
                .ok_or_else(|| format!("--node-path {v}: give NODE=PATH"))
        })
        .collect()
}

fn node_list(v: &str) -> Vec<String> {
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// `n of m nodes reach it`, and the most free space any of them has.
fn reach(d: &Datastore) -> (String, String) {
    let ok: Vec<&DatastoreNode> = d.node_status.iter().filter(|r| r.reachable).collect();
    let free = ok.iter().map(|r| r.free_bytes).max();
    (
        format!("{}/{}", ok.len(), d.node_status.len()),
        free.map(format_bytes).unwrap_or_else(|| "-".into()),
    )
}

fn print_datastore(d: &Datastore) {
    println!(
        "{}{}{}",
        d.name.cyan().bold(),
        if d.builtin { " (built in)" } else { "" },
        if d.default_for_disks {
            " (default for disks)".green().to_string()
        } else {
            String::new()
        }
    );
    if d.default_for_vms {
        println!("  new VMs' folders go here");
    }
    println!("  id: {}", d.id);
    // A shared filesystem; a hyperstor datastore says what it is below.
    if d.topology.as_known() == Some(DatastoreTopology::DATASTORE_TOPOLOGY_SHARED)
        && d.driver.as_known() != Some(DatastoreDriver::DATASTORE_DRIVER_HYPERSTOR)
    {
        println!("  shared: the same files from every node (one mount)");
    }
    if d.driver.as_known() == Some(DatastoreDriver::DATASTORE_DRIVER_HYPERSTOR) {
        println!(
            "  hyperstor: cluster API {}, pool {}, map service {}",
            d.hyperstor_api.join(", "),
            d.hyperstor_pool,
            d.path
        );
        if let Some(t) = d.hyperstor_addresses_checked.as_option() {
            println!(
                "  addresses checked with its members: {}",
                format_unix_time(t.seconds.max(0) as u64)
            );
        }
        if !d.hyperstor_mgmt_url.is_empty() {
            println!("  manage cluster: {}", d.hyperstor_mgmt_url);
        }
        if !d.hyperstor_identity.is_empty() {
            println!(
                "  identity: {}{}",
                d.hyperstor_identity,
                d.hyperstor_identity_expires
                    .as_option()
                    .map(|t| format!(
                        " (certificate until {})",
                        format_unix_time(t.seconds.max(0) as u64)
                    ))
                    .unwrap_or_default()
            );
        }
    } else if d.driver.as_known() == Some(DatastoreDriver::DATASTORE_DRIVER_LVM) {
        println!(
            "  lvm: volume group {}, thin pool {}",
            d.volume_group, d.thin_pool
        );
        let mut nv: Vec<_> = d.node_paths.iter().collect();
        nv.sort();
        for (n, vg) in nv {
            println!("  volume group on {n}: {vg}");
        }
    } else if !d.builtin {
        println!("  path: {}", d.path);
        let mut np: Vec<_> = d.node_paths.iter().collect();
        np.sort();
        for (n, p) in np {
            println!("  path on {n}: {p}");
        }
    }
    if !d.builtin {
        println!(
            "  nodes: {}",
            if d.nodes.is_empty() {
                "all".to_string()
            } else {
                d.nodes.join(", ")
            }
        );
    }
    println!(
        "  overcommit: {}",
        if d.overcommit { "yes (thin)" } else { "no" }
    );
    println!("  disks: {}", d.disks);
    for r in &d.node_status {
        let who = r.node_name.clone().unwrap_or_else(|| r.node.clone());
        if r.reachable {
            println!(
                "  {} {}: {} free of {} at {}",
                "ok".green(),
                who,
                format_bytes(r.free_bytes),
                format_bytes(r.total_bytes),
                r.path
            );
            for w in &r.warnings {
                println!("    {} {w}", "warning:".yellow());
            }
            if !r.image_volumes.is_empty() {
                println!("    image volumes: {}", r.image_volumes.join(", "));
            }
        } else {
            println!(
                "  {} {}: {} {}",
                "unreachable".red(),
                who,
                r.reason,
                r.message
            );
        }
    }
}

pub async fn datastore(client: &ApiClient, args: &[&str]) {
    let u = DATASTORE_USAGE;
    let t = match rpc(client).await {
        Ok(t) => t,
        Err(e) => return err(e),
    };
    let svc = DatastoreServiceClient::new(t.clone(), t.config());
    match args.first().copied().unwrap_or("list") {
        "list" | "ls" => match svc
            .list_datastores(ListDatastoresRequest::default())
            .await
            .map(|r| r.into_owned().datastores)
        {
            Ok(all) => {
                #[derive(Tabled)]
                struct Row {
                    #[tabled(rename = "NAME")]
                    name: String,
                    #[tabled(rename = "DEFAULT")]
                    default: String,
                    #[tabled(rename = "NODES OK")]
                    nodes: String,
                    #[tabled(rename = "FREE")]
                    free: String,
                    #[tabled(rename = "DISKS")]
                    disks: u32,
                    #[tabled(rename = "PATH")]
                    path: String,
                }
                let rows: Vec<Row> = all
                    .iter()
                    .map(|d| {
                        let (nodes, free) = reach(d);
                        Row {
                            name: d.name.clone(),
                            default: if d.default_for_disks {
                                "*".into()
                            } else {
                                String::new()
                            },
                            nodes,
                            free,
                            disks: d.disks,
                            path: if d.builtin {
                                "(each node's disk directory)".into()
                            } else {
                                d.path.clone()
                            },
                        }
                    })
                    .collect();
                println!("{}", Table::new(rows));
            }
            Err(e) => err(rpc_err(e)),
        },
        "show" | "get" => match args.get(1) {
            Some(key) => match svc
                .get_datastore(GetDatastoreRequest {
                    id: key.to_string(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => print_datastore(&r.datastore.as_option().cloned().unwrap_or_default()),
                Err(e) => err(rpc_err(e)),
            },
            None => usage(u),
        },
        "create" => {
            let name = args.get(1).filter(|a| !a.starts_with("--"));
            // `--lvm VG/POOL` instead of `--path` (spec/24-storage.md §11.1).
            let lvm = flag_value(args, "--lvm").map(|v| v.split_once('/'));
            // `--hyperstor API,… --pool N --token-file F` (§11.2): glidex
            // enrolls with the token, which is never stored.
            let hyperstor = flag_value(args, "--hyperstor").map(node_list);
            let (Some(name), Some(path)) = (
                name,
                flag_value(args, "--path")
                    .or(lvm.map(|_| ""))
                    .or(hyperstor.as_ref().map(|_| "")),
            ) else {
                return usage(u);
            };
            let (hyperstor_api, hyperstor_pool, hyperstor_token) = match &hyperstor {
                None => (Vec::new(), 0, String::new()),
                Some(api) => {
                    let Some(pool) = flag_value(args, "--pool").and_then(|p| p.parse::<u32>().ok())
                    else {
                        return err("--hyperstor: --pool N names the hyperstor pool (hsctl pools)");
                    };
                    let Some(file) = flag_value(args, "--token-file") else {
                        return err(
                            "--hyperstor: --token-file F holds a token from hsctl token create --role mgmt --name NAME",
                        );
                    };
                    match std::fs::read_to_string(file) {
                        Ok(t) => (api.clone(), pool, t.trim().to_string()),
                        Err(e) => return err(format!("{file}: {e}")),
                    }
                }
            };
            let (volume_group, thin_pool) = match lvm {
                Some(Some((vg, pool))) => (vg.to_string(), pool.to_string()),
                Some(None) => return err("--lvm VG/POOL: name the volume group and its thin pool"),
                None => (String::new(), String::new()),
            };
            let node_paths = match node_paths(args) {
                Ok(p) => p,
                Err(e) => return err(e),
            };
            let req = CreateDatastoreRequest {
                name: name.to_string(),
                driver: if hyperstor.is_some() {
                    DatastoreDriver::DATASTORE_DRIVER_HYPERSTOR
                } else if lvm.is_some() {
                    DatastoreDriver::DATASTORE_DRIVER_LVM
                } else if has_flag(args, "--shared") {
                    DatastoreDriver::DATASTORE_DRIVER_SHARED_DIR
                } else {
                    DatastoreDriver::DATASTORE_DRIVER_DIR
                }
                .into(),
                path: path.to_string(),
                volume_group,
                thin_pool,
                hyperstor_api,
                hyperstor_pool,
                hyperstor_token,
                // Its management UI, linked from the datastore (S33).
                hyperstor_mgmt_url: flag_value(args, "--mgmt-url")
                    .unwrap_or_default()
                    .to_string(),
                node_paths: node_paths.into_iter().collect(),
                nodes: flag_value(args, "--nodes")
                    .map(node_list)
                    .unwrap_or_default(),
                default_for_disks: has_flag(args, "--default").then_some(true),
                default_for_vms: has_flag(args, "--vm-folders").then_some(true),
                overcommit: has_flag(args, "--no-overcommit").then_some(false),
                ..Default::default()
            };
            match svc.create_datastore(req).await.map(|r| r.into_owned()) {
                Ok(r) => {
                    println!("{}", "Datastore created:".green());
                    print_datastore(&r.datastore.as_option().cloned().unwrap_or_default());
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "set" => {
            let Some(key) = args.get(1).filter(|a| !a.starts_with("--")) else {
                return usage(u);
            };
            let mut req = UpdateDatastoreRequest {
                id: key.to_string(),
                ..Default::default()
            };
            let mut mask = Vec::new();
            if !flag_values(args, "--node-path").is_empty() {
                match node_paths(args) {
                    Ok(p) => req.node_paths = p.into_iter().collect(),
                    Err(e) => return err(e),
                }
                mask.push("node_paths");
            }
            if let Some(n) = flag_value(args, "--nodes") {
                req.nodes = node_list(n);
                mask.push("nodes");
            } else if has_flag(args, "--all-nodes") {
                mask.push("nodes");
            }
            for (on, off, field) in [
                ("--default", "--no-default", "default_for_disks"),
                ("--vm-folders", "--no-vm-folders", "default_for_vms"),
                ("--overcommit", "--no-overcommit", "overcommit"),
            ] {
                let v = if has_flag(args, on) {
                    Some(true)
                } else if has_flag(args, off) {
                    Some(false)
                } else {
                    continue;
                };
                match field {
                    "default_for_disks" => req.default_for_disks = v,
                    "default_for_vms" => req.default_for_vms = v,
                    _ => req.overcommit = v,
                }
                mask.push(field);
            }
            // `--mgmt-url ""` clears it.
            if let Some(v) = flag_value(args, "--mgmt-url") {
                req.hyperstor_mgmt_url = v.to_string();
                mask.push("hyperstor_mgmt_url");
            }
            // When its members have moved: checked against the cluster.
            if let Some(v) = flag_value(args, "--hyperstor") {
                req.hyperstor_api = v
                    .split(',')
                    .map(str::trim)
                    .filter(|a| !a.is_empty())
                    .map(String::from)
                    .collect();
                mask.push("hyperstor_api");
            }
            if mask.is_empty() {
                return usage(u);
            }
            req.update_mask = buffa_types::google::protobuf::FieldMask {
                paths: mask.into_iter().map(String::from).collect(),
                ..Default::default()
            }
            .into();
            match svc.update_datastore(req).await.map(|r| r.into_owned()) {
                Ok(r) => print_datastore(&r.datastore.as_option().cloned().unwrap_or_default()),
                Err(e) => err(rpc_err(e)),
            }
        }
        "rm" | "delete" => match args.get(1) {
            Some(key) => match svc
                .delete_datastore(DeleteDatastoreRequest {
                    id: key.to_string(),
                    ..Default::default()
                })
                .await
            {
                Ok(_) => println!("{} {}", "Datastore deleted:".green(), key),
                Err(e) => err(rpc_err(e)),
            },
            None => usage(u),
        },
        // A hyperstor host token (spec/24-storage.md S36): the token alone
        // on standard output, for `> host.token`; the rest on standard error.
        "host-token" => {
            let (Some(key), Some(node)) = (args.get(1), flag_value(args, "--node")) else {
                return usage(u);
            };
            let ttl_seconds = match flag_value(args, "--ttl").map(str::parse::<u32>) {
                None => 0,
                Some(Ok(t)) => t,
                Some(Err(_)) => return err("--ttl takes seconds".to_string()),
            };
            match svc
                .create_host_token(CreateHostTokenRequest {
                    id: key.to_string(),
                    node: node.to_string(),
                    ttl_seconds,
                    ..Default::default()
                })
                .await
            {
                Ok(r) => {
                    let r = r.into_owned();
                    println!("{}", r.token);
                    eprintln!(
                        "{} for {} (host name {}), single use{}",
                        "hyperstor host token".green(),
                        r.node,
                        r.host_name,
                        r.expires_at
                            .as_option()
                            .map(|t| format!(
                                ", until {}",
                                format_unix_time(t.seconds.max(0) as u64)
                            ))
                            .unwrap_or_default()
                    );
                    eprintln!("On {}, with the token in host.token:", r.node);
                    eprintln!("  {}", r.command);
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        _ => usage(u),
    }
}

#[cfg(test)]
mod datastore_tests {
    use super::*;

    /// `disk show` names a disk's datastore by its name (a hyperstor
    /// datastore's id is a UUID), its id when the list doesn't have it.
    #[test]
    fn a_disks_datastore_is_shown_by_name() {
        let all = [
            Datastore {
                id: "7f3c2a10-0000-4000-8000-000000000001".into(),
                name: "hs-nvme".into(),
                ..Default::default()
            },
            Datastore {
                id: "local".into(),
                name: "local".into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            datastore_label("7f3c2a10-0000-4000-8000-000000000001", &all),
            "hs-nvme"
        );
        assert_eq!(datastore_label("local", &all), "local");
        assert_eq!(datastore_label("", &all), "local");
        assert_eq!(datastore_label("gone", &all), "gone");
        assert_eq!(datastore_label("gone", &[]), "gone");
    }

    /// `disk list` doesn't call a disk whose storage can't be removed ready.
    #[test]
    fn a_disk_being_deleted_is_listed_as_deleting() {
        let mut d = Disk {
            status: "ready".into(),
            ..Default::default()
        };
        assert_eq!(disk_state(&d), "ready");
        d.deleting = Some(true);
        assert_eq!(disk_state(&d), "deleting");
    }

    /// `disk create --node N` asks the disk bound to node N (a disk on a
    /// node-local datastore); without it, none.
    #[test]
    fn disk_create_takes_a_node() {
        let args = [
            "create",
            "scratch",
            "--size-gib",
            "20",
            "--datastore",
            "local",
            "--node",
            "node-a",
        ];
        let r = create_disk_request("scratch", Some("p".into()), &args).unwrap();
        assert_eq!(r.name, "scratch");
        assert_eq!(r.node.as_deref(), Some("node-a"));
        assert_eq!(r.datastore.as_deref(), Some("local"));
        assert_eq!(r.size_gib, Some(20));
        assert_eq!(r.project.as_deref(), Some("p"));
        let r = create_disk_request("scratch", None, &["create", "scratch"]).unwrap();
        assert_eq!(r.node, None);
        assert!(create_disk_request("x", None, &["create", "x", "--size-gib", "big"]).is_err());
    }

    #[test]
    fn node_paths_are_node_equals_path() {
        let args = [
            "create",
            "fast",
            "--node-path",
            "n1=/srv/glidex/a",
            "--node-path",
            "n2=/srv/glidex/b",
        ];
        assert_eq!(
            node_paths(&args).unwrap(),
            [
                ("n1".to_string(), "/srv/glidex/a".to_string()),
                ("n2".to_string(), "/srv/glidex/b".to_string())
            ]
        );
        assert!(node_paths(&["--node-path", "n1"]).is_err());
        assert_eq!(node_list(" a, b,,c "), ["a", "b", "c"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glidex_api::proto::glidex::operation::v1::Operation;

    /// `disk move` through the operation (spec/34-operations.md D27): the
    /// message, and the bytes copied of the disk's size once there are any.
    #[test]
    fn a_move_operations_line_shows_the_bytes_copied() {
        let mut o = Operation {
            kind: "move-disk".into(),
            phase: "pending".into(),
            unit: "bytes".into(),
            total: 4 << 30,
            message: "waiting on node node-a to copy to datastore nfs: the image isn't there yet"
                .into(),
            ..Default::default()
        };
        assert_eq!(
            operation_line(&o),
            "  waiting on node node-a to copy to datastore nfs: the image isn't there yet"
        );
        o.phase = "copying".into();
        o.done = 1_288_490_189;
        o.message = "copying to datastore nfs on node node-a".into();
        assert_eq!(
            operation_line(&o),
            "  copying to datastore nfs on node node-a (1.2 GiB of 4.0 GiB)"
        );
        o.message.clear();
        o.total = 0;
        // No size known: the bytes alone.
        assert_eq!(operation_line(&o), "  copying (1.2 GiB)");
        o.done = 0;
        assert_eq!(operation_line(&o), "  copying");
    }

    /// `image pull` through the operation (spec/34-operations.md D29): the
    /// message and the bytes received of the download's size, the bytes
    /// alone when the size isn't known; a restart's note; the end's lines.
    #[test]
    fn a_pulls_line_and_end_show_the_bytes_and_the_image() {
        colored::control::set_override(false);
        use glidex_api::proto::glidex::operation::v1::OperationState;
        let mut o = Operation {
            kind: "import-image".into(),
            phase: "downloading".into(),
            unit: "bytes".into(),
            message: "downloading noble".into(),
            ..Default::default()
        };
        assert_eq!(operation_line(&o), "  downloading noble");
        o.done = 1_288_490_189;
        assert_eq!(operation_line(&o), "  downloading noble (1.2 GiB)");
        o.total = 4 << 30;
        assert_eq!(
            operation_line(&o),
            "  downloading noble (1.2 GiB of 4.0 GiB)"
        );
        o.message = "downloading noble (restarted on a new leader)".into();
        o.done = 1 << 20;
        assert_eq!(
            operation_line(&o),
            "  downloading noble (restarted on a new leader) (1.0 MiB of 4.0 GiB)"
        );
        o.state = OperationState::OPERATION_STATE_DONE.into();
        o.message = "noble is ready".into();
        assert_eq!(pull_end_lines("noble", &o), ["Ready: noble"]);
        o.message = "noble is ready, but its kernel noble-kernel failed: no kernel".into();
        assert_eq!(
            pull_end_lines("noble", &o),
            [
                "Ready: noble",
                "  noble is ready, but its kernel noble-kernel failed: no kernel"
            ]
        );
        o.state = OperationState::OPERATION_STATE_CANCELLED.into();
        o.message = "cancelled; image i1 was deleted before its pull ended".into();
        assert_eq!(
            pull_end_lines("noble", &o),
            ["Cancelled: the pull of noble: cancelled; image i1 was deleted before its pull ended"]
        );
        o.state = OperationState::OPERATION_STATE_FAILED.into();
        o.message = "checksum mismatch".into();
        assert_eq!(
            pull_end_lines("noble", &o),
            ["Error: the pull of noble failed: checksum mismatch"]
        );
    }

    #[test]
    fn an_old_copy_says_where_it_is_and_why() {
        let mut l = LeftBehind {
            datastore: "local".into(),
            node: Some("node-a".into()),
            ..Default::default()
        };
        assert_eq!(
            old_copy_line(&l, "local"),
            "old copy on datastore local on node node-a being removed"
        );
        l.node = None;
        l.reason = Some("it is away".into());
        assert_eq!(
            old_copy_line(&l, "nfs"),
            "old copy on datastore nfs not removed yet: it is away"
        );
    }

    /// `disk move --cancel`: the disk's move's operation, or why there is
    /// none to cancel; then whether the cancel was asked or came too late.
    #[test]
    fn a_moves_cancel_goes_through_its_operation() {
        colored::control::set_override(false);
        let mut d = Disk {
            name: "data".into(),
            ..Default::default()
        };
        assert_eq!(
            cancel_target(&d, "data"),
            Err("disk data isn't moving".into())
        );
        d.moving_to = Some("nfs".into());
        assert!(
            cancel_target(&d, "data")
                .unwrap_err()
                .contains("has no operation"),
        );
        d.operation = Some("op-1".into());
        assert_eq!(cancel_target(&d, "data"), Ok("op-1".into()));

        use glidex_api::proto::glidex::operation::v1::OperationState;
        let mut o = Operation {
            id: "op-1".into(),
            state: OperationState::OPERATION_STATE_RUNNING.into(),
            ..Default::default()
        };
        assert_eq!(
            cancel_move_line("data", &o),
            "Cancelling: data: its copy stops, unless it is in place already (operation op-1; watch it with 'op watch op-1')"
        );
        o.state = OperationState::OPERATION_STATE_DONE.into();
        assert_eq!(
            cancel_move_line("data", &o),
            "Not cancelled: data: its move has ended, done (operation op-1)"
        );
    }
}

// ---- uploads (spec/36-image-service.md §4, §5) ---------------------------

/// The sha256 of a file, hex, reading it once.
fn sha256_file(path: &str) -> io::Result<String> {
    use sha2::Digest;
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// `len` bytes at `offset` of the files laid end to end (a kernel, then
/// its initramfs).
fn read_at(files: &[(String, u64)], mut offset: u64, mut len: u64) -> io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut out = Vec::with_capacity(len as usize);
    for (path, size) in files {
        if len == 0 {
            break;
        }
        if offset >= *size {
            offset -= size;
            continue;
        }
        let take = len.min(size - offset);
        let mut f = std::fs::File::open(path)?;
        f.seek(SeekFrom::Start(offset))?;
        let at = out.len();
        out.resize(at + take as usize, 0);
        f.read_exact(&mut out[at..])?;
        len -= take;
        offset = 0;
    }
    Ok(out)
}

/// Whether `[from, to)` is inside the ranges received.
fn received(ranges: &[(u64, u64)], from: u64, to: u64) -> bool {
    ranges.iter().any(|&(s, e)| s <= from && to <= e)
}

/// The project an upload goes into: the command's own `--project`, else the
/// global `-p`, else the server's default (empty).
fn upload_project(args: &[&str], global: Option<String>) -> String {
    flag_value(args, "--project")
        .map(String::from)
        .or(global)
        .unwrap_or_default()
}

/// `image upload <file> …`: start an upload (or `--resume` one), send the
/// file's bytes in ranges, and finish it.
async fn upload(client: &ApiClient, args: &[&str], u: &str) {
    let Some(file) = args.get(1).filter(|a| !a.starts_with("--")) else {
        return usage(u);
    };
    let kernel = has_flag(args, "--kernel");
    let initrd = flag_value(args, "--initrd");
    if !kernel && (initrd.is_some() || flag_value(args, "--cmdline").is_some()) {
        return err("--initrd and --cmdline go with --kernel".to_string());
    }
    let size_of = |p: &str| std::fs::metadata(p).map(|m| m.len());
    let (size, initrd_size) = match (size_of(file), initrd.map(size_of).transpose()) {
        (Ok(s), Ok(i)) => (s, i),
        (Err(e), _) | (_, Err(e)) => return err(format!("reading the file: {e}")),
    };
    let mut files = vec![(file.to_string(), size)];
    if let (Some(p), Some(n)) = (initrd, initrd_size) {
        files.push((p.to_string(), n));
    }
    let total = size + initrd_size.unwrap_or(0);
    let t = match rpc(client).await {
        Ok(t) => t,
        Err(e) => return err(e),
    };
    let svc = ImageServiceClient::new(t.clone(), t.config());
    let (id, max_range) = match flag_value(args, "--resume") {
        Some(id) => (id.to_string(), 16u64 << 20),
        None => {
            let sha = |p: &str, given: Option<&str>| -> Result<String, String> {
                match given {
                    Some(h) => Ok(h.to_string()),
                    None => {
                        println!("Computing the sha256 of {p}…");
                        sha256_file(p).map_err(|e| format!("reading {p}: {e}"))
                    }
                }
            };
            let sha256 = match sha(file, flag_value(args, "--sha256")) {
                Ok(s) => s,
                Err(e) => return err(e),
            };
            let initrd_sha256 = match initrd.map(|p| sha(p, None)).transpose() {
                Ok(s) => s,
                Err(e) => return err(e),
            };
            let name = flag_value(args, "--name")
                .map(String::from)
                .unwrap_or_else(|| {
                    std::path::Path::new(file)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });
            let arch = match flag_value(args, "--arch") {
                None => glidex_api::proto::glidex::common::v1::Arch::ARCH_UNSPECIFIED,
                Some("x86_64") => glidex_api::proto::glidex::common::v1::Arch::ARCH_X86_64,
                Some("aarch64") => glidex_api::proto::glidex::common::v1::Arch::ARCH_AARCH64,
                Some(a) => return err(format!("--arch {a}: x86_64 or aarch64")),
            };
            let req = CreateImageUploadRequest {
                project: upload_project(args, client.project()),
                name,
                size_bytes: size,
                sha256: Some(sha256),
                arch: arch.into(),
                kind: if kernel {
                    ImageKind::IMAGE_KIND_KERNEL
                } else {
                    ImageKind::IMAGE_KIND_DISK
                }
                .into(),
                initrd_size_bytes: initrd_size,
                initrd_sha256,
                cmdline: flag_value(args, "--cmdline").map(String::from),
                ..Default::default()
            };
            match svc.create_image_upload(req).await.map(|r| r.into_owned()) {
                Ok(r) => {
                    let id = r
                        .image
                        .as_option()
                        .map(|i| i.id.clone())
                        .unwrap_or_default();
                    println!("{} {id}", "Upload started:".green());
                    (id, r.max_range_bytes.max(1))
                }
                Err(e) => return err(rpc_err(e)),
            }
        }
    };
    let have: Vec<(u64, u64)> = match svc
        .get_image_upload(GetImageUploadRequest {
            id: id.clone(),
            ..Default::default()
        })
        .await
        .map(|r| r.into_owned())
    {
        Ok(r) if r.size_bytes != total => {
            return err(format!(
                "upload {id} is of {} bytes, the files {total}: not this upload",
                r.size_bytes
            ));
        }
        Ok(r) => r.received.iter().map(|g| (g.start, g.end)).collect(),
        Err(e) => return err(rpc_err(e)),
    };
    let path = format!("/images/uploads/{id}");
    let resume = || format!("go on with the same command and --resume {id}");
    let mut offset = 0;
    while offset < total {
        let len = max_range.min(total - offset);
        if !received(&have, offset, offset + len) {
            let bytes = match read_at(&files, offset, len) {
                Ok(b) => b,
                Err(e) => return err(format!("reading the file: {e}")),
            };
            let range = format!("bytes {}-{}/{}", offset, offset + len - 1, total);
            let mut tries = 0;
            loop {
                let r = client
                    .send_raw(
                        hyper::Method::PUT,
                        &path,
                        &[(hyper::header::CONTENT_RANGE, range.clone())],
                        bytes.clone().into(),
                    )
                    .await;
                match r {
                    Ok(r) if r.status.is_success() => break,
                    Ok(r) if r.status.is_client_error() => {
                        println!();
                        return err(format!(
                            "{}: {}",
                            r.status,
                            String::from_utf8_lossy(&r.body).trim()
                        ));
                    }
                    _ if tries < 3 => {
                        tries += 1;
                        tokio::time::sleep(std::time::Duration::from_secs(2 * tries)).await;
                    }
                    Ok(r) => {
                        println!();
                        return err(format!("{}: {}", r.status, resume()));
                    }
                    Err(e) => {
                        println!();
                        return err(format!("{}; {}", e.message, resume()));
                    }
                }
            }
        }
        offset += len;
        print!(
            "\r  {} of {} ({:.0}%)",
            format_bytes(offset),
            format_bytes(total),
            offset as f64 * 100.0 / total as f64
        );
        let _ = io::stdout().flush();
    }
    println!();
    println!("Checking the image…");
    match svc
        .finish_image_upload(FinishImageUploadRequest {
            id: id.clone(),
            ..Default::default()
        })
        .await
        .map(|r| r.into_owned())
    {
        Ok(r) => {
            let name = r.image.as_option().map(|i| i.name.clone()).unwrap_or(id);
            println!("{} {}", "Image ready:".green(), name);
        }
        Err(e) => err(rpc_err(e)),
    }
}

#[cfg(test)]
mod upload_tests {
    use super::*;

    #[test]
    fn a_project_image_is_found_by_its_name() {
        let image = |id: &str, name: &str, project: Option<&str>| Image {
            id: id.into(),
            name: name.into(),
            project: project.map(String::from),
            ..Default::default()
        };
        let images = [
            image("img-base", "base", None),
            image("img-mine", "mine", Some("pa")),
        ];
        assert_eq!(
            project_image_id(&images, "mine").as_deref(),
            Some("img-mine")
        );
        // A cluster image is the server's to find by name.
        assert_eq!(project_image_id(&images, "base"), None);
        assert_eq!(project_image_id(&images, "other"), None);
        // Two of that name (one shared into the project): the server decides.
        let two = [images[1].clone(), image("img-theirs", "mine", Some("pb"))];
        assert_eq!(project_image_id(&two, "mine"), None);
    }

    #[test]
    fn an_upload_goes_into_the_global_project_unless_given_its_own() {
        let args = ["upload", "disk.qcow2"];
        assert_eq!(upload_project(&args, Some("p".into())), "p");
        assert_eq!(upload_project(&args, None), "");
        let own = ["upload", "disk.qcow2", "--project", "q"];
        assert_eq!(upload_project(&own, Some("p".into())), "q");
    }

    #[test]
    fn ranges_read_across_the_kernel_and_its_initramfs() {
        let dir = std::env::temp_dir().join(format!("gxctl-upload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (k, i) = (dir.join("k"), dir.join("i"));
        std::fs::write(&k, b"KKKKK").unwrap();
        std::fs::write(&i, b"iii").unwrap();
        let files = vec![
            (k.to_string_lossy().into_owned(), 5),
            (i.to_string_lossy().into_owned(), 3),
        ];
        assert_eq!(read_at(&files, 0, 8).unwrap(), b"KKKKKiii");
        assert_eq!(read_at(&files, 3, 4).unwrap(), b"KKii");
        assert_eq!(read_at(&files, 6, 2).unwrap(), b"ii");
        assert!(received(&[(0, 10)], 2, 10));
        assert!(!received(&[(0, 10)], 8, 12));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
