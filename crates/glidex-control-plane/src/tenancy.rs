//! Projects and quotas (spec/11-security.md §6).
//!
//! Every VM, disk and guest credential belongs to exactly one project.
//! Projects live in the `projects` table of the control-plane database;
//! the `meta` table records the id of the `default` project and which
//! one-time migrations have run.

use crate::store::Db;
use redb::{ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use thiserror::Error;

const PROJECTS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("projects");
const META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");

/// `meta` key holding the default project's id.
const META_DEFAULT_PROJECT: &str = "default_project";
/// `meta` key set once existing records were assigned to the default project.
pub const META_TENANCY_V1: &str = "tenancy_v1";
/// `meta` key set once the site's default quotas were given to the
/// default project.
const META_DEFAULT_QUOTAS: &str = "default_project_quotas";

pub const DEFAULT_PROJECT_NAME: &str = "default";

#[derive(Debug, Error)]
pub enum TenancyError {
    #[error("project not found: {0}")]
    NotFound(String),
    #[error("project already exists: {0}")]
    AlreadyExists(String),
    #[error("{0}")]
    Invalid(String),
    #[error("project storage error: {0}")]
    Storage(String),
}

macro_rules! storage_from {
    ($($t:ty),*) => {$(
        impl From<$t> for TenancyError {
            fn from(e: $t) -> Self {
                TenancyError::Storage(e.to_string())
            }
        }
    )*};
}
storage_from!(
    crate::store::StoreError,
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError,
    serde_json::Error
);

/// Per-project limits; `None` is unlimited (spec §6.3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quotas {
    #[serde(default)]
    pub vms: Option<u64>,
    #[serde(default)]
    pub vcpus: Option<u64>,
    #[serde(default)]
    pub memory_mib: Option<u64>,
    #[serde(default)]
    pub disk_gib: Option<u64>,
    #[serde(default)]
    pub running_vms: Option<u64>,
    /// Project networks (spec §6.2).
    #[serde(default = "default_network_quota")]
    pub networks: Option<u64>,
    /// VPC routers (spec/14-clustering.md §11.2a).
    #[serde(default = "default_router_quota")]
    pub routers: Option<u64>,
    /// Addresses of the site's external pool, one per VPC router with a gateway.
    #[serde(default = "default_router_quota")]
    pub external_ips: Option<u64>,
    /// Devices of each PCI pool, by pool name; a pool not named is
    /// unlimited (spec/22-host-topology.md §11).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub devices: BTreeMap<String, u64>,
    /// GiB of the project's own images and open uploads
    /// (spec/36-image-service.md I9); 50 when left out, `null` unlimited.
    #[serde(default = "default_image_quota")]
    pub image_gib: Option<u64>,
}

/// I9: without a default, uploads would be unlimited until an operator
/// set one.
fn default_image_quota() -> Option<u64> {
    Some(50)
}

fn default_network_quota() -> Option<u64> {
    Some(2)
}

fn default_router_quota() -> Option<u64> {
    Some(1)
}

impl Quotas {
    /// Defaults for a new project: unlimited, except 2 project networks.
    pub fn new_project() -> Self {
        Quotas {
            networks: default_network_quota(),
            routers: default_router_quota(),
            external_ips: default_router_quota(),
            image_gib: default_image_quota(),
            ..Default::default()
        }
    }
}

/// Current use of a project, compared against its quotas.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub vms: u64,
    pub vcpus: u64,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub running_vms: u64,
    pub networks: u64,
    pub routers: u64,
    pub external_ips: u64,
    /// Pool devices the project's VMs ask for, by pool.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub devices: BTreeMap<String, u64>,
    /// The project's images and open uploads, in GiB (I9).
    pub image_gib: u64,
}

impl Usage {
    /// Add `other`'s use, as a tenant cap counts all its projects.
    pub fn add(&mut self, other: &Usage) {
        self.vms += other.vms;
        self.vcpus += other.vcpus;
        self.memory_mib += other.memory_mib;
        self.disk_gib += other.disk_gib;
        self.running_vms += other.running_vms;
        self.networks += other.networks;
        self.routers += other.routers;
        self.external_ips += other.external_ips;
        self.image_gib += other.image_gib;
        for (pool, n) in &other.devices {
            *self.devices.entry(pool.clone()).or_default() += n;
        }
    }
}

