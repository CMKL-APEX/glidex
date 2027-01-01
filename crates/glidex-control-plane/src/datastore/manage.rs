//! The datastore API's work on the manager (spec/24-storage.md §13).

use super::record::{self, Datastore, DatastoreError, DriverSpec, NodeRow};
use crate::images::ImageError;
use crate::state::{VmManager, VmManagerError};
use std::collections::BTreeMap;

/// A datastore with what each node finds at it and how many disks it holds.
#[derive(Debug, Clone)]
pub struct DatastoreView {
    pub datastore: Datastore,
    pub rows: BTreeMap<String, NodeRow>,
    pub disks: u32,
    /// Where new disks go: it has `default_for_disks`, or it is `local` and
    /// no other has (S13).
    pub is_default: bool,
    /// Node id → name, for the nodes in `rows`.
    pub node_names: BTreeMap<String, String>,
}

/// `POST /datastores`.
#[derive(Debug, Clone, Default)]
pub struct NewDatastore {
    pub name: String,
    pub path: String,
    /// Node id or name → its path.
    pub node_paths: BTreeMap<String, String>,
    /// Node ids or names; empty: every node.
    pub nodes: Vec<String>,
    pub default_for_disks: bool,
    pub overcommit: Option<bool>,
    /// One filesystem every node mounts (`shared-dir`), else each node's
    /// own directory (`dir`).
    pub shared: bool,
    /// `lvm`: (volume group, thin pool) instead of `path`; `node_paths`
    /// then name each node's volume group.
    pub lvm: Option<(String, String)>,
    /// `hyperstor`: its cluster API, pool and a `mgmt` token to enroll
    /// with (spec/24-storage.md S20).
    pub hyperstor: Option<NewHyperstor>,
}

#[derive(Debug, Clone, Default)]
pub struct NewHyperstor {
    pub api: Vec<String>,
    pub pool: u32,
    pub token: zeroize::Zeroizing<String>,
    /// Its management UI, if the operator gives it (S33).
    pub mgmt_url: Option<String>,
}

/// How often the leader reads a hyperstor cluster's member list for its
/// addresses (S35).
pub const ADDRESS_CHECK_SECS: u64 = 15 * 60;

/// `PATCH /datastores/{id}`: what is `Some` changes.
#[derive(Debug, Clone, Default)]
pub struct DatastoreChanges {
    pub node_paths: Option<BTreeMap<String, String>>,
    pub nodes: Option<Vec<String>>,
    pub default_for_disks: Option<bool>,
    pub overcommit: Option<bool>,
    /// A hyperstor datastore's management UI; `Some(None)` clears it.
    pub mgmt_url: Option<Option<String>>,
    /// A hyperstor datastore's cluster API addresses (S35).
    pub hyperstor_api: Option<Vec<String>>,
}

