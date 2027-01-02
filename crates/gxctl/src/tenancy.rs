//! `tenant` and `admission` (spec/19-tenancy.md §15): the first commands on
//! the generated RPC clients of `glidex-api`, over the Connect protocol
//! (spec/18-grpc.md §10).

use crate::client::{ApiClient, RpcTransport, parse_principal};
use crate::{flag_value, has_flag, prompt};
use colored::Colorize;
use glidex_api::proto::glidex::api::v1::EntityRef;
use glidex_api::proto::glidex::tenancy::v1::*;

/// Print an error. A one-shot run then exits 1, so a script can tell.
pub(crate) fn err(e: impl std::fmt::Display) {
    println!("{} {}", "Error:".red(), e);
    set_failed();
}

static FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The command failed, for an error printed some other way than `err`.
pub(crate) fn set_failed() {
    FAILED.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn failed() -> bool {
    FAILED.load(std::sync::atomic::Ordering::Relaxed)
}

/// `failed()`, cleared: for tests.
#[cfg(test)]
pub(crate) fn take_failed() -> bool {
    FAILED.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// The command was given wrong: it fails as an error does.
pub(crate) fn usage(u: &str) {
    println!("{}", u.yellow());
    set_failed();
}

/// The stable error code of a connectrpc error (`ErrorInfo.reason`),
/// when the server sent one.
pub(crate) fn rpc_reason(e: &connectrpc::ConnectError) -> Option<String> {
    e.details
        .iter()
        .find(|d| d.type_url.ends_with("google.rpc.ErrorInfo"))
        .and_then(|d| d.value.as_deref())
        .and_then(|v| {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(v.trim_end_matches('='))
                .ok()
        })
        .and_then(|b| {
            <glidex_api::proto::google::rpc::ErrorInfo as buffa::Message>::decode_from_slice(&b)
                .ok()
        })
        .map(|i| i.reason)
}

/// A connectrpc error as gxctl shows errors: the message, and the stable
/// code when the server sent one (`ErrorInfo.reason`).
pub(crate) fn rpc_err(e: connectrpc::ConnectError) -> String {
    let msg = e
        .message
        .clone()
        .unwrap_or_else(|| e.code.as_str().to_string());
    match rpc_reason(&e).as_deref() {
        // An older control plane's web UI proxy takes only browsers'
        // gRPC-Web (#736); a current one takes gxctl's Connect too.
        Some(r @ "protocol_not_allowed") => format!(
            "{msg} ({r}): this address looks like the web UI's proxy of a control plane \
             older than gxctl; use the control plane's own port (:8841), or upgrade it"
        ),
        Some(r @ "reauth_required") => {
            format!("{msg} ({r}){}", crate::client::RECENT_LOGIN_HINT)
        }
        Some(r) => format!("{msg} ({r})"),
        None => msg,
    }
}

/// Team names by id, for printing; empty when the caller can't list teams.
pub(crate) async fn team_names(t: &RpcTransport) -> std::collections::HashMap<String, String> {
    use glidex_api::proto::glidex::access::v1::{ListTeamsRequest, TeamServiceClient};
    TeamServiceClient::new(t.clone(), t.config())
        .list_teams(ListTeamsRequest::default())
        .await
        .map(|r| {
            r.into_owned()
                .teams
                .into_iter()
                .map(|t| (t.id, t.name))
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) async fn transport(client: &ApiClient) -> Option<RpcTransport> {
    match client.rpc_transport().await {
        Ok(t) => Some(t),
        Err(e) => {
            err(e.message);
            None
        }
    }
}

fn status(t: &Tenant) -> String {
    let mut tags = Vec::new();
    if t.owns_directory == Some(true) {
        tags.push("directory owner");
    }
    if t.operator == Some(true) {
        tags.push("operator");
    }
    if t.suspended == Some(true) {
        tags.push("SUSPENDED");
    }
    if t.self_service == Some(true) {
        tags.push("self-service");
    }
    if t.pending == Some(true) {
        tags.push("PENDING approval");
    }
    if t.no_admin == Some(true) {
        tags.push("no administrator");
    }
    match t.admission.as_option() {
        Some(a) if a.status.as_known() == Some(AdmissionStatus::ADMISSION_STATUS_SUSPENDED) => {
            tags.push("admission suspended")
        }
        Some(_) => tags.push("admitted here"),
        None => tags.push("not admitted here"),
    }
    tags.join(", ")
}

fn cap_line(q: Option<&Quotas>) -> String {
    let Some(q) = q else {
        return "unlimited".into();
    };
    let mut parts: Vec<String> = [
        ("vms", q.vms),
        ("vcpus", q.vcpus),
        ("memory_mib", q.memory_mib),
        ("disk_gib", q.disk_gib),
        ("running_vms", q.running_vms),
        ("networks", q.networks),
        ("routers", q.routers),
        ("external_ips", q.external_ips),
        ("image_gib", q.image_gib),
    ]
    .iter()
    .filter_map(|(k, v)| v.map(|v| format!("{k}={v}")))
    .collect();
    let mut pools: Vec<_> = q.devices.iter().collect();
    pools.sort();
    parts.extend(pools.into_iter().map(|(p, n)| format!("devices.{p}={n}")));
    if parts.is_empty() {
        "unlimited".into()
    } else {
        parts.join(" ")
    }
}

/// The tenant's pools with `name` set to `(from, max, projects)`, or
/// left out; the others as they are.
pub(crate) fn edit_device_pools(
    cur: Vec<TenantDevicePool>,
    name: &str,
    set: Option<(&str, u32, Vec<String>)>,
) -> Vec<TenantDevicePool> {
    let mut out: Vec<TenantDevicePool> = cur
        .into_iter()
        .filter(|p| p.name != name)
        .map(|p| TenantDevicePool {
            name: p.name,
            from: p.from,
            max: p.max,
            projects: p.projects,
            ..Default::default()
        })
        .collect();
    if let Some((from, max, projects)) = set {
        out.push(TenantDevicePool {
            name: name.to_string(),
            from: from.to_string(),
            max,
            projects,
            ..Default::default()
        });
    }
    out
}

fn device_pool_line(p: &TenantDevicePool) -> String {
    format!(
        "  {:<20} from {}  {}/{} held  {} free in {}{}  projects: {}",
        p.name.cyan(),
        p.from,
        p.used,
        p.max,
        p.free,
        p.from,
        if p.ungranted {
            "  (ungranted)".red().to_string()
        } else {
            String::new()
        },
        if p.projects.is_empty() {
            "none".into()
        } else {
            p.projects.join(", ")
        }
    )
}

pub async fn tenant(client: &ApiClient, args: &[&str]) {
    let u = "Usage: tenant list | show <t> | create <slug> [--name TEXT] [--operator] | rename <t> <name> \
             | suspend <t> | resume <t> | approve <t> | delete <t> | members <t> | add-member <t> user:<id|email>|team:<id> \
             | remove-member <t> user:<id>|team:<id> | bindings <t> | bind <t> <tenant-admin|tenant-auditor> <principal> \
             | unbind <t> <link> | device-pools <t> \
             | device-pool set <t> <name> --from <cluster pool> --max N [--projects p1,p2] \
             | device-pool remove <t> <name> | clusters <t> [--available] | opt-in <t> --offer TOKEN | opt-in <t> --cluster ID | opt-out <t> --cluster ID";
    let Some(t) = transport(client).await else {
        return;
    };
    let svc = TenantServiceClient::new(t.clone(), t.config());
    let id = |i: usize| args.get(i).map(|s| s.to_string());
    match args.first().copied().unwrap_or("list") {
        "list" | "ls" => match svc
            .list_tenants(ListTenantsRequest::default())
            .await
            .map(|r| r.into_owned())
        {
            Ok(r) => {
                for t in &r.tenants {
                    println!(
                        "  {:<20} {}  {}  {}",
                        t.slug.cyan(),
                        t.id.dimmed(),
                        t.display_name,
                        status(t).dimmed()
                    );
                }
            }
            Err(e) => err(rpc_err(e)),
        },
        "show" | "get" => {
            let Some(id) = id(1) else { return usage(u) };
            match svc
                .get_tenant(GetTenantRequest {
                    id,
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => {
                    let t = r.tenant.as_option().cloned().unwrap_or_default();
                    println!("  Slug:      {}", t.slug.yellow());
                    println!("  Id:        {}", t.id);
                    println!("  Name:      {}", t.display_name);
                    println!("  Directory: {}", t.directory_id);
                    println!("  Status:    {}", status(&t));
                    if !t.created_by.is_empty() {
                        let who = if t.created_by_name.is_empty() {
                            &t.created_by
                        } else {
                            &t.created_by_name
                        };
                        println!("  Creator:   {who}");
                    }
                    if let Some(a) = t.admission.as_option() {
                        println!("  Cap here:  {}", cap_line(a.cap.as_option()));
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "create" => {
            let Some(slug) = id(1) else { return usage(u) };
            let req = CreateTenantRequest {
                slug,
                display_name: flag_value(args, "--name").unwrap_or("").to_string(),
                operator: has_flag(args, "--operator").then_some(true),
                ..Default::default()
            };
            match svc.create_tenant(req).await.map(|r| r.into_owned()) {
                Ok(r) => {
                    let t = r.tenant.as_option().cloned().unwrap_or_default();
                    println!(
                        "{} {} ({})",
                        "Tenant created:".green(),
                        t.slug.yellow(),
                        t.id
                    );
                    if t.pending == Some(true) {
                        println!(
                            "  It waits for a directory administrator's approval: tenant approve {}",
                            t.slug
                        );
                    } else if t.admission.as_option().is_none() {
                        println!("  Admit it on this cluster with: admission set {}", t.slug);
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "rename" => {
            let (Some(id), Some(name)) = (id(1), id(2)) else {
                return usage(u);
            };
            match svc
                .update_tenant(UpdateTenantRequest {
                    id,
                    display_name: Some(name),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(_) => println!("{}", "Renamed.".green()),
                Err(e) => err(rpc_err(e)),
            }
        }
        "approve" => {
            let Some(id) = id(1) else { return usage(u) };
            match svc
                .approve_tenant(ApproveTenantRequest {
                    id: id.clone(),
                    ..Default::default()
                })
                .await
            {
                Ok(_) => println!("{} {id}", "Approved:".green()),
                Err(e) => err(rpc_err(e)),
            }
        }
        "suspend" | "resume" => {
            let Some(id) = id(1) else { return usage(u) };
            let r = if args[0] == "suspend" {
                svc.suspend_tenant(SuspendTenantRequest {
                    id: id.clone(),
                    ..Default::default()
                })
                .await
                .map(|_| ())
            } else {
                svc.resume_tenant(ResumeTenantRequest {
                    id: id.clone(),
                    ..Default::default()
                })
                .await
                .map(|_| ())
            };
            match r {
                Ok(()) => println!(
                    "{} {}",
                    if args[0] == "suspend" {
                        "Suspended:"
                    } else {
                        "Resumed:"
                    }
                    .green(),
                    id
                ),
                Err(e) => err(rpc_err(e)),
            }
        }
        "delete" | "rm" => {
            let Some(id) = id(1) else { return usage(u) };
            if prompt(&format!(
                "Delete tenant {id} (it must have no projects)? [y/N]: "
            ))
            .to_lowercase()
                != "y"
            {
                return println!("Cancelled");
            }
            match svc
                .delete_tenant(DeleteTenantRequest {
                    id: id.clone(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(_) => println!("{} {}", "Tenant deleted:".green(), id),
                Err(e) => err(rpc_err(e)),
            }
        }
        // Clusters of other organizations (spec/19-tenancy.md D65, D66).
        "clusters" => {
            let Some(id) = id(1) else { return usage(u) };
            match svc
                .list_tenant_clusters(ListTenantClustersRequest {
                    id,
                    available: crate::has_flag(args, "--available"),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) if r.clusters.is_empty() => println!("  No clusters of other organizations."),
                Ok(r) => {
                    for c in &r.clusters {
                        use glidex_api::proto::glidex::tenancy::v1::TenantClusterStatus as S;
                        let st = match c.status.as_known() {
                            Some(S::TENANT_CLUSTER_STATUS_PENDING) => {
                                "pending".yellow().to_string()
                            }
                            Some(S::TENANT_CLUSTER_STATUS_REFUSED) => "refused".red().to_string(),
                            Some(S::TENANT_CLUSTER_STATUS_AVAILABLE) => {
                                "available: opt-in --cluster".dimmed().to_string()
                            }
                            _ => "admitted".green().to_string(),
                        };
                        println!("  {}  {:<20} {}  {st}", c.cluster_id.cyan(), c.name, c.api);
                        // Its last report (spec/19-tenancy.md D70).
                        match c.report.as_option() {
                            Some(rep) => {
                                let suspended = rep.status.as_known()
                                    == Some(glidex_api::proto::glidex::tenancy::v1::AdmissionStatus::ADMISSION_STATUS_SUSPENDED);
                                println!(
                                    "      {}{} projects, {} VMs ({} running), {} disks ({} GiB), {} networks",
                                    if suspended { "suspended; " } else { "" },
                                    rep.projects,
                                    rep.vms,
                                    rep.running_vms,
                                    rep.disks,
                                    rep.disk_gib,
                                    rep.networks
                                );
                                // A storage cluster's totals (D85).
                                if let Some(st) = rep.storage.as_option() {
                                    println!(
                                        "      {} volumes ({} GiB provisioned, {} used), {} buckets ({}), {} S3 keys",
                                        st.volumes,
                                        st.volume_gib,
                                        crate::format_bytes(st.volume_used_bytes),
                                        st.buckets,
                                        crate::format_bytes(st.bucket_bytes),
                                        st.s3_keys
                                    );
                                }
                            }
                            None => println!("      {}", "no report yet".dimmed()),
                        }
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "opt-in" => {
            // An offer, or a cluster the directory trusts as a whole (D93).
            let (offer, cluster) = (
                crate::flag_value(args, "--offer"),
                crate::flag_value(args, "--cluster"),
            );
            let Some(id) = id(1).filter(|_| offer.is_some() != cluster.is_some()) else {
                return usage(u);
            };
            match svc
                .opt_in_cluster(OptInClusterRequest {
                    id: id.clone(),
                    offer: offer.unwrap_or_default().to_string(),
                    cluster: cluster.unwrap_or_default().to_string(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => {
                    if let Some(c) = r.cluster.as_option() {
                        use glidex_api::proto::glidex::tenancy::v1::TenantClusterStatus as S;
                        if c.status.as_known() == Some(S::TENANT_CLUSTER_STATUS_PENDING) {
                            println!(
                                "  Tenant {} asked to use cluster {} ({}): pending its operator's approval",
                                id.cyan(),
                                c.name,
                                c.cluster_id
                            );
                        } else {
                            println!(
                                "  Tenant {} now uses cluster {} ({}) at {}",
                                id.cyan(),
                                c.name,
                                c.cluster_id,
                                c.api
                            );
                        }
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "opt-out" => {
            let (Some(id), Some(cluster)) = (id(1), crate::flag_value(args, "--cluster")) else {
                return usage(u);
            };
            match svc
                .opt_out_cluster(OptOutClusterRequest {
                    id: id.clone(),
                    cluster: cluster.to_string(),
                    ..Default::default()
                })
                .await
            {
                Ok(_) => println!("  Tenant {id} no longer uses cluster {cluster}"),
                Err(e) => err(rpc_err(e)),
            }
        }
        "members" => {
            let Some(id) = id(1) else { return usage(u) };
            match svc
                .list_members(ListMembersRequest {
                    id,
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) if r.members.is_empty() => println!(
                    "No listed members (role links on the tenant and its projects make members too)."
                ),
                Ok(r) => {
                    for m in &r.members {
                        let p = m.principal.as_option().cloned().unwrap_or_default();
                        println!("  {}:{}", p.r#type.to_lowercase(), p.id.unwrap_or_default());
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "add-member" | "remove-member" => {
            let (Some(id), Some(p)) = (id(1), id(2)) else {
                return usage(u);
            };
            let r = if args[0] == "add-member" {
                let principal = match principal_ref(&p) {
                    Ok(r) => r,
                    Err(e) => return err(e),
                };
                svc.add_member(AddMemberRequest {
                    id,
                    principal: principal.into(),
                    ..Default::default()
                })
                .await
                .map(|_| ())
            } else {
                svc.remove_member(RemoveMemberRequest {
                    id,
                    principal: p.clone(),
                    ..Default::default()
                })
                .await
                .map(|_| ())
            };
            match r {
                Ok(()) => println!("{}", "Done.".green()),
                Err(e) => err(rpc_err(e)),
            }
        }
        "device-pools" => {
            let Some(id) = id(1) else { return usage(u) };
            match svc
                .list_device_pools(ListDevicePoolsRequest {
                    id,
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) if r.pools.is_empty() => println!("No tenant pools on this cluster."),
                Ok(r) => {
                    for p in &r.pools {
                        println!("{}", device_pool_line(p));
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "device-pool" => {
            let (Some(op), Some(id), Some(name)) = (id(1), id(2), id(3)) else {
                return usage(u);
            };
            let cur = match svc
                .list_device_pools(ListDevicePoolsRequest {
                    id: id.clone(),
                    ..Default::default()
                })
                .await
            {
                Ok(r) => r.into_owned().pools,
                Err(e) => return err(rpc_err(e)),
            };
            let new = match op.as_str() {
                "set" => {
                    let (Some(from), Some(max)) =
                        (flag_value(args, "--from"), flag_value(args, "--max"))
                    else {
                        return usage(u);
                    };
                    let Ok(max) = max.parse::<u32>() else {
                        return err("--max is a number");
                    };
                    let projects = flag_value(args, "--projects")
                        .map(|p| {
                            p.split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default();
                    edit_device_pools(cur, &name, Some((from, max, projects)))
                }
                "remove" | "rm" => {
                    if !cur.iter().any(|p| p.name == name) {
                        return err(format!("no tenant pool {name}"));
                    }
                    edit_device_pools(cur, &name, None)
                }
                _ => return usage(u),
            };
            match svc
                .set_device_pools(SetDevicePoolsRequest {
                    id,
                    pools: new,
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => {
                    for p in &r.pools {
                        println!("{}", device_pool_line(p));
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "bindings" => {
            let Some(id) = id(1) else { return usage(u) };
            match svc
                .list_bindings(ListBindingsRequest {
                    id,
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => {
                    for b in &r.bindings {
                        let p = b.principal.as_option().cloned().unwrap_or_default();
                        println!(
                            "  {:<22} {}:{}  {}  {}",
                            b.role.cyan(),
                            p.r#type.to_lowercase(),
                            p.id.unwrap_or_default(),
                            b.principal_name,
                            b.id.dimmed()
                        );
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "bind" => {
            let (Some(id), Some(role), Some(p)) = (id(1), id(2), id(3)) else {
                return usage(u);
            };
            let role = if role.starts_with("role.") {
                role
            } else {
                format!("role.{role}")
            };
            let principal = match principal_ref(&p) {
                Ok(r) => r,
                Err(e) => return err(e),
            };
            match svc
                .add_binding(AddBindingRequest {
                    id,
                    role,
                    principal: principal.into(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => println!(
                    "{} {}",
                    "Bound:".green(),
                    r.binding
                        .as_option()
                        .map(|b| b.id.clone())
                        .unwrap_or_default()
                ),
                Err(e) => err(rpc_err(e)),
            }
        }
        "unbind" => {
            let (Some(id), Some(link)) = (id(1), id(2)) else {
                return usage(u);
            };
            match svc
                .remove_binding(RemoveBindingRequest {
                    id,
                    link,
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(_) => println!("{}", "Unbound.".green()),
                Err(e) => err(rpc_err(e)),
            }
        }
        _ => usage(u),
    }
}

pub(crate) fn principal_ref(s: &str) -> Result<EntityRef, String> {
    let v = parse_principal(s)?;
    Ok(EntityRef {
        r#type: v["type"].as_str().unwrap_or_default().into(),
        id: v["id"].as_str().map(String::from),
        email: v["email"].as_str().map(String::from),
        ..Default::default()
    })
}

/// `key=value` pairs into a cap; `unlimited` clears it.
fn parse_cap(args: &[&str]) -> Result<Option<Quotas>, String> {
    if args.is_empty() {
        return Ok(None);
    }
    let mut q = Quotas::default();
    for a in args {
        if *a == "unlimited" {
            return Ok(Some(Quotas::default()));
        }
        let (k, v) = a
            .split_once('=')
            .ok_or_else(|| format!("'{a}': write limits as key=value"))?;
        let v: u32 = v
            .parse()
            .map_err(|_| format!("'{a}': the limit is a number"))?;
        let slot = match k {
            "vms" => &mut q.vms,
            "vcpus" => &mut q.vcpus,
            "memory_mib" => &mut q.memory_mib,
            "disk_gib" => &mut q.disk_gib,
            "running_vms" => &mut q.running_vms,
            "networks" => &mut q.networks,
            "routers" => &mut q.routers,
            "external_ips" => &mut q.external_ips,
            "image_gib" => &mut q.image_gib,
            // Devices of a pool (spec/22-host-topology.md §9.3).
            k if k.starts_with("devices.") && k.len() > "devices.".len() => {
                q.devices.insert(k["devices.".len()..].to_string(), v);
                continue;
            }
            _ => return Err(format!("'{k}': unknown limit")),
        };
        *slot = Some(v);
    }
    Ok(Some(q))
}

fn print_auto(a: &AutoAdmission) {
    let mode = match a.mode.as_known() {
        Some(AutoAdmissionMode::AUTO_ADMISSION_MODE_ALL) => "every new user tenant",
        _ => "self-service tenants",
    };
    let follow = if a.follow_default == Some(false) {
        "; admissions keep the cap they got"
    } else {
        "; admissions follow it until set by hand"
    };
    println!(
        "  {:<20} {mode}, cap {}{follow}",
        a.directory_id.cyan(),
        cap_line(a.cap.as_option())
    );
}

/// `admission auto` (spec/19-tenancy.md D79): which new tenants of each
/// hosted directory this cluster admits by itself.
async fn auto_admission(svc: &AdmissionServiceClient<RpcTransport>, args: &[&str]) {
    let u = "Usage: admission auto [list] | auto set <directory> --mode self_service|all --cap key=value,... [--follow-default on|off] | auto remove <directory>";
    match (args.first().copied(), args.get(1)) {
        (None | Some("list" | "ls"), _) => match svc
            .list_auto_admissions(ListAutoAdmissionsRequest::default())
            .await
            .map(|r| r.into_owned())
        {
            Ok(r) if r.auto_admissions.is_empty() => {
                println!("  No automatic admission: new tenants wait for the operator.")
            }
            Ok(r) => r.auto_admissions.iter().for_each(print_auto),
            Err(e) => err(rpc_err(e)),
        },
        (Some("set"), Some(dir)) => {
            let mode = match crate::flag_value(args, "--mode") {
                Some("self_service" | "self-service") => {
                    AutoAdmissionMode::AUTO_ADMISSION_MODE_SELF_SERVICE
                }
                Some("all") => AutoAdmissionMode::AUTO_ADMISSION_MODE_ALL,
                _ => return usage(u),
            };
            let cap_args: Vec<&str> = crate::flag_value(args, "--cap")
                .map(|c| c.split(',').map(str::trim).collect())
                .unwrap_or_default();
            let cap = match parse_cap(&cap_args) {
                Ok(c) => c.unwrap_or_default(),
                Err(e) => return err(e),
            };
            let follow = match crate::flag_value(args, "--follow-default") {
                None => None,
                Some("on" | "yes" | "true") => Some(true),
                Some("off" | "no" | "false") => Some(false),
                Some(_) => return usage(u),
            };
            let req = SetAutoAdmissionRequest {
                directory: dir.to_string(),
                mode: mode.into(),
                cap: cap.into(),
                follow_default: follow,
                ..Default::default()
            };
            match svc.set_auto_admission(req).await.map(|r| r.into_owned()) {
                Ok(r) => {
                    if let Some(a) = r.auto_admission.as_option() {
                        print_auto(a);
                    }
                    if r.updated > 0 {
                        println!("  {} admissions took the new cap.", r.updated);
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        (Some("remove" | "rm" | "off"), Some(dir)) => match svc
            .remove_auto_admission(RemoveAutoAdmissionRequest {
                directory: dir.to_string(),
                ..Default::default()
            })
            .await
        {
            Ok(_) => println!(
                "  Off for {dir}: new tenants wait for the operator; admissions made stay."
            ),
            Err(e) => err(rpc_err(e)),
        },
        _ => usage(u),
    }
}

pub async fn admission(client: &ApiClient, args: &[&str]) {
    let u = "Usage: admission list | set <tenant> [key=value... | unlimited] [--suspend | --resume] | remove <tenant> | offer [<tenant>] --directory ISSUER [--admit open|approval] [--cap key=value,...] [--days N] | offers | revoke-offer <id> | directories | directory <directory> [--admit open|approval] [--cap key=value,...] | approve <directory> <tenant> | reject <directory> <tenant> | untrust <directory> [--yes] | staleness <directory> <minutes|default> | auto [...]";
    let Some(t) = transport(client).await else {
        return;
    };
    let svc = AdmissionServiceClient::new(t.clone(), t.config());
    match args.first().copied().unwrap_or("list") {
        "auto" => auto_admission(&svc, &args[1..]).await,
        // An admission for a tenant of another directory (spec/19-tenancy.md
        // D64), or with no tenant, trust in the whole directory (D96).
        "offer" => {
            let tenant = args.get(1).filter(|a| !a.starts_with("--")).copied();
            let Some(directory) = crate::flag_value(args, "--directory") else {
                return usage(u);
            };
            let admit = match crate::flag_value(args, "--admit") {
                None => AdmitSetting::ADMIT_SETTING_UNSPECIFIED,
                Some("open") => AdmitSetting::ADMIT_SETTING_OPEN,
                Some("approval") => AdmitSetting::ADMIT_SETTING_APPROVAL,
                Some(_) => return usage(u),
            };
            let cap = match cap_flag(args) {
                Ok(c) => c,
                Err(e) => return err(e),
            };
            let req = OfferAdmissionRequest {
                tenant: tenant.unwrap_or_default().to_string(),
                directory: directory.to_string(),
                days: crate::flag_value(args, "--days").and_then(|d| d.parse().ok()),
                admit: admit.into(),
                cap: cap.into(),
                ..Default::default()
            };
            match svc.offer_admission(req).await.map(|r| r.into_owned()) {
                Ok(r) => {
                    match tenant {
                        Some(tenant) => println!(
                            "  Offer for tenant {} of {}; send this token to its administrator (shown once):",
                            tenant.cyan(),
                            directory
                        ),
                        None => println!(
                            "  Offer of trust in the whole directory {}; send this token to its owner (shown once):",
                            directory.cyan()
                        ),
                    }
                    println!("    {}", r.token.yellow());
                    match tenant {
                        Some(_) => println!(
                            "  They redeem it at their directory: gxctl tenant opt-in <tenant> --offer <token>"
                        ),
                        None => println!(
                            "  They redeem it at their directory: gxctl directory trust-cluster --offer-file <file>"
                        ),
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        // A directory trusted as a whole: its setting and default cap (D96).
        "directory" => {
            let Some(id) = args.get(1).filter(|a| !a.starts_with("--")) else {
                return usage(u);
            };
            let admit = match crate::flag_value(args, "--admit") {
                None => AdmitSetting::ADMIT_SETTING_UNSPECIFIED,
                Some("open") => AdmitSetting::ADMIT_SETTING_OPEN,
                Some("approval") => AdmitSetting::ADMIT_SETTING_APPROVAL,
                Some(_) => return usage(u),
            };
            let cap = match cap_flag(args) {
                Ok(c) => c,
                Err(e) => return err(e),
            };
            match svc
                .set_directory_admission(SetDirectoryAdmissionRequest {
                    id: id.to_string(),
                    admit: admit.into(),
                    cap: cap.into(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => {
                    if let Some(d) = r.directory.as_option() {
                        print_trusted_directory(d);
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        // A pending opt-in decided (D96).
        verb @ ("approve" | "reject") => {
            let (Some(id), Some(tenant)) = (args.get(1), args.get(2)) else {
                return usage(u);
            };
            let (id, tenant) = (id.to_string(), tenant.to_string());
            let r = if verb == "approve" {
                svc.approve_opt_in(ApproveOptInRequest {
                    id,
                    tenant: tenant.clone(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned().directory)
            } else {
                svc.reject_opt_in(RejectOptInRequest {
                    id,
                    tenant: tenant.clone(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned().directory)
            };
            match r {
                Ok(d) => {
                    let done = if verb == "approve" {
                        "admitted"
                    } else {
                        "refused"
                    };
                    println!("  {} {done}", tenant.cyan());
                    if let Some(d) = d.as_option() {
                        print_trusted_directory(d);
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        // Ending a directory's trust as a whole (D94).
        "untrust" => {
            let Some(id) = args.get(1) else {
                return usage(u);
            };
            if !has_flag(args, "--yes")
                && prompt(&format!(
                    "End the trust in {id}? Every tenant of it leaves this cluster [y/N]: "
                ))
                .to_lowercase()
                    != "y"
            {
                return println!("Cancelled");
            }
            match svc
                .untrust_directory(UntrustDirectoryRequest {
                    id: id.to_string(),
                    ..Default::default()
                })
                .await
            {
                Ok(_) => println!("  {id} is no longer trusted; its tenants left."),
                Err(e) => err(rpc_err(e)),
            }
        }
        "directories" => match svc
            .list_trusted_directories(ListTrustedDirectoriesRequest::default())
            .await
            .map(|r| r.into_owned())
        {
            Ok(r) if r.directories.is_empty() => {
                println!("  No directories of other organizations.")
            }
            Ok(r) => {
                for d in &r.directories {
                    print_trusted_directory(d);
                }
            }
            Err(e) => err(rpc_err(e)),
        },
        // How long its credentials stay good without a feed (D13).
        "staleness" => {
            let (Some(id), Some(v)) = (args.get(1).map(|s| s.to_string()), args.get(2)) else {
                return usage(u);
            };
            let minutes = match *v {
                "default" => None,
                m => match m.parse::<u64>() {
                    Ok(n) if n > 0 => Some(n),
                    _ => return usage(u),
                },
            };
            // An issuer names it too.
            let id = if id.starts_with("trusted-") {
                id
            } else {
                match svc
                    .list_trusted_directories(ListTrustedDirectoriesRequest::default())
                    .await
                    .map(|r| r.into_owned())
                {
                    Ok(r) => match r.directories.into_iter().find(|d| d.issuer == id) {
                        Some(d) => d.id,
                        None => return err(format!("no trusted directory {id}")),
                    },
                    Err(e) => return err(rpc_err(e)),
                }
            };
            match svc
                .set_trusted_directory(SetTrustedDirectoryRequest {
                    id,
                    max_staleness_minutes: minutes,
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => {
                    if let Some(d) = r.directory.as_option() {
                        print_trusted_directory(d);
                    }
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "offers" => match svc
            .list_offers(ListOffersRequest::default())
            .await
            .map(|r| r.into_owned())
        {
            Ok(r) => {
                for o in &r.offers {
                    let state = if o.redeemed_at.as_option().is_some() {
                        "redeemed"
                    } else {
                        "open"
                    };
                    println!(
                        "  {}  {:<20} {}  {state}",
                        o.id.cyan(),
                        o.tenant,
                        o.directory
                    );
                }
            }
            Err(e) => err(rpc_err(e)),
        },
        "revoke-offer" => {
            let Some(id) = args.get(1) else {
                return usage(u);
            };
            match svc
                .revoke_offer(RevokeOfferRequest {
                    id: id.to_string(),
                    ..Default::default()
                })
                .await
            {
                Ok(_) => println!("  Offer {id} revoked"),
                Err(e) => err(rpc_err(e)),
            }
        }
        "list" | "ls" => match svc
            .list_admissions(ListAdmissionsRequest::default())
            .await
            .map(|r| r.into_owned())
        {
            Ok(r) => {
                for a in &r.admissions {
                    let st = if a.status.as_known()
                        == Some(AdmissionStatus::ADMISSION_STATUS_SUSPENDED)
                    {
                        "suspended".red().to_string()
                    } else {
                        "admitted".green().to_string()
                    };
                    println!(
                        "  {:<38} {:<10} cap: {}",
                        a.tenant_id.cyan(),
                        st,
                        cap_line(a.cap.as_option())
                    );
                }
            }
            Err(e) => err(rpc_err(e)),
        },
        "set" | "admit" => {
            let Some(tenant) = args.get(1).map(|s| s.to_string()) else {
                return usage(u);
            };
            let rest: Vec<&str> = args[2..]
                .iter()
                .copied()
                .filter(|a| !a.starts_with("--"))
                .collect();
            let cap = match parse_cap(&rest) {
                Ok(c) => c,
                Err(e) => return err(e),
            };
            let suspended = if has_flag(args, "--suspend") {
                Some(true)
            } else if has_flag(args, "--resume") {
                Some(false)
            } else {
                None
            };
            match svc
                .set_admission(SetAdmissionRequest {
                    tenant,
                    cap: cap.into(),
                    suspended,
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(r) => {
                    let a = r.admission.as_option().cloned().unwrap_or_default();
                    println!(
                        "{} {}  cap: {}",
                        "Admission set:".green(),
                        a.tenant_id,
                        cap_line(a.cap.as_option())
                    );
                }
                Err(e) => err(rpc_err(e)),
            }
        }
        "remove" | "rm" => {
            let Some(tenant) = args.get(1).map(|s| s.to_string()) else {
                return usage(u);
            };
            match svc
                .remove_admission(RemoveAdmissionRequest {
                    tenant: tenant.clone(),
                    ..Default::default()
                })
                .await
                .map(|r| r.into_owned())
            {
                Ok(_) => println!("{} {}", "Admission removed:".green(), tenant),
                Err(e) => err(rpc_err(e)),
            }
        }
        _ => usage(u),
    }
}

/// `--cap key=value,...`, if given.
fn cap_flag(args: &[&str]) -> Result<Option<Quotas>, String> {
    match crate::flag_value(args, "--cap") {
        None => Ok(None),
        Some(c) => parse_cap(&c.split(',').map(str::trim).collect::<Vec<_>>()),
    }
}

/// A trusted directory: its tenants, how it is trusted, and how fresh its
/// replica is here.
fn print_trusted_directory(d: &TrustedDirectory) {
    let slugs = |ts: &[RemoteTenant]| {
        ts.iter()
            .map(|t| t.slug.clone())
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!(
        "  {}  {}  tenants: {}",
        d.id,
        d.issuer.cyan(),
        slugs(&d.tenants)
    );
    if d.whole {
        let admit = match d.admit.as_known() {
            Some(AdmitSetting::ADMIT_SETTING_APPROVAL) => "approval",
            _ => "open",
        };
        println!(
            "      trusted as a whole: opt-ins {admit}, default cap {}",
            cap_line(d.default_cap.as_option())
        );
        if !d.pending.is_empty() {
            println!("      {} {}", "pending:".yellow(), slugs(&d.pending));
        }
        if !d.refused.is_empty() {
            println!("      refused: {}", slugs(&d.refused));
        }
    } else {
        println!("      trusted for the tenants offered");
    }
    let limit = format!(
        "{} min{}",
        d.effective_max_staleness_minutes,
        if d.max_staleness_minutes.is_some() {
            ""
        } else {
            " (default)"
        }
    );
    let synced = if d.last_sync.as_option().is_some() {
        format!("last feed {} s ago", d.lag_seconds)
    } else {
        "no feed yet".to_string()
    };
    if d.stale {
        println!(
            "      {}; {}",
            format!("STALE: its accounts are refused here; {synced}").red(),
            limit
        );
    } else {
        println!("      {synced}; credentials good up to {limit} without one");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connectrpc error carrying `reason` as its `ErrorInfo`.
    fn rpc_error(code: &str, reason: &str, message: &str) -> connectrpc::ConnectError {
        use base64::Engine;
        let mut info = vec![0x0a, reason.len() as u8];
        info.extend_from_slice(reason.as_bytes());
        serde_json::from_value(serde_json::json!({
            "code": code,
            "message": message,
            "details": [{
                "type": "google.rpc.ErrorInfo",
                "value": base64::engine::general_purpose::STANDARD_NO_PAD.encode(&info),
            }],
        }))
        .unwrap()
    }

    #[test]
    fn an_older_ui_proxys_refusal_says_to_use_the_api_port() {
        let m = rpc_err(rpc_error(
            "failed_precondition",
            "protocol_not_allowed",
            "this listener doesn't take this RPC protocol",
        ));
        assert!(
            m.contains("(protocol_not_allowed)") && m.contains(":8841"),
            "{m}"
        );
    }

    #[test]
    fn a_recent_login_refusal_names_the_login_that_counts() {
        let m = rpc_err(rpc_error(
            "unauthenticated",
            "reauth_required",
            "this action needs a recent login; log in again and retry",
        ));
        assert!(
            m.starts_with("this action needs a recent login")
                && m.contains("(reauth_required)\n")
                && m.contains("`gxctl auth login --directory`"),
            "{m}"
        );
        // Another refusal of the credential keeps its own words.
        let m = rpc_err(rpc_error("unauthenticated", "unauthenticated", "no token"));
        assert_eq!(m, "no token (unauthenticated)");
    }

    #[test]
    fn device_pool_edits_replace_one_and_keep_the_rest() {
        let pool = |name: &str, max: u32| TenantDevicePool {
            name: name.into(),
            from: "a100".into(),
            max,
            used: 3,
            ..Default::default()
        };
        let cur = vec![pool("a", 1), pool("b", 2)];
        let out = edit_device_pools(cur.clone(), "a", Some(("h100", 4, vec!["p1".into()])));
        let names: Vec<_> = out
            .iter()
            .map(|p| (p.name.as_str(), p.from.as_str(), p.max))
            .collect();
        assert_eq!(names, [("b", "a100", 2), ("a", "h100", 4)]);
        assert_eq!(out[0].used, 0, "answer-only fields aren't sent back");
        let out = edit_device_pools(cur, "b", None);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "a");
    }
}