/// One limit that a request would go over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuotaOverrun {
    /// `vcpus`, ..., or `devices.<pool>`.
    pub resource: String,
    pub limit: u64,
    pub used: u64,
    pub requested: u64,
}

impl std::fmt::Display for QuotaOverrun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} quota exceeded: limit {}, in use {}, requested {}",
            self.resource, self.limit, self.used, self.requested
        )
    }
}

/// Whether the caller may go over quota (`exceedQuota`, spec §6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuotaMode {
    #[default]
    Enforce,
    MayExceed,
}

/// What a request adds to a project's use.
#[derive(Debug, Clone, Default)]
pub struct Delta {
    pub vms: u64,
    pub vcpus: u64,
    pub memory_mib: u64,
    pub disk_gib: u64,
    pub running_vms: u64,
    pub networks: u64,
    pub routers: u64,
    pub external_ips: u64,
    /// Pool devices, by pool.
    pub devices: BTreeMap<String, u64>,
    /// Devices asked of each tenant pool (spec/22-host-topology.md §9.1a).
    pub tenant_pools: BTreeMap<String, u64>,
    /// A new upload's declared size, in GiB (spec/36-image-service.md I9).
    pub image_gib: u64,
}

/// Limits `delta` would exceed on top of `usage`.
pub fn overruns(quotas: &Quotas, usage: &Usage, delta: &Delta) -> Vec<QuotaOverrun> {
    let mut out = Vec::new();
    let mut check = |resource: &str, limit: Option<u64>, used: u64, requested: u64| {
        if let Some(limit) = limit
            && requested > 0
            && used + requested > limit
        {
            out.push(QuotaOverrun {
                resource: resource.to_string(),
                limit,
                used,
                requested,
            });
        }
    };
    check("vms", quotas.vms, usage.vms, delta.vms);
    check("vcpus", quotas.vcpus, usage.vcpus, delta.vcpus);
    check(
        "memory_mib",
        quotas.memory_mib,
        usage.memory_mib,
        delta.memory_mib,
    );
    check("disk_gib", quotas.disk_gib, usage.disk_gib, delta.disk_gib);
    check(
        "running_vms",
        quotas.running_vms,
        usage.running_vms,
        delta.running_vms,
    );
    check("networks", quotas.networks, usage.networks, delta.networks);
    check("routers", quotas.routers, usage.routers, delta.routers);
    check(
        "external_ips",
        quotas.external_ips,
        usage.external_ips,
        delta.external_ips,
    );
    check(
        "image_gib",
        quotas.image_gib,
        usage.image_gib,
        delta.image_gib,
    );
    for (pool, &n) in &delta.devices {
        check(
            &format!("devices.{pool}"),
            quotas.devices.get(pool).copied(),
            usage.devices.get(pool).copied().unwrap_or(0),
            n,
        );
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    /// The tenant owning it (spec/19-tenancy.md D1); records from before
    /// tenants belong to `default`.
    #[serde(default = "default_tenant")]
    pub tenant_id: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "Quotas::new_project")]
    pub quotas: Quotas,
    pub created_at: u64,
}

fn default_tenant() -> String {
    crate::tenants::DEFAULT_TENANT.to_string()
}