impl VmManager {
    fn datastore_view(&self, ds: Datastore) -> DatastoreView {
        let db = self.database();
        let rows = record::rows(&db, &ds.id).unwrap_or_default();
        let disks = self
            .images
            .list_disks()
            .iter()
            .filter(|d| d.datastore == ds.id)
            .count() as u32;
        let is_default = ds.default_for_disks
            || (ds.is_builtin() && record::default_for_disks(&db).is_ok_and(|d| d.is_builtin()));
        let node_names = self
            .nodes()
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|n| rows.contains_key(&n.meta.id))
            .map(|n| (n.meta.id, n.spec.name))
            .collect();
        DatastoreView {
            datastore: ds,
            rows,
            disks,
            is_default,
            node_names,
        }
    }

    pub fn list_datastores(&self) -> Result<Vec<DatastoreView>, VmManagerError> {
        Ok(record::list(&self.database())?
            .into_iter()
            .map(|d| self.datastore_view(d))
            .collect())
    }

    pub fn get_datastore(&self, key: &str) -> Result<DatastoreView, VmManagerError> {
        let ds = record::find(&self.database(), key)?
            .ok_or_else(|| DatastoreError::NotFound(key.to_string()))?;
        Ok(self.datastore_view(ds))
    }

    /// A hyperstor `host` token for `node` (id or name), made by the
    /// datastore's cluster as glidex's identity (S36–S39). `ttl` seconds;
    /// 0: an hour. The token is a secret: the caller shows it once.
    pub async fn create_hyperstor_host_token(
        &self,
        key: &str,
        node: &str,
        ttl: u32,
    ) -> Result<HostTokenView, VmManagerError> {
        let ds = record::find(&self.database(), key)?
            .ok_or_else(|| DatastoreError::NotFound(key.to_string()))?;
        let DriverSpec::Hyperstor { api, .. } = &ds.driver else {
            return Err(DatastoreError::Invalid(format!(
                "{} isn't a hyperstor datastore: only hyperstor's hosts take host tokens",
                ds.name
            ))
            .into());
        };
        if ttl > super::hyperstor::HOST_TOKEN_MAX_TTL {
            return Err(DatastoreError::Invalid(format!(
                "a host token lives at most {} seconds (a week)",
                super::hyperstor::HOST_TOKEN_MAX_TTL
            ))
            .into());
        }
        let node_id = self.resolve_node(node)?;
        let n = self
            .nodes()
            .get(&node_id)
            .map_err(|e| DatastoreError::Storage(e.to_string()))?
            .ok_or_else(|| DatastoreError::NotFound(node.to_string()))?;
        // The token carries the host's own name, which hyperstor-install
        // checks; the node reports it (S37).
        let host = n.status.host_name.clone().ok_or_else(|| {
            DatastoreError::Conflict(format!(
                "node {} hasn't reported its host name yet: it needs a release that does (spec/24-storage.md S37), or make the token on a map service host with `hsctl token create --role host --name <its host name>`",
                n.spec.name
            ))
        })?;
        super::hyperstor::check_host_name(&host).map_err(DatastoreError::Invalid)?;
        let id = self.images.hyperstor_identity(&ds).ok_or_else(|| {
            DatastoreError::Conflict(format!(
                "this server doesn't hold {}'s hyperstor identity",
                ds.name
            ))
        })?;
        use super::hyperstor::HostTokenError as E;
        let t = super::hyperstor::create_host_token(api, &id, &host, ttl)
            .await
            .map_err(|e| match e {
                E::Refused(m) => DatastoreError::Conflict(m),
                E::Unavailable(m) => {
                    DatastoreError::Unavailable(format!("hyperstor's API didn't answer: {m}"))
                }
            })?;
        tracing::info!(
            datastore = %ds.name,
            node = %n.spec.name,
            host = %host,
            expires = t.expires_unix,
            "made a hyperstor host token"
        );
        Ok(HostTokenView {
            command: super::hyperstor::host_join_command(&t.api_address, "host.token"),
            token: t.token,
            node: n.spec.name.clone(),
            host_name: host,
            api_address: t.api_address,
            expires_unix: t.expires_unix,
        })
    }

    /// Delete the volume of deleted disk `disk` (its id) from the trash of
    /// datastore `key`'s hyperstor cluster (S46). Its volume's id.
    /// hyperstor frees it in the background.
    pub async fn purge_deleted_disk(
        &self,
        key: &str,
        disk: &str,
    ) -> Result<String, VmManagerError> {
        let ds = record::find(&self.database(), key)?
            .ok_or_else(|| DatastoreError::NotFound(key.to_string()))?;
        if !ds.driver.is_hyperstor() {
            return Err(DatastoreError::Invalid(format!(
                "{} isn't a hyperstor datastore: a disk deleted from it is gone already",
                ds.name
            ))
            .into());
        }
        // By volume, not by the id as written: a UUID has several spellings.
        let volume = super::hyperstor::volume_id_of(disk);
        if let Some(d) = self
            .images
            .list_disks()
            .iter()
            .find(|d| super::hyperstor::volume_id(d) == volume)
        {
            return Err(DatastoreError::Conflict(format!(
                "disk {} is still there; delete it first",
                d.name
            ))
            .into());
        }
        // A detached disk can be deleted while a checkpoint of its VM has a
        // snapshot of it, which a purge would take along.
        let checkpoints = crate::sandbox::checkpoint::list(&self.database())
            .map_err(|e| DatastoreError::Storage(e.to_string()))?;
        if let Some(c) = checkpoints
            .iter()
            .find(|c| c.disks.iter().any(|d| d.volume == volume))
        {
            return Err(DatastoreError::Conflict(format!(
                "checkpoint {} holds a snapshot of disk {disk}; delete it first",
                c.id
            ))
            .into());
        }
        let driver = self
            .images
            .hyperstor_identity(&ds)
            .and_then(|i| super::hyperstor::HyperstorDriver::of(&ds, Some(i)))
            .ok_or_else(|| {
                DatastoreError::Conflict(format!(
                    "this server doesn't hold {}'s hyperstor identity",
                    ds.name
                ))
            })?;
        let (id, v) = (disk.to_string(), volume.clone());
        let purged = tokio::task::spawn_blocking(move || {
            use super::StorageDriver as _;
            if !driver.in_trash(&v)? {
                return Ok(false);
            }
            driver.purge_from_trash(&id).map(|()| true)
        })
        .await
        .map_err(|e| DatastoreError::Storage(e.to_string()))?
        .map_err(|e| match e {
            ImageError::NotReady(m) => VmManagerError::from(DatastoreError::Unavailable(m)),
            e => e.into(),
        })?;
        if !purged {
            return Err(ImageError::NotFound(format!(
                "no deleted disk {disk} in the trash of datastore {}",
                ds.name
            ))
            .into());
        }
        tracing::info!(datastore = %ds.name, disk, %volume, "purged a deleted disk from hyperstor's trash");
        Ok(volume)
    }

    /// Node ids or names → ids, each a live node.
    fn node_ids(&self, keys: &[String]) -> Result<Vec<String>, VmManagerError> {
        keys.iter().map(|k| self.resolve_node(k)).collect()
    }

    fn node_path_ids(
        &self,
        paths: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, VmManagerError> {
        paths
            .iter()
            .map(|(k, p)| Ok((self.resolve_node(k)?, p.clone())))
            .collect()
    }

    fn require_datastores(&self) -> Result<(), VmManagerError> {
        if self.datastores_supported() {
            return Ok(());
        }
        Err(DatastoreError::Conflict(format!(
            "every server must run a release with datastores (feature level {}) first",
            record::DATASTORE_FEATURE_LEVEL
        ))
        .into())
    }

    /// Look at datastores now (a cluster also does so on every change it
    /// applies, `cache_sync`).
    fn probe_soon(&self) {
        let m = self.arc();
        tokio::task::spawn_blocking(move || m.probe_datastores());
    }

    pub async fn create_datastore(
        &self,
        req: NewDatastore,
    ) -> Result<DatastoreView, VmManagerError> {
        self.require_datastores()?;
        let id = uuid::Uuid::new_v4().to_string();
        // A hyperstor datastore: enroll now, so a token that doesn't work
        // makes no datastore (S20).
        let hyperstor = match req.hyperstor {
            None => None,
            Some(h) => Some(self.enroll_hyperstor(&id, h).await?),
        };
        let ds = Datastore {
            id: id.clone(),
            name: req.name,
            driver: if let Some(spec) = hyperstor {
                spec
            } else if let Some((vg, thin_pool)) = req.lvm {
                DriverSpec::Lvm {
                    vg,
                    thin_pool,
                    node_vgs: self.node_path_ids(&req.node_paths)?,
                }
            } else if req.shared {
                DriverSpec::SharedDir {
                    path: req.path,
                    node_paths: self.node_path_ids(&req.node_paths)?,
                }
            } else {
                DriverSpec::Dir {
                    path: req.path,
                    node_paths: self.node_path_ids(&req.node_paths)?,
                }
            },
            nodes: self.node_ids(&req.nodes)?,
            default_for_disks: req.default_for_disks,
            overcommit: req.overcommit.unwrap_or(true),
            created_at: crate::tenancy::now(),
        };
        if let Err(e) = record::put(&self.database(), &ds, &record::root()) {
            if ds.driver.is_hyperstor() {
                self.forget_hyperstor_key(&id);
            }
            return Err(e.into());
        }
        self.probe_soon();
        Ok(self.datastore_view(ds))
    }

    /// Enrolls with a hyperstor cluster for datastore `id`, checks its pool
    /// as the new identity, and seals the key (S20). Only a server, which
    /// holds the secrets key, can.
    async fn enroll_hyperstor(
        &self,
        id: &str,
        h: NewHyperstor,
    ) -> Result<DriverSpec, VmManagerError> {
        use super::hyperstor;
        let invalid = |m: String| -> VmManagerError { DatastoreError::Invalid(m).into() };
        if h.api.is_empty() {
            return Err(invalid(
                "a hyperstor datastore names its cluster API (host:port)".into(),
            ));
        }
        let secrets = self
            .secrets_key()
            .ok_or_else(|| invalid("only a server can enroll with hyperstor".into()))?;
        let enrolled = hyperstor::enroll(&h.api, &h.token)
            .await
            .map_err(|e| invalid(format!("enrolling with hyperstor: {e}")))?;
        let opened = hyperstor::Identity {
            cert: enrolled.identity.cert.clone(),
            key: enrolled.key.clone(),
            root: enrolled.identity.root.clone(),
        };
        hyperstor::check_pool(&h.api, &opened, h.pool)
            .await
            .map_err(|e| invalid(format!("hyperstor: {e}")))?;
        secrets
            .seal_value(&record::hyperstor_secret_owner(id), "key", &enrolled.key)
            .map_err(|e| invalid(format!("sealing hyperstor's key: {e}")))?;
        Ok(DriverSpec::Hyperstor {
            api: h.api,
            map: enrolled.map,
            pool: h.pool,
            identity: Some(enrolled.identity),
            mgmt_url: h.mgmt_url,
            addresses_checked: None,
            node_paths: BTreeMap::new(),
        })
    }

    pub(crate) fn forget_hyperstor_key(&self, id: &str) {
        if let Some(s) = self.secrets_key() {
            let _ = s.forget_value(&record::hyperstor_secret_owner(id), "key");
        }
    }

    /// Renews every hyperstor datastore's certificate that is due (a third
    /// of its life left): a new key, sealed, and the record updated. The
    /// leader's, from its probe rounds (S20).
    pub(crate) fn renew_hyperstor_identities(&self) {
        let db = self.database();
        if !db.can_write() {
            return;
        }
        let Some(secrets) = self.secrets_key() else {
            return;
        };
        for mut ds in record::list(&db).unwrap_or_default() {
            let Some(opened) = self.images.hyperstor_identity(&ds) else {
                continue;
            };
            let DriverSpec::Hyperstor {
                api,
                identity,
                addresses_checked,
                ..
            } = &mut ds.driver
            else {
                continue;
            };
            match super::hyperstor::renew(api, &opened) {
                Ok(None) => {}
                Ok(Some(new)) => {
                    let owner = record::hyperstor_secret_owner(&ds.id);
                    if let Err(e) = secrets.seal_value(&owner, "key", &new.key) {
                        tracing::warn!(datastore = %ds.name, error = %e, "sealing hyperstor's renewed key");
                        continue;
                    }
                    *identity = Some(new.identity);
                    // Read the members again in this round (S35).
                    *addresses_checked = None;
                    if let Err(e) = record::put(&db, &ds, &record::root()) {
                        tracing::warn!(datastore = %ds.name, error = %e, "recording hyperstor's renewed certificate");
                    } else {
                        tracing::info!(datastore = %ds.name, "renewed hyperstor's certificate");
                    }
                }
                Err(e) => {
                    tracing::warn!(datastore = %ds.name, error = %e, "renewing hyperstor's certificate");
                }
            }
        }
    }

    /// Reads each hyperstor datastore's addresses from its cluster's member
    /// list, at most every [`ADDRESS_CHECK_SECS`] and after a certificate
    /// renewal, and records them with the time (S35). The leader's, from
    /// its probe rounds. A cluster that doesn't answer keeps its addresses
    /// and is asked again next round.
    pub(crate) fn refresh_hyperstor_addresses(&self) {
        let db = self.database();
        if !db.can_write() {
            return;
        }
        let now = crate::tenancy::now();
        for ds in record::list(&db).unwrap_or_default() {
            let DriverSpec::Hyperstor {
                api,
                addresses_checked,
                ..
            } = &ds.driver
            else {
                continue;
            };
            if addresses_checked.is_some_and(|t| now.saturating_sub(t) < ADDRESS_CHECK_SECS) {
                continue;
            }
            let Some(opened) = self.images.hyperstor_identity(&ds) else {
                continue;
            };
            let found = match super::hyperstor::addresses(api, &opened) {
                Ok(a) => a,
                Err(e) => {
                    tracing::warn!(datastore = %ds.name, error = %e, "reading hyperstor's members");
                    continue;
                }
            };
            // Read again: a change made meanwhile (`datastore set`) stays.
            let Ok(Some(mut ds)) = record::find(&db, &ds.id) else {
                continue;
            };
            let DriverSpec::Hyperstor {
                api,
                map,
                addresses_checked,
                ..
            } = &mut ds.driver
            else {
                continue;
            };
            if (!found.api.is_empty() && *api != found.api) || *map != found.map {
                tracing::info!(
                    datastore = %ds.name,
                    api = %found.api.join(","),
                    map = %found.map,
                    "hyperstor's members moved; recording their addresses"
                );
            }
            // Members that never led name no API: keep what we have.
            if !found.api.is_empty() {
                *api = found.api;
            }
            *map = found.map;
            *addresses_checked = Some(now);
            if let Err(e) = record::put(&db, &ds, &record::root()) {
                tracing::warn!(datastore = %ds.name, error = %e, "recording hyperstor's addresses");
            }
        }
    }

    /// Removes hyperstor image volumes whose image is gone (S24). The
    /// leader's, from its probe rounds.
    pub(crate) fn collect_hyperstor_image_volumes(&self) {
        if !self.database().can_write() {
            return;
        }
        for ds in record::list(&self.database()).unwrap_or_default() {
            let Some(d) = self
                .images
                .hyperstor_identity(&ds)
                .and_then(|i| super::hyperstor::HyperstorDriver::of(&ds, Some(i)))
            else {
                continue;
            };
            match d.collect_image_volumes(|image| self.images.get_image(image).is_ok()) {
                Ok(0) => {}
                Ok(n) => {
                    tracing::info!(datastore = %ds.name, "removed {n} image volumes left behind")
                }
                Err(e) => {
                    tracing::debug!(datastore = %ds.name, error = %e, "looking for image volumes left behind")
                }
            }
        }
    }

    pub async fn update_datastore(
        &self,
        key: &str,
        ch: DatastoreChanges,
    ) -> Result<DatastoreView, VmManagerError> {
        self.require_datastores()?;
        let db = self.database();
        let mut ds =
            record::find(&db, key)?.ok_or_else(|| DatastoreError::NotFound(key.to_string()))?;
        if ds.is_builtin() {
            return Err(DatastoreError::Conflict(
                "the built-in local datastore can't be changed; make another the default for disks instead"
                    .into(),
            )
            .into());
        }
        let disks: Vec<_> = self
            .images
            .list_disks()
            .into_iter()
            .filter(|d| d.datastore == ds.id)
            .collect();
        if let Some(paths) = &ch.node_paths {
            let paths = self.node_path_ids(paths)?;
            let (path, node_paths) = ds.driver.paths();
            // A hypervisor holds the old path while its VM runs (S14), on
            // the VM's node (a shared disk names none of its own).
            let vms = self.vms.read().await;
            for d in &disks {
                let Some(vm) = d.attached_to.as_ref().and_then(|v| vms.get(v)) else {
                    continue;
                };
                let Some(node) = d
                    .node
                    .clone()
                    .or_else(|| vm.status.placement.as_ref().map(|p| p.node.clone()))
                else {
                    continue;
                };
                let old = node_paths.get(&node).unwrap_or(path);
                let new = paths.get(&node).unwrap_or(path);
                if old != new && vm.status.instance.is_some() {
                    let vm = &vm.name;
                    return Err(DatastoreError::Conflict(format!(
                        "VM {vm} on node {node} has disk {} open at {old}; stop it first",
                        d.name
                    ))
                    .into());
                }
            }
            *ds.driver.node_paths_mut() = paths;
        }
        if let Some(nodes) = &ch.nodes {
            let nodes = self.node_ids(nodes)?;
            if !nodes.is_empty()
                && let Some(d) = disks
                    .iter()
                    .find(|d| d.node.as_ref().is_some_and(|n| !nodes.contains(n)))
            {
                return Err(DatastoreError::Conflict(format!(
                    "disk {} is on this datastore on node {}",
                    d.name,
                    d.node.as_deref().unwrap_or_default()
                ))
                .into());
            }
            ds.nodes = nodes;
        }
        if let Some(v) = ch.default_for_disks {
            ds.default_for_disks = v;
        }
        if let Some(v) = ch.overcommit {
            ds.overcommit = v;
        }
        if let Some(new) = ch.hyperstor_api {
            let id = self.images.hyperstor_identity(&ds);
            let DriverSpec::Hyperstor {
                api,
                map,
                addresses_checked,
                ..
            } = &mut ds.driver
            else {
                return Err(DatastoreError::Invalid(
                    "only a hyperstor datastore has a cluster API".into(),
                )
                .into());
            };
            let id = id.ok_or_else(|| {
                DatastoreError::Invalid(
                    "this server doesn't hold the datastore's hyperstor identity; set it from another server"
                        .into(),
                )
            })?;
            let found = super::hyperstor::check_addresses(&new, &id)
                .await
                .map_err(|e| DatastoreError::Invalid(format!("hyperstor: {e}")))?;
            *api = new;
            *map = found.map;
            *addresses_checked = Some(crate::tenancy::now());
        }
        if let Some(v) = ch.mgmt_url {
            let DriverSpec::Hyperstor { mgmt_url, .. } = &mut ds.driver else {
                return Err(DatastoreError::Invalid(
                    "only a hyperstor datastore has a management UI".into(),
                )
                .into());
            };
            *mgmt_url = v;
        }
        record::put(&db, &ds, &record::root())?;
        self.probe_soon();
        Ok(self.datastore_view(ds))
    }

    pub async fn delete_datastore(&self, key: &str) -> Result<(), VmManagerError> {
        let db = self.database();
        let ds =
            record::find(&db, key)?.ok_or_else(|| DatastoreError::NotFound(key.to_string()))?;
        if ds.is_builtin() {
            return Err(DatastoreError::Conflict(
                "the built-in local datastore can't be deleted".into(),
            )
            .into());
        }
        let nodes = self.nodes();
        let node_name = |id: &str| {
            nodes
                .get(id)
                .ok()
                .flatten()
                .map(|n| n.spec.name)
                .unwrap_or_else(|| id.to_string())
        };
        let image_name = |id: &str| {
            self.images
                .get_image(id)
                .map(|i| i.name)
                .unwrap_or_else(|_| id.to_string())
        };
        record::delete(&db, &ds.id, &node_name, &image_name)?;
        if ds.driver.is_hyperstor() {
            self.forget_hyperstor_key(&ds.id);
        }
        Ok(())
    }
}

/// A disk move's start: the disk, and the `move-disk` operation that
/// follows it with whether this start made it (`false`: a start for the
/// same move, answered with the one running, spec/34-operations.md D6,
/// D25). No operation below the feature levels (D30).
#[derive(Debug, Clone)]
pub struct MoveStart {
    pub disk: crate::images::DiskResponse,
    pub operation: Option<(crate::operations::Op, bool)>,
}

impl VmManager {
    /// Datastore `id`'s name, for messages; its id if it isn't known.
    pub fn datastore_name(&self, id: &str) -> String {
        record::find(&self.database(), id)
            .ok()
            .flatten()
            .map(|d| d.name)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| id.to_string())
    }

    /// The refusal of an action on disk `d`, which moves (spec/34-operations.md
    /// D25): `409 conflict`, with the operation that follows its move.
    pub fn disk_moving(&self, d: &crate::images::Disk) -> VmManagerError {
        VmManagerError::DiskMoving {
            disk: d.name.clone(),
            datastore: d
                .moving
                .as_ref()
                .map_or_else(String::new, |m| self.datastore_name(&m.datastore)),
            operation: d.move_operation().map(str::to_string),
        }
    }

    /// Whether node `id`, a move's mover, keeps the fields that name a
    /// move's operation when it writes the disk (spec/34-operations.md D30):
    /// one of a lower level than
    /// [`MOVE_OPERATION_FEATURE_LEVEL`](crate::operations::MOVE_OPERATION_FEATURE_LEVEL)
    /// would drop them, and the leader would refuse its writes. Always on a
    /// standalone host.
    fn keeps_move_operations(&self, id: &str) -> bool {
        self.cluster().is_none()
            || self.nodes().get(id).ok().flatten().is_some_and(|n| {
                n.status.features.feature_level >= crate::operations::MOVE_OPERATION_FEATURE_LEVEL
            })
    }

    /// What a start of a move of `disk` to datastore `dst` (an id) answers
    /// before it checks anything, if the disk is busy with a move: the
    /// running operation of its move in progress when the start asks for
    /// the same destination (D6); `409` otherwise, also for a move without
    /// an operation (D30's), and while the operation of a move that has
    /// just ended hasn't ended yet (one per disk). `None`: free to start.
    pub(crate) fn running_move(
        &self,
        disk: &crate::images::Disk,
        dst: Option<&str>,
        ops_on: bool,
    ) -> Result<Option<MoveStart>, VmManagerError> {
        let ops_err = |e: crate::operations::Error| VmManagerError::PersistenceError(e.to_string());
        if let Some(m) = &disk.moving {
            if ops_on
                && dst == Some(m.datastore.as_str())
                && let Some(id) = &m.operation
                && let Some(op) = self.operations().get(id).map_err(ops_err)?
                && op.running()
            {
                return Ok(Some(MoveStart {
                    disk: self.images.disk_response(disk, false),
                    operation: Some((op, false)),
                }));
            }
            return Err(self.disk_moving(disk));
        }
        if ops_on
            && let Some(op) = self
                .operations()
                .running_on(&crate::operations::disk_target(&disk.id))
                .map_err(ops_err)?
        {
            let datastore = match &op.spec.work {
                crate::operations::Work::MoveDisk { datastore, .. } => {
                    self.datastore_name(datastore)
                }
                _ => String::new(),
            };
            return Err(VmManagerError::DiskMoving {
                disk: disk.name.clone(),
                datastore,
                operation: Some(op.meta.id),
            });
        }
        Ok(None)
    }

    /// The start's write (spec/34-operations.md §4, step 1): `moving`, and
    /// with operations on, a new `move-disk` operation doing `work`, the
    /// move and the disk naming it, all in one write of the API's (D25),
    /// so neither is ever stored without the other. Operations are on when
    /// every server has them (D15) and the mover keeps their fields (D30);
    /// otherwise the move is written as before, without one.
    fn record_move_start(
        &self,
        mut disk: crate::images::Disk,
        mut spec: crate::images::MoveSpec,
        work: crate::operations::Work,
        actor: &str,
    ) -> Result<MoveStart, VmManagerError> {
        let ops_on = self.operations_supported() && self.keeps_move_operations(&spec.mover);
        let op = ops_on.then(|| {
            let scope = crate::operations::Scope {
                project: (!disk.project.is_empty()).then(|| disk.project.clone()),
                tenant: self
                    .projects
                    .get(&disk.project)
                    .ok()
                    .flatten()
                    .map(|p| p.tenant_id),
            };
            crate::operations::new_op(
                work,
                crate::operations::disk_target(&disk.id),
                actor.to_string(),
                scope,
                None,
                glidex_ops::now_ms(),
            )
        });
        spec.operation = op.as_ref().map(|o| o.meta.id.clone());
        disk.operation = spec.operation.clone();
        disk.moving = Some(spec);
        match &op {
            Some(op) => {
                self.store.commit(crate::store::Commit {
                    put_disks: vec![&disk],
                    begin_operation: Some(op),
                    origin: Some(crate::store::Origin::Api),
                    ..Default::default()
                })?;
                self.images.cache_disk(&disk);
                self.operations().wake();
            }
            None => self.images.put_disk(&disk)?,
        }
        self.queue
            .add(crate::controller::queue::Key::Disk(disk.id.clone()));
        Ok(MoveStart {
            disk: self.images.disk_response(&disk, false),
            operation: op.map(|o| (o, true)),
        })
    }

    /// Asks disk `id`'s move, the one operation `operation` follows, to stop
    /// (spec/34-operations.md D26): the leader sets `moving.cancel_asked`,
    /// which its mover acts on at its next round, and which no node may
    /// write (`cluster::sync`'s check lets a mover only keep `moving` as it
    /// is, or clear it). Idempotent: `false` when there is nothing to ask,
    /// the disk gone, its move ended or another's, or asked already. An
    /// operation is made only for a mover of feature level 5 (D30), which
    /// keeps the field when it writes the disk.
    pub async fn cancel_move_of(&self, id: &str, operation: &str) -> Result<bool, VmManagerError> {
        if !self.database().can_write() {
            return Err(crate::state::invalid(
                "only the cluster's leader cancels a disk move",
            ));
        }
        // Under the lock the mover's own writes take on this member.
        let _vms = self.vms.write().await;
        let mut d = match self.images.get_disk(id) {
            Ok(d) => d,
            Err(crate::images::ImageError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let Some(m) = d
            .moving
            .as_mut()
            .filter(|m| m.operation.as_deref() == Some(operation) && !m.cancel_asked)
        else {
            return Ok(false);
        };
        m.cancel_asked = true;
        self.images.put_disk(&d)?;
        self.queue
            .add(crate::controller::queue::Key::Disk(d.id.clone()));
        Ok(true)
    }

    /// A start of a move of disk `id` that writes `moving` as `spec` says
    /// (its mover, destination and operation as [`VmManager::move_disk`]
    /// writes them), and answers a repeated start as it does, but without
    /// its checks: for tests of the steps that follow.
    #[doc(hidden)]
    pub async fn __start_move_for_tests(
        &self,
        id: &str,
        spec: crate::images::MoveSpec,
        actor: &str,
    ) -> Result<MoveStart, VmManagerError> {
        let _vms = self.vms.write().await;
        let disk = self.images.get_disk(id)?;
        if let Some(r) = self.running_move(
            &disk,
            Some(spec.datastore.as_str()),
            self.operations_supported(),
        )? {
            return Ok(r);
        }
        let work = crate::operations::Work::MoveDisk {
            disk: disk.id.clone(),
            datastore: spec.datastore.clone(),
            node: spec.node.clone(),
            flatten: spec.flatten,
        };
        self.record_move_start(disk, spec, work, actor)
    }

    /// `POST /disks/{id}/move` (spec/24-storage.md §8.3): ask for disk `id` to
    /// go to `datastore`. One node, the mover, makes the move: the one that
    /// holds the file now and reaches the destination. A node-local
    /// destination is on the mover's node, so a disk moves between two
    /// nodes' own datastores in two steps, through a shared one.
    ///
    /// With operations on, the move is a `move-disk` operation's, written
    /// with it ([`VmManager::record_move_start`]), as `actor`'s; a start for
    /// the move in progress, to the same datastore, answers its operation,
    /// and one to another datastore is refused (spec/34-operations.md D25).
    pub async fn move_disk(
        &self,
        id: &str,
        datastore: &str,
        node: Option<&str>,
        flatten: bool,
        actor: &str,
    ) -> Result<MoveStart, VmManagerError> {
        use crate::images::{DiskPhase, ImageError, MoveSpec};
        let invalid = |m: String| -> VmManagerError { ImageError::invalid_disk(m).into() };
        self.require_datastores()?;
        let db = self.database();
        let vms = self.vms.write().await;
        let disk = self.images.get_disk(id)?;
        if disk.deletion_requested_at.is_some() {
            return Err(ImageError::InUse(format!("disk {} is being deleted", disk.name)).into());
        }
        let wanted = record::find(&db, datastore)?.map(|d| d.id);
        if let Some(r) = self.running_move(&disk, wanted.as_deref(), self.operations_supported())? {
            return Ok(r);
        }
        let mut disk = disk;
        if disk.phase != DiskPhase::Ready {
            return Err(
                ImageError::NotReady(format!("disk {} is {:?}", disk.name, disk.phase)).into(),
            );
        }
        if let Some(vm) = Self::disk_in_use(&vms, &disk.id) {
            return Err(ImageError::InUse(format!(
                "disk {} is in use by VM {vm}; stop it first",
                disk.name
            ))
            .into());
        }
        let dst = record::find(&db, datastore)?
            .ok_or_else(|| DatastoreError::NotFound(datastore.to_string()))?;
        if dst.id == disk.datastore {
            return Err(invalid(format!(
                "disk {} is on datastore {} already",
                disk.name, dst.name
            )));
        }
        let src = record::find(&db, &disk.datastore)?
            .ok_or_else(|| DatastoreError::NotFound(disk.datastore.clone()))?;
        // Between two pools of one hyperstor cluster, hyperstor moves the
        // volume (S41); onto or off hyperstor otherwise there is no copy
        // yet, so the move is refused here, before it is recorded.
        let hyperstor_move = hyperstor_move(&disk.name, &src, &dst).map_err(invalid)?;
        let me = self.local_node_id();
        let rows = |ds: &str| record::rows(&db, ds).unwrap_or_default();
        let reaches = |ds: &Datastore, n: &str| {
            ds.is_builtin() || (ds.on_node(n) && rows(&ds.id).get(n).is_some_and(|r| r.reachable))
        };
        let shared_src = self.images.is_shared(&disk);
        let vm_node = disk.attached_to.as_ref().and_then(|v| {
            vms.get(v)
                .and_then(|v| v.status.placement.as_ref().map(|p| p.node.clone()))
        });
        // Who holds the file now.
        let holder = if shared_src {
            disk.worker.clone()
        } else {
            disk.node.clone()
        };
        let mover = match (holder, self.cluster().is_some()) {
            (_, false) => me.clone(),
            // Hyperstor's API, as glidex's identity, which only servers
            // hold: the leader, which this is (O14).
            _ if hyperstor_move => me.clone(),
            (Some(h), true) if !shared_src || reaches(&dst, &h) => h,
            // A shared disk: any node reaching both, its VM's if placed.
            (_, true) if shared_src => {
                let src = record::find(&db, &disk.datastore)?
                    .ok_or_else(|| DatastoreError::NotFound(disk.datastore.clone()))?;
                let mut ok: Vec<String> = rows(&src.id)
                    .into_keys()
                    .filter(|n| reaches(&src, n) && reaches(&dst, n))
                    .collect();
                ok.sort();
                match &vm_node {
                    Some(p) => ok.into_iter().find(|n| n == p),
                    None => ok.into_iter().next(),
                }
                .ok_or_else(|| {
                    invalid(format!(
                        "no node reaches both datastore {} and {}",
                        disk.datastore, dst.name
                    ))
                })?
            }
            _ => return Err(invalid(format!("disk {} is on no node", disk.name))),
        };
        // A hyperstor move's mover only calls the cluster's API.
        if !hyperstor_move && !reaches(&dst, &mover) {
            return Err(invalid(format!(
                "node {mover}, which has disk {}, doesn't reach datastore {}",
                disk.name, dst.name
            )));
        }
        let dest_node = (!dst.is_shared()).then(|| mover.clone());
        if let Some(want) = node {
            let want = self.resolve_node(want)?;
            if dest_node.as_ref() != Some(&want) {
                return Err(invalid(format!(
                    "disk {} can only be moved by node {mover}, which has it: move it to a shared datastore first, then from there",
                    disk.name
                )));
            }
        }
        // Its VM must reach it where it goes.
        if let Some(p) = &vm_node {
            let ok = match &dest_node {
                Some(n) => n == p,
                None => reaches(&dst, p),
            };
            if !ok {
                return Err(invalid(format!(
                    "disk {}'s VM is on node {p}, which wouldn't reach it on datastore {}",
                    disk.name, dst.name
                )));
            }
        }
        if !dst.overcommit {
            let need = self.images.estimated_size(&disk);
            // A pool's space is the same from every node that reports it.
            let free = if hyperstor_move {
                rows(&dst.id)
                    .values()
                    .filter(|r| r.reachable)
                    .map(|r| r.free_bytes)
                    .max()
                    .unwrap_or(0)
            } else {
                rows(&dst.id).get(&mover).map(|r| r.free_bytes).unwrap_or(0)
            };
            if need > free {
                return Err(ImageError::InsufficientStorage {
                    message: format!(
                        "datastore {} has {free} bytes free on node {mover}, and disk {} needs {need}",
                        dst.name, disk.name
                    ),
                    details: serde_json::json!({ "free_bytes": free, "needed_bytes": need }),
                }
                .into());
            }
        }
        if shared_src {
            disk.worker = Some(mover.clone());
        }
        // Onto or off block volumes the copy is standalone, and onto them
        // raw (spec/24-storage.md §11.1).
        // Hyperstor flattens a linked disk's volume as it moves it (S41).
        let src_block = src.driver.is_block();
        let raw = dst.driver.is_block();
        let work = crate::operations::Work::MoveDisk {
            disk: disk.id.clone(),
            datastore: dst.id.clone(),
            node: dest_node.clone(),
            flatten,
        };
        let spec = MoveSpec {
            datastore: dst.id.clone(),
            node: dest_node,
            mover,
            flatten: flatten || raw || src_block,
            raw,
            operation: None,
            cancel_asked: false,
            bytes: 0,
        };
        // Under the lock, so a second start sees this one's write.
        let r = self.record_move_start(disk, spec, work, actor);
        drop(vms);
        r
    }
}

/// Whether a move of disk `disk` from `src` to `dst` is hyperstor's
/// `MoveVolume`, between two pools of one hyperstor cluster
/// (spec/24-storage.md S41): `Err` with why for a move onto or off
/// hyperstor from another driver, or between two hyperstor clusters, which
/// have no copy yet and are refused before they start.
pub(crate) fn hyperstor_move(disk: &str, src: &Datastore, dst: &Datastore) -> Result<bool, String> {
    use super::hyperstor::cluster_of;
    match (src.driver.is_hyperstor(), dst.driver.is_hyperstor()) {
        (false, false) => Ok(false),
        (true, false) => Err(format!(
            "disk {disk} can't be moved off a hyperstor datastore yet: only to another pool of its hyperstor cluster, and datastore {} isn't one",
            dst.name
        )),
        (false, true) => Err(format!(
            "disk {disk} can't be moved onto a hyperstor datastore yet: only between pools of one hyperstor cluster, and datastore {} isn't one",
            src.name
        )),
        (true, true) => match (cluster_of(&src.driver), cluster_of(&dst.driver)) {
            (Some(a), Some(b)) if a == b => Ok(true),
            (Some(a), Some(b)) => Err(format!(
                "disk {disk} can't be moved between hyperstor clusters yet: datastore {} is a pool of hyperstor cluster {a}, and datastore {} of {b}",
                src.name, dst.name
            )),
            _ => Err(format!(
                "disk {disk} can't be moved from datastore {} to {}: which hyperstor cluster each is a pool of isn't known (a datastore without its identity)",
                src.name, dst.name
            )),
        },
    }
}

/// A hyperstor `host` token for a node (S36), as the API answers it once.
pub struct HostTokenView {
    pub token: zeroize::Zeroizing<String>,
    pub node: String,
    pub host_name: String,
    pub api_address: String,
    pub expires_unix: u64,
    /// What to run on the node, with the token in `host.token`.
    pub command: String,
}

#[cfg(test)]
mod purge_tests {
    use super::super::hyperstor::volume_id_of;
    use super::super::hyperstor_fake::{CLUSTER, FakeHyperstor, FakeSecrets};
    use super::*;
    use crate::cluster::runtime::SecretsKey as _;
    use crate::images::{Disk, DiskOrigin, qemu_img::DiskFormat};
    use crate::sandbox::checkpoint::{self, Checkpoint, CheckpointDisk};
    use std::sync::Arc;

    /// A manager with hyperstor datastore `hs`, pool 1 of the fake.
    fn manager(fake: &FakeHyperstor) -> (tempfile::TempDir, Arc<VmManager>) {
        let dir = tempfile::tempdir().unwrap();
        let m = VmManager::with_db_path(dir.path().join("t.db")).unwrap();
        let ds = Datastore {
            id: "hs".into(),
            name: "hs".into(),
            driver: fake.driver(1, CLUSTER),
            nodes: Vec::new(),
            default_for_disks: false,
            overcommit: true,
            created_at: 1,
        };
        record::put(&m.database(), &ds, &record::root()).unwrap();
        let secrets = Arc::new(FakeSecrets::default());
        secrets
            .seal_value(
                &record::hyperstor_secret_owner("hs"),
                "key",
                &fake.identity.key,
            )
            .unwrap();
        m.set_secrets_key(secrets);
        (dir, m)
    }

    fn purges(fake: &FakeHyperstor) -> usize {
        fake.calls()
            .iter()
            .filter(|c| *c == "PurgeFromTrash")
            .count()
    }

    /// spec/24-storage.md S46: a deleted disk's volume leaves the trash, and
    /// no other does; one that isn't there, of the datastore's pool, is
    /// said so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deleted_disk_is_purged_from_the_trash() {
        let fake = FakeHyperstor::start().await;
        let (_dir, m) = manager(&fake);
        let (gone, other) = (volume_id_of("d-gone"), volume_id_of("d-other"));
        {
            let mut s = fake.state.lock().unwrap();
            s.trash.insert(gone.clone(), 1);
            s.trash.insert(other.clone(), 1);
            s.trash.insert(volume_id_of("d-elsewhere"), 2);
        }
        assert_eq!(m.purge_deleted_disk("hs", "d-gone").await.unwrap(), gone);
        {
            let s = fake.state.lock().unwrap();
            assert!(!s.trash.contains_key(&gone));
            assert!(s.trash.contains_key(&other), "the others stay");
        }
        for absent in ["d-gone", "d-never", "d-elsewhere"] {
            let e = m.purge_deleted_disk("hs", absent).await.unwrap_err();
            assert!(
                matches!(&e, VmManagerError::Image(ImageError::NotFound(_))),
                "{absent}: {e}"
            );
        }
        assert_eq!(purges(&fake), 1);
    }

    /// Nothing is purged while glidex still has the disk, however its id is
    /// written, or a checkpoint holds a snapshot of it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_disk_in_use_is_not_purged() {
        let fake = FakeHyperstor::start().await;
        let (_dir, m) = manager(&fake);
        let id = "0b9f5c1e-6a55-4d4e-9a5c-3c1d2e3f4a5b";
        let volume = volume_id_of(id);
        fake.state.lock().unwrap().trash.insert(volume.clone(), 1);
        let mut d = Disk::new(
            id.into(),
            "data".into(),
            "p".into(),
            DiskFormat::Raw,
            1 << 30,
            DiskOrigin::Blank,
        );
        d.datastore = "hs".into();
        m.images.put_disk(&d).unwrap();
        for spelled in [id.to_string(), id.to_uppercase(), volume.clone()] {
            let e = m.purge_deleted_disk("hs", &spelled).await.unwrap_err();
            assert!(e.to_string().contains("still there"), "{spelled}: {e}");
        }

        m.images.uncache_disk(id);
        let mut c = Checkpoint::new("c1".into(), "vm".into(), "p".into(), "n".into(), 1);
        c.disks = vec![CheckpointDisk {
            disk: id.into(),
            volume: volume.clone(),
            epoch: 1,
        }];
        checkpoint::create(&m.database(), &c).unwrap();
        let e = m.purge_deleted_disk("hs", id).await.unwrap_err();
        assert!(e.to_string().contains("checkpoint c1"), "{e}");
        assert_eq!(purges(&fake), 0);

        checkpoint::remove(&m.database(), "c1").unwrap();
        m.purge_deleted_disk("hs", id).await.unwrap();
        assert!(fake.state.lock().unwrap().trash.is_empty());
    }
}