pub fn validate_project_name(name: &str) -> Result<(), TenancyError> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-');
    if ok {
        Ok(())
    } else {
        Err(TenancyError::Invalid(format!(
            "invalid project name '{}': use [a-z0-9-], 1-32 characters",
            name
        )))
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What an operator's grant key names ([`ProjectStore::resolve_grant`]).
#[derive(Debug, Clone, PartialEq)]
pub enum GrantProject {
    Found(Box<Project>),
    /// A bare name that this many projects have.
    Ambiguous(usize),
    NotFound,
}

pub struct ProjectStore {
    db: Arc<Db>,
}

impl ProjectStore {
    /// Open the tables and make sure the default project exists.
    pub fn new(db: Arc<Db>) -> Result<Self, TenancyError> {
        let store = Self { db };
        // A follower finds the default project in the replicated data; a
        // node that can't write now leaves it to the leader.
        if store.meta(META_DEFAULT_PROJECT)?.is_none() && store.db.can_write() {
            let p = Project {
                id: uuid::Uuid::new_v4().to_string(),
                name: DEFAULT_PROJECT_NAME.into(),
                tenant_id: default_tenant(),
                description: "Created at install; holds resources from before projects existed."
                    .into(),
                quotas: Quotas::new_project(),
                created_at: now(),
            };
            store.put(&p)?;
            store.set_meta(META_DEFAULT_PROJECT, p.id.as_bytes())?;
        }
        Ok(store)
    }

    /// Give the default project the site's default quotas, once: later
    /// changes to its quotas (through the API) are kept.
    pub fn adopt_default_quotas(&self, quotas: &Quotas) -> Result<bool, TenancyError> {
        if self.meta(META_DEFAULT_QUOTAS)?.is_some() {
            return Ok(false);
        }
        let id = self.default_project_id();
        if let Some(mut p) = self.get(&id)? {
            p.quotas = quotas.clone();
            self.put(&p)?;
        }
        self.set_meta(META_DEFAULT_QUOTAS, b"1")?;
        Ok(true)
    }

    pub fn default_project_id(&self) -> String {
        self.meta(META_DEFAULT_PROJECT)
            .ok()
            .flatten()
            .map(|v| String::from_utf8_lossy(&v).into_owned())
            .unwrap_or_default()
    }

    pub fn meta(&self, key: &str) -> Result<Option<Vec<u8>>, TenancyError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(META_TABLE)?;
        Ok(table.get(key)?.map(|v| v.value().to_vec()))
    }

    pub fn set_meta(&self, key: &str, value: &[u8]) -> Result<(), TenancyError> {
        let txn = self.db.begin(crate::store::Origin::Api)?;
        {
            let mut table = txn.open_table(META_TABLE)?;
            table.insert(key, value)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Option<Project>, TenancyError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECTS_TABLE)?;
        Ok(match table.get(id)? {
            Some(v) => Some(serde_json::from_slice(v.value())?),
            None => None,
        })
    }

    pub fn list(&self) -> Result<Vec<Project>, TenancyError> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECTS_TABLE)?;
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (_, v) = entry?;
            out.push(serde_json::from_slice::<Project>(v.value())?);
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// The projects named `name`: names are unique per tenant only
    /// (spec/19-tenancy.md D24), so there may be one in each tenant.
    pub fn named(&self, name: &str) -> Result<Vec<Project>, TenancyError> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|p| p.name == name)
            .collect())
    }

    /// A project by id, or by name. A name may match a project in each
    /// tenant and this takes the first: API requests look projects up
    /// with `Caller::find_project`, which sees only the caller's, and an
    /// operator's grants with [`ProjectStore::resolve_grant`].
    pub fn resolve(&self, key: &str) -> Result<Project, TenancyError> {
        if let Some(p) = self.get(key)? {
            return Ok(p);
        }
        self.list()?
            .into_iter()
            .find(|p| p.name == key)
            .ok_or_else(|| TenancyError::NotFound(key.to_string()))
    }

    /// The project an operator's grant names by `key` (a device grant's
    /// or a host network's; spec/22-host-topology.md H26, H27): an id,
    /// `<tenant>/<name>` with the tenant by id or by the `local`
    /// directory's slug, or a bare name. A bare name that several projects
    /// have is [`GrantProject::Ambiguous`].
    pub fn resolve_grant(
        &self,
        tenants: &crate::tenants::TenantStore,
        key: &str,
    ) -> Result<GrantProject, TenancyError> {
        if let Some(p) = self.get(key)? {
            return Ok(GrantProject::Found(Box::new(p)));
        }
        let mut named = match key.split_once('/') {
            Some((tenant, name)) => {
                let t = match tenants.resolve(tenant) {
                    Ok(t) => t,
                    Err(crate::tenants::TenantError::NotFound(_)) => {
                        return Ok(GrantProject::NotFound);
                    }
                    Err(e) => return Err(TenancyError::Storage(e.to_string())),
                };
                let mut named = self.named(name)?;
                named.retain(|p| p.tenant_id == t.id);
                named
            }
            None => self.named(key)?,
        };
        Ok(match named.len() {
            0 => GrantProject::NotFound,
            1 => GrantProject::Found(Box::new(named.remove(0))),
            n => GrantProject::Ambiguous(n),
        })
    }

    /// The bare names among a device grant's project `keys` (`pci.allow`;
    /// spec/22-host-topology.md H26) that several projects have, with how
    /// many: such a grant names its project by id or as `<tenant>/<name>`.
    pub fn ambiguous_names<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<(String, usize)>, TenancyError> {
        let all = self.list()?;
        let mut out: Vec<(String, usize)> = Vec::new();
        for k in keys {
            if k.contains('/') || all.iter().any(|p| p.id == k) || out.iter().any(|(o, _)| o == k) {
                continue;
            }
            let n = all.iter().filter(|p| p.name == k).count();
            if n > 1 {
                out.push((k.to_string(), n));
            }
        }
        Ok(out)
    }

    pub fn put(&self, p: &Project) -> Result<(), TenancyError> {
        let bytes = serde_json::to_vec(p)?;
        let txn = self.db.begin(crate::store::Origin::Api)?;
        {
            let mut table = txn.open_table(PROJECTS_TABLE)?;
            table.insert(p.id.as_str(), bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn create(
        &self,
        name: &str,
        description: String,
        quotas: Option<Quotas>,
    ) -> Result<Project, TenancyError> {
        self.create_in(&default_tenant(), name, description, quotas)
    }

    /// A new project of `tenant`; names are unique per tenant
    /// (spec/19-tenancy.md D24).
    pub fn create_in(
        &self,
        tenant: &str,
        name: &str,
        description: String,
        quotas: Option<Quotas>,
    ) -> Result<Project, TenancyError> {
        validate_project_name(name)?;
        if self
            .list()?
            .iter()
            .any(|p| p.name == name && p.tenant_id == tenant)
        {
            return Err(TenancyError::AlreadyExists(name.to_string()));
        }
        let p = Project {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            tenant_id: tenant.to_string(),
            description,
            quotas: quotas.unwrap_or_else(Quotas::new_project),
            created_at: now(),
        };
        self.put(&p)?;
        Ok(p)
    }

    pub fn delete(&self, id: &str) -> Result<(), TenancyError> {
        if id == self.default_project_id() {
            return Err(TenancyError::Invalid(
                "the default project can't be deleted".into(),
            ));
        }
        let txn = self.db.begin(crate::store::Origin::Api)?;
        {
            let mut table = txn.open_table(PROJECTS_TABLE)?;
            if table.remove(id)?.is_none() {
                return Err(TenancyError::NotFound(id.to_string()));
            }
        }
        txn.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (ProjectStore, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Arc::new(Db::create(dir.path().join("p.db")).unwrap());
        (ProjectStore::new(db).unwrap(), dir)
    }

    #[test]
    fn default_project_is_created_once() {
        let (s, _d) = store();
        let id = s.default_project_id();
        assert!(!id.is_empty());
        assert_eq!(s.resolve("default").unwrap().id, id);
        let again = ProjectStore::new(s.db.clone()).unwrap();
        assert_eq!(again.default_project_id(), id);
        assert_eq!(again.list().unwrap().len(), 1);
    }

    #[test]
    fn create_resolve_delete() {
        let (s, _d) = store();
        let p = s.create("lab-1", String::new(), None).unwrap();
        assert_eq!(p.quotas.networks, Some(2));
        assert_eq!(s.resolve("lab-1").unwrap(), p);
        assert_eq!(s.resolve(&p.id).unwrap(), p);
        assert!(matches!(
            s.create("lab-1", String::new(), None),
            Err(TenancyError::AlreadyExists(_))
        ));
        assert!(matches!(
            s.create("Lab", String::new(), None),
            Err(TenancyError::Invalid(_))
        ));
        assert!(s.delete(&s.default_project_id()).is_err());
        s.delete(&p.id).unwrap();
        assert!(matches!(s.resolve("lab-1"), Err(TenancyError::NotFound(_))));
    }

    #[test]
    fn default_project_takes_site_quotas_once() {
        let (s, _d) = store();
        let site = Quotas {
            vms: Some(5),
            networks: Some(3),
            ..Default::default()
        };
        assert!(s.adopt_default_quotas(&site).unwrap());
        assert_eq!(s.resolve("default").unwrap().quotas, site);
        // An admin's later change survives the next start.
        let mut p = s.resolve("default").unwrap();
        p.quotas.vms = Some(50);
        s.put(&p).unwrap();
        assert!(!s.adopt_default_quotas(&site).unwrap());
        assert_eq!(s.resolve("default").unwrap().quotas.vms, Some(50));
    }

    #[test]
    fn overrun_detection() {
        let q = Quotas {
            vms: Some(2),
            vcpus: Some(4),
            ..Default::default()
        };
        let u = Usage {
            vms: 2,
            vcpus: 3,
            ..Default::default()
        };
        let o = overruns(
            &q,
            &u,
            &Delta {
                vms: 1,
                vcpus: 1,
                ..Default::default()
            },
        );
        assert_eq!(o.len(), 1);
        assert_eq!(o[0].resource, "vms");
        assert!(overruns(&q, &u, &Delta::default()).is_empty());
        // Unlimited when None.
        assert!(
            overruns(
                &Quotas {
                    networks: None,
                    ..Default::default()
                },
                &u,
                &Delta {
                    networks: 9,
                    ..Default::default()
                }
            )
            .is_empty()
        );
    }

    #[test]
    fn pool_quotas_count_devices_per_pool() {
        let q = Quotas {
            devices: [("a100".to_string(), 4)].into(),
            ..Default::default()
        };
        let u = Usage {
            devices: [("a100".to_string(), 3)].into(),
            ..Default::default()
        };
        let ask = |pool: &str, n| Delta {
            devices: [(pool.to_string(), n)].into(),
            ..Default::default()
        };
        assert!(overruns(&q, &u, &ask("a100", 1)).is_empty());
        let o = overruns(&q, &u, &ask("a100", 2));
        assert_eq!(
            (
                o[0].resource.as_str(),
                o[0].limit,
                o[0].used,
                o[0].requested
            ),
            ("devices.a100", 4, 3, 2)
        );
        // A pool without a quota is unlimited.
        assert!(overruns(&q, &u, &ask("nic", 99)).is_empty());
        // Written as a map; left out when empty.
        let j = serde_json::to_value(&q).unwrap();
        assert_eq!(j["devices"]["a100"], 4);
        assert!(
            serde_json::to_value(Quotas::default())
                .unwrap()
                .get("devices")
                .is_none()
        );
        let mut total = Usage::default();
        total.add(&u);
        total.add(&u);
        assert_eq!(total.devices["a100"], 6);
    }

    /// spec/36-image-service.md I9: 50 GiB of a project's own images by
    /// default, for new projects and for records written before the
    /// quota; `null` is unlimited; an upload over it is refused.
    #[test]
    fn image_quota_defaults_to_50_gib() {
        assert_eq!(Quotas::new_project().image_gib, Some(50));
        let old: Quotas = serde_json::from_str(r#"{"vms": 3}"#).unwrap();
        assert_eq!(old.image_gib, Some(50));
        let open: Quotas = serde_json::from_str(r#"{"image_gib": null}"#).unwrap();
        assert_eq!(open.image_gib, None);
        assert_eq!(crate::tenants::unlimited().image_gib, None);
        let u = Usage {
            image_gib: 40,
            ..Default::default()
        };
        let ask = |n| Delta {
            image_gib: n,
            ..Default::default()
        };
        assert!(overruns(&Quotas::new_project(), &u, &ask(10)).is_empty());
        let o = overruns(&Quotas::new_project(), &u, &ask(11));
        assert_eq!(
            (
                o[0].resource.as_str(),
                o[0].limit,
                o[0].used,
                o[0].requested
            ),
            ("image_gib", 50, 40, 11)
        );
        assert!(overruns(&open, &u, &ask(1000)).is_empty());
    }

    #[test]
    fn router_quotas_default_to_one_each() {
        let q = Quotas::new_project();
        assert_eq!((q.routers, q.external_ips), (Some(1), Some(1)));
        let u = Usage {
            routers: 1,
            external_ips: 1,
            ..Default::default()
        };
        let o = overruns(
            &q,
            &u,
            &Delta {
                routers: 1,
                external_ips: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            o.iter().map(|o| o.resource.as_str()).collect::<Vec<_>>(),
            ["routers", "external_ips"]
        );
        // An internal router counts only against `routers`.
        let o = overruns(
            &q,
            &Usage::default(),
            &Delta {
                routers: 1,
                ..Default::default()
            },
        );
        assert!(o.is_empty());
        let none: Quotas = serde_json::from_str("{}").unwrap();
        assert_eq!(
            (none.routers, none.external_ips),
            (Some(1), Some(1)),
            "records from before the router quotas get the default"
        );
    }
}
