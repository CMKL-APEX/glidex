//! The VM table as `{meta, spec, status}` envelopes, the schema version and
//! its migration, and the per-object event rings (spec/12-reconciliation.md
//! §6). Disks, images and networks keep their own tables (`images`,
//! `network`); this module owns `vms` and `events`.

use crate::images::{self, Disk, ImageError};
use crate::models::{
    HostBootPolicy, PowerState, RestartPolicy, Vm, VmConfig, VmPhase, VmSpec, VmStatus,
};
use redb::{ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use thiserror::Error;

mod db;
pub use db::{
    Applied, Bell, Consistency, Db, Def, Forwarder, Glidex, LAST_APPLIED, LAST_MEMBERSHIP,
    MAX_WRITE_SET_BYTES, MIRROR_REVISION, Mirror, Op, Origin, RecTable, Replicator, SnapshotView,
    StoreError, Submitted, TableId, Tx, WRITE_SET_FORMAT, WriteSet, new_bell, ring,
};

const VMS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("vms");
const EVENTS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("events");
/// Shared with `tenancy` (same name and types).
const META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");

/// `meta.schema_version`: absent = 1 (flat VM records), 2 = envelopes,
/// 3 = nodes: placement, disk and network nodes, `Cluster` entities
/// (spec/14-clustering.md §17 C1), 4 = networks keyed by id
/// (spec/19-tenancy.md D24).
pub const SCHEMA_VERSION: u32 = 4;
const SCHEMA_ENVELOPES: u32 = 2;
const SCHEMA_NODES: u32 = 3;
const SCHEMA_KEY: &str = "schema_version";

/// Events kept per object.
pub const EVENTS_PER_OBJECT: usize = 50;

#[derive(Error, Debug)]
pub enum PersistenceError {
    #[error("Database error: {0}")]
    Database(#[from] redb::DatabaseError),
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("Transaction error: {0}")]
    Transaction(#[from] redb::TransactionError),
    #[error("Table error: {0}")]
    Table(#[from] redb::TableError),
    #[error("Storage error: {0}")]
    Storage(#[from] redb::StorageError),
    #[error("Commit error: {0}")]
    Commit(#[from] redb::CommitError),
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("VM not found: {0}")]
    VmNotFound(String),
    #[error(
        "database schema {0} is newer than this glidex (schema {SCHEMA_VERSION}); upgrade glidex"
    )]
    NewerSchema(u32),
    #[error("{0}")]
    Disk(#[from] ImageError),
    #[error("{0}")]
    Ipam(String),
    /// A NIC's MAC another VM's NIC has on the same network.
    #[error("{0}")]
    MacInUse(String),
}

/// `meta` of every resource (§6.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub name: String,
    pub project: String,
    pub created_at: u64,
    pub generation: u64,
    pub resource_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletion_requested_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub finalizers: Vec<String>,
}

/// How a [`Vm`] is stored: the envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmRecord {
    pub meta: Meta,
    pub spec: VmSpec,
    #[serde(default)]
    pub status: VmStatus,
}

impl From<Vm> for VmRecord {
    fn from(vm: Vm) -> Self {
        VmRecord {
            meta: Meta {
                id: vm.id,
                name: vm.name,
                project: vm.project,
                created_at: vm.created_at,
                generation: vm.generation,
                resource_version: vm.resource_version,
                deletion_requested_at: vm.deletion_requested_at,
                finalizers: vm.finalizers,
            },
            spec: vm.spec,
            status: vm.status,
        }
    }
}

impl From<VmRecord> for Vm {
    fn from(r: VmRecord) -> Self {
        Vm {
            id: r.meta.id,
            name: r.meta.name,
            project: r.meta.project,
            created_at: r.meta.created_at,
            generation: r.meta.generation,
            resource_version: r.meta.resource_version,
            deletion_requested_at: r.meta.deletion_requested_at,
            finalizers: r.meta.finalizers,
            spec: r.spec,
            status: r.status,
        }
    }
}

/// A schema-1 record: the flat `Vm` of earlier releases.
#[derive(Deserialize)]
struct LegacyVm {
    id: String,
    name: String,
    #[serde(default)]
    project: String,
    state: String,
    config: VmConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventKind {
    Normal,
    Warning,
}

/// One entry of an object's event ring (§6.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub at: u64,
    /// `api:<principal>`, `controller`, `guest`, `systemd` or `host`.
    pub actor: String,
    pub kind: EventKind,
    pub reason: String,
    pub message: String,
}

impl Event {
    pub fn new(
        actor: impl Into<String>,
        kind: EventKind,
        reason: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Event {
            at: crate::tenancy::now(),
            actor: actor.into(),
            kind,
            reason: reason.into(),
            message: message.into(),
        }
    }
}

/// Event ring key: `<kind>/<id>`.
pub fn event_key(kind: &str, id: &str) -> String {
    format!("{}/{}", kind, id)
}

/// One atomic write across the `vms`, `disks` and `events` tables, so a
/// VM and the disks it claims never disagree (spec 10-images.md §3).
#[derive(Default)]
pub struct Commit<'a> {
    pub put_vm: Option<&'a Vm>,
    /// The write is refused whole ([`PersistenceError::VmNotFound`]) when
    /// the store no longer has this VM: another server finished its
    /// deletion, and its disks were settled in that write.
    pub delete_vm: Option<&'a str>,
    pub put_disks: Vec<&'a Disk>,
    pub delete_disks: Vec<&'a str>,
    pub events: Vec<(String, Event)>,
    /// Addresses to reserve on cluster networks, in the same write:
    /// `(network, mac, vm id, nic)` (spec/14-clustering.md §11.4).
    pub reserve_ips: Vec<(String, String, String, u8)>,
    /// A new long operation, recorded in the same write
    /// (spec/34-operations.md D20: a migration's start and its operation
    /// are one write). Its row as `glidex-ops` writes it.
    pub begin_operation: Option<&'a crate::operations::Op>,
    /// Who asks for the write; `None`: [`Origin::Controller`]. A start
    /// that records an operation is the API's ([`Origin::Api`], D15).
    pub origin: Option<Origin>,
    /// The record `put_vm` was edited from (the writer's cached copy).
    /// When the stored record has moved on since, only the fields the
    /// writer changed are written onto it, so a write that reached the
    /// store without passing through the cache (another node's status
    /// write) isn't put back (#769).
    pub vm_read: Option<&'a Vm>,
}

pub struct VmStore {
    db: Arc<Db>,
}

impl VmStore {
    /// Open or create the database. Refuses a database written by a newer
    /// schema (§6.6).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, PersistenceError> {
        if let Some(parent) = path.as_ref().parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = Db::create(path.as_ref())?;
        // The database also holds credential hashes (credentials.rs), so
        // keep it readable by the control-plane user only.
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path.as_ref(), std::fs::Permissions::from_mode(0o600))?;
        }
        let store = Self { db: Arc::new(db) };
        if let Some(v) = store.schema_version()?
            && v > SCHEMA_VERSION
        {
            return Err(PersistenceError::NewerSchema(v));
        }
        Ok(store)
    }

    pub fn database(&self) -> Arc<Db> {
        self.db.clone()
    }

    pub fn schema_version(&self) -> Result<Option<u32>, PersistenceError> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(META_TABLE)?;
        Ok(t.get(SCHEMA_KEY)?.and_then(|v| {
            std::str::from_utf8(v.value())
                .ok()
                .and_then(|s| s.parse().ok())
        }))
    }

    /// Rewrite schema-1 VM records as envelopes, in one transaction
    /// (§6.6). Every migrated VM is stopped: the release that wrote them
    /// killed its guests when it stopped. Records this build can't read
    /// (e.g. a removed hypervisor) are left untouched. Returns how many
    /// records were rewritten.
    pub fn migrate(&self, on_host_boot: HostBootPolicy) -> Result<usize, PersistenceError> {
        let rewritten = self.migrate_to_envelopes(on_host_boot)?;
        self.migrate_to_nodes()?;
        self.migrate_network_ids()?;
        Ok(rewritten)
    }

    fn migrate_to_envelopes(
        &self,
        on_host_boot: HostBootPolicy,
    ) -> Result<usize, PersistenceError> {
        if self.schema_version()?.is_some() {
            return Ok(0);
        }
        let txn = self.db.begin(crate::store::Origin::Migration)?;
        let count;
        {
            let mut table = txn.open_table(VMS_TABLE)?;
            let mut rewritten = Vec::new();
            for entry in table.iter()? {
                let (key, value) = entry?;
                let bytes = value.value();
                if serde_json::from_slice::<VmRecord>(bytes).is_ok() {
                    continue;
                }
                let legacy: LegacyVm = match serde_json::from_slice(bytes) {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::warn!(
                            vm_id = key.value(),
                            "not migrating unreadable VM record: {}",
                            e
                        );
                        continue;
                    }
                };
                let mut vm = Vm::new(legacy.name, legacy.config);
                vm.id = legacy.id;
                vm.project = legacy.project;
                vm.spec.power = PowerState::Stopped;
                vm.spec.restart_policy = RestartPolicy::OnFailure;
                vm.spec.on_host_boot = on_host_boot;
                vm.status.phase = VmPhase::Stopped;
                vm.status.never_started = legacy.state == "created";
                rewritten.push((key.value().to_string(), serde_json::to_vec(&vm)?));
            }
            for (key, bytes) in &rewritten {
                table.insert(key.as_str(), bytes.as_slice())?;
            }
            count = rewritten.len();
            let mut meta = txn.open_table(META_TABLE)?;
            meta.insert(SCHEMA_KEY, SCHEMA_ENVELOPES.to_string().as_bytes())?;
        }
        txn.commit()?;
        Ok(count)
    }

    /// Schema 2 → 3, in one write (spec/14-clustering.md §6.6): every VM, disk
    /// and network belongs to the implicit node `local`; role links on the
    /// host move to the cluster; the `nodes` table gets its first row.
    fn migrate_to_nodes(&self) -> Result<(), PersistenceError> {
        if self.schema_version()?.is_some_and(|v| v >= SCHEMA_NODES) {
            return Ok(());
        }
        let local = crate::node::LOCAL_NODE;
        let now = crate::tenancy::now();
        let txn = self.db.begin(Origin::Migration)?;
        // Records this build can't parse are left as they are.
        let rewrite = |table: TableId,
                       f: &dyn Fn(&mut serde_json::Value) -> bool|
         -> Result<(), PersistenceError> {
            let mut t = txn.open_table(table.definition())?;
            let mut changed = Vec::new();
            for r in t.iter()? {
                let (k, v) = r?;
                if let Ok(mut j) = serde_json::from_slice::<serde_json::Value>(v.value())
                    && f(&mut j)
                {
                    changed.push((k.value().to_string(), serde_json::to_vec(&j)?));
                }
            }
            for (k, v) in changed {
                t.insert(k.as_str(), v.as_slice())?;
            }
            Ok(())
        };
        rewrite(TableId::Vms, &|j| {
            let Some(status) = j.get_mut("status").and_then(|s| s.as_object_mut()) else {
                return false;
            };
            if status.contains_key("placement") {
                return false;
            }
            status.insert(
                "placement".into(),
                serde_json::json!({ "node": local, "at": now }),
            );
            true
        })?;
        rewrite(TableId::Disks, &|j| {
            let Some(o) = j.as_object_mut() else {
                return false;
            };
            if o.contains_key("node") {
                return false;
            }
            o.insert("node".into(), local.into());
            true
        })?;
        rewrite(TableId::Networks, &|j| {
            let Some(o) = j.as_object_mut() else {
                return false;
            };
            if o.contains_key("scope") {
                return false;
            }
            o.insert("scope".into(), "node".into());
            o.insert("node".into(), local.into());
            true
        })?;
        // `Host::"local"` was the root of everything; it is now the cluster.
        rewrite(TableId::PolicyLinks, &|j| match j.get_mut("resource") {
            Some(r) if r.get("type").and_then(|t| t.as_str()) == Some("Host") => {
                r["type"] = "Cluster".into();
                true
            }
            _ => false,
        })?;
        {
            let mut nodes = txn.open_table(TableId::Nodes.definition())?;
            if nodes.get(local)?.is_none() {
                let probe = crate::node::SelfProbe::detect(&crate::node::Resources::default());
                let mut n = crate::node::Node::new(
                    local,
                    crate::node::NodeSpec {
                        name: probe.name.clone(),
                        role: crate::node::NodeRole::Server,
                        unschedulable: false,
                        labels: Default::default(),
                        br_int_datapath: Default::default(),
                        bridge_mappings: Default::default(),
                        drop_spare_files_before: None,
                        cordoned_devices: Default::default(),
                    },
                );
                n.status.capacity = probe.capacity;
                n.status.allocatable = probe.allocatable;
                n.status.features = probe.features;
                n.status.pci_devices = probe.pci_devices;
                n.status.pci_groups = probe.pci_groups;
                n.status.topology = probe.topology;
                n.status.cpu = probe.cpu;
                nodes.insert(local, serde_json::to_vec(&n)?.as_slice())?;
            }
            let mut meta = txn.open_table(META_TABLE)?;
            meta.insert(SCHEMA_KEY, SCHEMA_NODES.to_string().as_bytes())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Schema 3 → 4, in one write (spec/19-tenancy.md D24): networks get an id
    /// (derived from the name, so every server picks the same one) and are
    /// keyed by it, and so are the VM NICs and IPAM rows that named them.
    /// Their OVN objects keep the name (`ovn_key`), so nothing on the wire
    /// changes.
    fn migrate_network_ids(&self) -> Result<(), PersistenceError> {
        if self.schema_version()?.is_some_and(|v| v >= SCHEMA_VERSION) {
            return Ok(());
        }
        let txn = self.db.begin(Origin::Migration)?;
        let mut ids: std::collections::HashMap<String, String> = Default::default();
        {
            let mut t = txn.open_table(TableId::Networks.definition())?;
            let mut moved = Vec::new();
            for r in t.iter()? {
                let (k, v) = r?;
                let Ok(mut j) = serde_json::from_slice::<serde_json::Value>(v.value()) else {
                    continue;
                };
                let Some(o) = j.as_object_mut() else { continue };
                if o.contains_key("id") {
                    continue;
                }
                let name = k.value().to_string();
                let id = crate::network::legacy_id(&name);
                o.insert("id".into(), id.clone().into());
                o.insert("ovn_key".into(), name.clone().into());
                moved.push((name.clone(), id.clone(), serde_json::to_vec(&j)?));
                ids.insert(name, id);
            }
            for (name, id, v) in moved {
                t.remove(name.as_str())?;
                t.insert(id.as_str(), v.as_slice())?;
            }
        }
        let map = |n: &mut serde_json::Value| -> bool {
            match n.as_str().and_then(|s| ids.get(s)) {
                Some(id) => {
                    *n = id.clone().into();
                    true
                }
                None => false,
            }
        };
        {
            let mut t = txn.open_table(VMS_TABLE)?;
            let mut changed = Vec::new();
            for r in t.iter()? {
                let (k, v) = r?;
                let Ok(mut j) = serde_json::from_slice::<serde_json::Value>(v.value()) else {
                    continue;
                };
                let mut hit = false;
                for path in ["/spec/config/networks", "/status/nics"] {
                    if let Some(a) = j.pointer_mut(path).and_then(|a| a.as_array_mut()) {
                        for nic in a {
                            if let Some(n) = nic.get_mut("network") {
                                hit |= map(n);
                            }
                        }
                    }
                }
                if hit {
                    changed.push((k.value().to_string(), serde_json::to_vec(&j)?));
                }
            }
            for (k, v) in changed {
                t.insert(k.as_str(), v.as_slice())?;
            }
        }
        // IPAM: subnets are keyed `<network>`, reservations `<network>/<mac>`.
        for table in [TableId::IpamSubnets, TableId::IpamReservations] {
            let mut t = txn.open_table(table.definition())?;
            let mut moved = Vec::new();
            for r in t.iter()? {
                let (k, v) = r?;
                let key = k.value().to_string();
                let (net, rest) = match key.split_once('/') {
                    Some((n, m)) => (n.to_string(), Some(m.to_string())),
                    None => (key.clone(), None),
                };
                let Some(id) = ids.get(&net) else { continue };
                let Ok(mut j) = serde_json::from_slice::<serde_json::Value>(v.value()) else {
                    continue;
                };
                if let Some(n) = j.get_mut("network") {
                    map(n);
                }
                let new = match rest {
                    Some(m) => format!("{id}/{m}"),
                    None => id.clone(),
                };
                moved.push((key, new, serde_json::to_vec(&j)?));
            }
            for (old, new, v) in moved {
                t.remove(old.as_str())?;
                t.insert(new.as_str(), v.as_slice())?;
            }
        }
        {
            let mut meta = txn.open_table(META_TABLE)?;
            meta.insert(SCHEMA_KEY, SCHEMA_VERSION.to_string().as_bytes())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Load all VMs. Records this build can't decode are skipped with a
    /// warning and left in the database untouched.
    pub fn load_all(&self) -> Result<Vec<Vm>, PersistenceError> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(VMS_TABLE)?;
        let mut vms = Vec::new();
        for result in table.iter()? {
            let (key, value) = result?;
            match serde_json::from_slice::<Vm>(value.value()) {
                Ok(vm) => vms.push(vm),
                Err(e) => {
                    tracing::warn!(vm_id = key.value(), "Skipping unreadable VM record: {}", e)
                }
            }
        }
        Ok(vms)
    }

    pub fn save(&self, vm: &Vm) -> Result<(), PersistenceError> {
        self.commit(Commit {
            put_vm: Some(vm),
            ..Default::default()
        })
    }

    /// Apply a `Commit` in a single write transaction.
    pub fn commit(&self, c: Commit<'_>) -> Result<(), PersistenceError> {
        self.commit_vm(c).map(|_| ())
    }

    /// [`Self::commit`], returning the VM record as written: `put_vm`, or
    /// with `vm_read`, `put_vm`'s changes on the stored record.
    pub fn commit_vm(&self, c: Commit<'_>) -> Result<Option<Vm>, PersistenceError> {
        let write_txn = self
            .db
            .begin(c.origin.unwrap_or(crate::store::Origin::Controller))?;
        // The VM as stored before this write: the NICs it already had.
        let before = match c.put_vm {
            Some(vm) => read_vm(&write_txn, &vm.id)?,
            None => None,
        };
        let written = match (c.put_vm, c.vm_read, before.as_ref()) {
            (Some(vm), Some(read), Some(stored)) if stored != read => {
                Some(onto_stored(stored, read, vm)?)
            }
            (vm, _, _) => vm.cloned(),
        };
        {
            let mut table = write_txn.open_table(VMS_TABLE)?;
            if let Some(vm) = &written {
                let serialized = serde_json::to_vec(vm)?;
                table.insert(vm.id.as_str(), serialized.as_slice())?;
            }
            if let Some(id) = c.delete_vm {
                if table.remove(id)?.is_none() {
                    return Err(PersistenceError::VmNotFound(id.to_string()));
                }
                let mut events = write_txn.open_table(EVENTS_TABLE)?;
                events.remove(event_key("vm", id).as_str())?;
            }
        }
        for d in c.put_disks {
            images::write_disk(&write_txn, d)?;
        }
        for id in c.delete_disks {
            images::delete_disk_record(&write_txn, id)?;
        }
        for (network, mac, vm_id, nic) in &c.reserve_ips {
            reserve_nic(&write_txn, before.as_ref(), network, mac, vm_id, *nic)?;
        }
        if let Some(op) = c.begin_operation {
            let row = crate::operations::row(op)?;
            write_txn
                .open_table(TableId::Operations.definition())?
                .insert(op.meta.id.as_str(), row.as_slice())?;
        }
        for (key, event) in c.events {
            if c.delete_vm.is_some_and(|id| key == event_key("vm", id)) {
                continue;
            }
            push_event(&write_txn, &key, event)?;
        }
        write_txn.commit()?;
        Ok(written)
    }

    /// Append to an object's event ring on its own.
    pub fn push_event(&self, key: &str, event: Event) -> Result<(), PersistenceError> {
        let txn = self.db.begin(crate::store::Origin::Controller)?;
        push_event(&txn, key, event)?;
        txn.commit()?;
        Ok(())
    }

    /// An object's events, oldest first.
    pub fn events(&self, key: &str) -> Result<Vec<Event>, PersistenceError> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(EVENTS_TABLE)?;
        match t.get(key)? {
            Some(v) => Ok(serde_json::from_slice(v.value())?),
            None => Ok(Vec::new()),
        }
    }

    /// Drop an object's events (when it is deleted).
    pub fn delete_events(&self, key: &str) -> Result<(), PersistenceError> {
        let txn = self.db.begin(crate::store::Origin::Controller)?;
        {
            let mut t = txn.open_table(EVENTS_TABLE)?;
            t.remove(key)?;
        }
        txn.commit()?;
        Ok(())
    }
}

/// The `audit` table (spec/11-security.md §10), shared with `auth::store`.
const AUDIT_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("audit");

/// An audit line for a write the control plane made on its own (the VM
/// controller's `spec.power = Stopped`, spec/12-reconciliation.md §6.2; a
/// long operation's steps and end, spec/34-operations.md D9). `project` is
/// none for what is the cluster's own.
pub fn audit_system(
    db: &Db,
    actor: &str,
    action: &str,
    project: Option<&str>,
    target: &str,
    details: serde_json::Value,
) {
    let time = crate::auth::store::now_millis();
    let entry = crate::auth::store::AuditEntry {
        time,
        request_id: String::new(),
        principal: serde_json::json!({ "system": actor }),
        source: "-".into(),
        action: action.into(),
        project: project.map(Into::into),
        target: Some(target.into()),
        result: "ok".into(),
        error_code: None,
        policies: Vec::new(),
        details,
    };
    tracing::info!(target: "glidex_audit", "{}", serde_json::to_string(&entry).unwrap_or_default());
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // `s`: never collides with auth::store's all-digit sequence keys.
    let key = format!("{:016}-s{:07}", time, seq % 10_000_000);
    let write = || -> Result<(), PersistenceError> {
        let txn = db.begin(crate::store::Origin::Controller)?;
        {
            let mut t = txn.open_table(AUDIT_TABLE)?;
            t.insert(key.as_str(), serde_json::to_vec(&entry)?.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    };
    if let Err(e) = write() {
        tracing::error!("audit write failed: {}", e);
    }
}

/// VM `id` as the store has it now, read on its own (not from a manager's
/// cache): what a long operation's step reads after its record
/// (spec/34-operations.md D19).
pub fn stored_vm(db: &Db, id: &str) -> Result<Option<Vm>, StoreError> {
    let txn = db.begin_read()?;
    let Ok(table) = txn.open_table(VMS_TABLE) else {
        return Ok(None);
    };
    let vm = table
        .get(id)?
        .and_then(|v| serde_json::from_slice::<Vm>(v.value()).ok());
    Ok(vm)
}

/// Every VM as the store has it now, in one read: what an `evacuate` step
/// lists a node's VMs from (spec/34-operations.md D33).
pub fn stored_vms(db: &Db) -> Result<Vec<Vm>, StoreError> {
    let txn = db.begin_read()?;
    let Ok(table) = txn.open_table(VMS_TABLE) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for r in table.iter()? {
        let (_, v) = r?;
        if let Ok(vm) = serde_json::from_slice::<Vm>(v.value()) {
            out.push(vm);
        }
    }
    Ok(out)
}

/// Disk `id` as the store has it, `None` when there is no such record.
pub fn stored_disk(db: &Db, id: &str) -> Result<Option<crate::images::Disk>, StoreError> {
    stored_disk_and_failure(db, id, 0).map(|(d, _)| d)
}

/// Disk `id` as the store has it (`None`: no such record), and the message
/// of its last `MoveFailed` event at or after Unix ms `since_ms`, in one
/// read: what a disk move's operation follows (spec/34-operations.md D24).
pub fn stored_disk_and_failure(
    db: &Db,
    id: &str,
    since_ms: u64,
) -> Result<(Option<crate::images::Disk>, Option<String>), StoreError> {
    let txn = db.begin_read()?;
    let disk = match txn.open_table(crate::images::DISKS_TABLE) {
        Ok(t) => t
            .get(id)?
            .and_then(|v| serde_json::from_slice(v.value()).ok()),
        Err(_) => None,
    };
    let failed = match txn.open_table(EVENTS_TABLE) {
        Ok(t) => t
            .get(event_key("disk", id).as_str())?
            .and_then(|v| serde_json::from_slice::<Vec<Event>>(v.value()).ok())
            .unwrap_or_default()
            .into_iter()
            .rev()
            // An event's time is in seconds.
            .find(|e| e.reason == "MoveFailed" && e.at >= since_ms / 1000)
            .map(|e| e.message),
        Err(_) => None,
    };
    Ok((disk, failed))
}

/// Image `id` and, if asked, image `kernel`, as the store has them (`None`:
/// no such record), in one read: what a pull's operation follows
/// (spec/34-operations.md D29, O11).
pub fn stored_images(
    db: &Db,
    id: &str,
    kernel: Option<&str>,
) -> Result<(Option<images::Image>, Option<images::Image>), StoreError> {
    let txn = db.begin_read()?;
    let Ok(t) = txn.open_table(images::IMAGES_TABLE) else {
        return Ok((None, None));
    };
    let read = |k: &str| -> Result<Option<images::Image>, StoreError> {
        Ok(t.get(k)?
            .and_then(|v| serde_json::from_slice(v.value()).ok()))
    };
    let image = read(id)?;
    let kernel = match kernel {
        Some(k) => read(k)?,
        None => None,
    };
    Ok((image, kernel))
}

/// `edited`'s changes from `read` applied to `stored`: a field the writer
/// left as it read it takes the stored value; one it changed takes its
/// own. `generation` and `resource_version` move on from the stored ones
/// by as much as the writer moved them.
fn onto_stored(stored: &Vm, read: &Vm, edited: &Vm) -> Result<Vm, PersistenceError> {
    let merged = merge3(
        serde_json::to_value(stored)?,
        &serde_json::to_value(read)?,
        serde_json::to_value(edited)?,
    );
    let mut vm: Vm = serde_json::from_value(merged)?;
    vm.generation = stored.generation + edited.generation.saturating_sub(read.generation);
    vm.resource_version = stored.resource_version
        + edited
            .resource_version
            .saturating_sub(read.resource_version);
    Ok(vm)
}

/// A three-way merge of JSON values: objects key by key, anything else
/// whole.
fn merge3(
    stored: serde_json::Value,
    read: &serde_json::Value,
    edited: serde_json::Value,
) -> serde_json::Value {
    use serde_json::Value;
    if edited == *read {
        return stored;
    }
    match (stored, read, edited) {
        (Value::Object(mut s), Value::Object(r), Value::Object(e)) => {
            // A key the writer removed (an `Option` it set to `None`).
            for k in r.keys().filter(|k| !e.contains_key(*k)) {
                s.remove(k);
            }
            for (k, ev) in e {
                let v = match (r.get(&k), s.remove(&k)) {
                    (Some(rv), Some(sv)) => merge3(sv, rv, ev),
                    // One the store has since removed and the writer left as
                    // it read it stays removed (#914).
                    (Some(rv), None) if *rv == ev => continue,
                    // A key the writer added, or one the store has since
                    // removed and the writer changed: the writer's.
                    _ => ev,
                };
                s.insert(k, v);
            }
            Value::Object(s)
        }
        (_, _, e) => e,
    }
}

fn read_vm(tx: &Tx<'_>, id: &str) -> Result<Option<Vm>, PersistenceError> {
    let table = tx.open_table(VMS_TABLE)?;
    let vm = table
        .get(id)?
        .and_then(|v| serde_json::from_slice::<Vm>(v.value()).ok());
    Ok(vm)
}

/// Whether `vm` has a NIC with `mac` on `network`, in its spec or on its
/// running ports.
fn has_nic(vm: &Vm, network: &str, mac: &str) -> bool {
    vm.spec_nics()
        .into_iter()
        .chain(vm.port_nics())
        .any(|(_, n, m)| n == network && m.eq_ignore_ascii_case(mac))
}

/// Reserve `(network, mac)`'s address for `vm_id`. A MAC is unique on its
/// network: one another VM's NIC holds is refused. A reservation left by a
/// VM or NIC that is gone (freed later by the network controller) is taken
/// over. A NIC `before` (the VM as stored) already had is let be even when
/// another VM's NIC holds the address, so that a store written before MACs
/// were checked still saves; that NIC gets no address of its own.
fn reserve_nic(
    tx: &Tx<'_>,
    before: Option<&Vm>,
    network: &str,
    mac: &str,
    vm_id: &str,
    nic: u8,
) -> Result<(), PersistenceError> {
    let owner = match crate::ipam::reserve(tx, network, mac, vm_id, nic) {
        Ok(_) => return Ok(()),
        Err(crate::ipam::IpamError::MacInUse { vm_id: owner, .. }) => owner,
        Err(e) => return Err(PersistenceError::Ipam(e.to_string())),
    };
    let held = read_vm(tx, &owner)?.is_some_and(|o| has_nic(&o, network, mac));
    if !held {
        crate::ipam::release(tx, network, mac)
            .and_then(|()| crate::ipam::reserve(tx, network, mac, vm_id, nic))
            .map_err(|e| PersistenceError::Ipam(e.to_string()))?;
        return Ok(());
    }
    if before.is_some_and(|b| b.id == vm_id && has_nic(b, network, mac)) {
        tracing::warn!(
            vm = vm_id,
            other = %owner,
            network,
            mac,
            "another VM has a NIC with this MAC on this network; this one gets no address"
        );
        return Ok(());
    }
    Err(PersistenceError::MacInUse(format!(
        "MAC {mac} is in use on network {network} by another VM's NIC"
    )))
}

/// Append `event` to the ring at `key` inside `txn`.
pub fn push_event(txn: &Tx<'_>, key: &str, event: Event) -> Result<(), PersistenceError> {
    let mut t = txn.open_table(EVENTS_TABLE)?;
    let mut ring: Vec<Event> = match t.get(key)? {
        Some(v) => serde_json::from_slice(v.value()).unwrap_or_default(),
        None => Vec::new(),
    };
    ring.push(event);
    if ring.len() > EVENTS_PER_OBJECT {
        let extra = ring.len() - EVENTS_PER_OBJECT;
        ring.drain(..extra);
    }
    let bytes = serde_json::to_vec(&ring)?;
    t.insert(key, bytes.as_slice())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy(id: &str, state: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "name": format!("vm-{id}"), "project": "p1", "state": state,
            "config": { "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": "" },
            "socket_path": "/x", "console_socket_path": "/y", "log_path": "/z", "hypervisor": "cloudhypervisor"
        })
    }

    fn put_raw(store: &VmStore, id: &str, v: &serde_json::Value) {
        let txn = store.db.begin(crate::store::Origin::Controller).unwrap();
        {
            let mut t = txn.open_table(VMS_TABLE).unwrap();
            t.insert(id, serde_json::to_vec(v).unwrap().as_slice())
                .unwrap();
        }
        txn.commit().unwrap();
    }

    #[test]
    fn schema_one_records_migrate_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let store = VmStore::open(dir.path().join("db")).unwrap();
        put_raw(&store, "a", &legacy("a", "running"));
        put_raw(&store, "b", &legacy("b", "created"));
        let mut fc = legacy("c", "stopped");
        fc["config"]["hypervisor"] = "firecracker".into();
        put_raw(&store, "c", &fc);

        assert_eq!(store.migrate(HostBootPolicy::Stop).unwrap(), 2);
        assert_eq!(store.schema_version().unwrap(), Some(SCHEMA_VERSION));
        let mut vms = store.load_all().unwrap();
        vms.sort_by(|x, y| x.id.cmp(&y.id));
        assert_eq!(
            vms.len(),
            2,
            "the firecracker record is skipped, not dropped"
        );
        assert_eq!(
            (
                vms[0].spec.power,
                vms[0].status.phase,
                vms[0].status.never_started
            ),
            (PowerState::Stopped, VmPhase::Stopped, false)
        );
        assert!(vms[1].status.never_started);
        assert_eq!(vms[0].spec.on_host_boot, HostBootPolicy::Stop);
        assert_eq!(vms[0].project, "p1");
        // Idempotent.
        assert_eq!(store.migrate(HostBootPolicy::Resume).unwrap(), 0);
    }

    #[test]
    fn newer_schemas_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        {
            let store = VmStore::open(&path).unwrap();
            let txn = store.db.begin(crate::store::Origin::Controller).unwrap();
            {
                let mut t = txn.open_table(META_TABLE).unwrap();
                t.insert(SCHEMA_KEY, b"5".as_slice()).unwrap();
            }
            txn.commit().unwrap();
        }
        assert!(matches!(
            VmStore::open(&path),
            Err(PersistenceError::NewerSchema(5))
        ));
    }

    /// C1 acceptance: a schema-2 database (before nodes) migrates in one
    /// write, and a second run changes nothing.
    #[test]
    fn schema_two_migrates_to_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let store = VmStore::open(dir.path().join("db")).unwrap();
        let db = store.database();
        let vm = {
            let config: VmConfig = serde_json::from_value(serde_json::json!({
                "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": ""
            }))
            .unwrap();
            Vm::new("old".into(), config)
        };
        db.write(Origin::System, |tx| -> Result<(), PersistenceError> {
            let mut vms = tx.open_table(TableId::Vms.definition())?;
            vms.insert(&vm.id, serde_json::to_vec(&vm)?.as_slice())?;
            let mut disks = tx.open_table(TableId::Disks.definition())?;
            disks.insert("d1", br#"{"id":"d1","name":"n","format":"qcow2","size_bytes":1048576,"origin":"blank","created_at":1}"#.as_slice())?;
            let mut nets = tx.open_table(TableId::Networks.definition())?;
            nets.insert("n1", br#"{"name":"n1","bridge":"b","mode":"nat","port_type":"tap","created_at":1}"#.as_slice())?;
            let mut links = tx.open_table(TableId::PolicyLinks.definition())?;
            links.insert(
                "link.a",
                br#"{"id":"link.a","template":"role.system-admin","principal":{"type":"User","id":"u"},"resource":{"type":"Host"},"created_by":"t","created_at":1}"#.as_slice(),
            )?;
            links.insert(
                "link.b",
                br#"{"id":"link.b","template":"role.viewer","principal":{"type":"User","id":"u"},"resource":{"type":"Project","id":"p"},"created_by":"t","created_at":1}"#.as_slice(),
            )?;
            let mut meta = tx.open_table(TableId::Meta.definition())?;
            meta.insert(SCHEMA_KEY, b"2".as_slice())?;
            Ok(())
        })
        .unwrap();

        assert_eq!(store.migrate(HostBootPolicy::Stop).unwrap(), 0);
        assert_eq!(store.schema_version().unwrap(), Some(SCHEMA_VERSION));
        let vms = store.load_all().unwrap();
        assert_eq!(vms[0].status.placement.as_ref().unwrap().node, "local");
        let txn = db.begin_read().unwrap();
        let get = |t: TableId, k: &str| -> serde_json::Value {
            let t = txn.open_table(t.definition()).unwrap();
            serde_json::from_slice(t.get(k).unwrap().unwrap().value()).unwrap()
        };
        assert_eq!(get(TableId::Disks, "d1")["node"], "local");
        let net = get(TableId::Networks, &crate::network::legacy_id("n1"));
        assert_eq!(
            (net["scope"].as_str(), net["node"].as_str()),
            (Some("node"), Some("local"))
        );
        assert_eq!(
            get(TableId::PolicyLinks, "link.a")["resource"]["type"],
            "Cluster"
        );
        assert_eq!(
            get(TableId::PolicyLinks, "link.b")["resource"]["type"],
            "Project"
        );
        let node: crate::node::Node = serde_json::from_value(get(TableId::Nodes, "local")).unwrap();
        assert_eq!(node.status.phase, crate::node::NodePhase::Active);
        // The typed readers still load what the migration wrote.
        assert_eq!(
            crate::node::NodeStore::new(db.clone())
                .list()
                .unwrap()
                .len(),
            1
        );
        drop(txn);

        // Idempotent: nothing is written the second time.
        let rev = db.revision();
        store.migrate(HostBootPolicy::Stop).unwrap();
        assert_eq!(db.revision(), rev);
    }

    #[test]
    fn envelopes_round_trip_and_events_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let store = VmStore::open(dir.path().join("db")).unwrap();
        store.migrate(HostBootPolicy::Resume).unwrap();
        let config: VmConfig = serde_json::from_value(serde_json::json!({
            "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": ""
        }))
        .unwrap();
        let vm = Vm::new("x".into(), config);
        store.save(&vm).unwrap();
        let raw = serde_json::to_value(&vm).unwrap();
        assert_eq!(raw["meta"]["generation"], 1);
        assert_eq!(raw["spec"]["power"], "stopped");
        assert_eq!(store.load_all().unwrap(), vec![vm.clone()]);

        let key = event_key("vm", &vm.id);
        for i in 0..(EVENTS_PER_OBJECT + 5) {
            store
                .push_event(
                    &key,
                    Event::new("controller", EventKind::Normal, "Tick", i.to_string()),
                )
                .unwrap();
        }
        let ev = store.events(&key).unwrap();
        assert_eq!(ev.len(), EVENTS_PER_OBJECT);
        assert_eq!(ev[0].message, "5");
        store
            .commit(Commit {
                delete_vm: Some(&vm.id),
                ..Default::default()
            })
            .unwrap();
        assert!(store.events(&key).unwrap().is_empty());
    }

    /// D24: a schema-3 database's networks, the VM NICs on them and their
    /// IPAM rows move to the network's id; its OVN objects keep the name.
    #[test]
    fn schema_three_keys_networks_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = VmStore::open(dir.path().join("db")).unwrap();
        let db = store.database();
        let mut vm = {
            let config: VmConfig = serde_json::from_value(serde_json::json!({
                "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": "",
                "networks": [{"network": "lab"}, {"network": "gone"}]
            }))
            .unwrap();
            Vm::new("old".into(), config)
        };
        vm.status.nics.push(crate::models::NicStatus {
            network: "lab".into(),
            nic_index: 0,
            mac: "02:00:00:00:00:01".into(),
            port: None,
            ipv4: None,
            port_ok: false,
            metadata_index: None,
            backend: None,
            vfio: None,
            down: false,
        });
        db.write(Origin::System, |tx| -> Result<(), PersistenceError> {
            let mut vms = tx.open_table(TableId::Vms.definition())?;
            vms.insert(&vm.id, serde_json::to_vec(&vm)?.as_slice())?;
            let mut nets = tx.open_table(TableId::Networks.definition())?;
            nets.insert("lab", br#"{"name":"lab","scope":"cluster","bridge":"br-int","mode":"nat","port_type":"tap","created_at":1}"#.as_slice())?;
            let mut subnets = tx.open_table(TableId::IpamSubnets.definition())?;
            subnets.insert("lab", br#"{"network":"lab","cidr":"10.89.0.0/24","gateway":"10.89.0.1","pool":["10.89.0.2","10.89.0.254"]}"#.as_slice())?;
            let mut res = tx.open_table(TableId::IpamReservations.definition())?;
            res.insert("lab/02:00:00:00:00:01", br#"{"network":"lab","mac":"02:00:00:00:00:01","ip":"10.89.0.2","vm_id":"v","nic":0}"#.as_slice())?;
            let mut meta = tx.open_table(TableId::Meta.definition())?;
            meta.insert(SCHEMA_KEY, b"3".as_slice())?;
            Ok(())
        })
        .unwrap();

        store.migrate(HostBootPolicy::Stop).unwrap();
        assert_eq!(store.schema_version().unwrap(), Some(4));
        let id = crate::network::legacy_id("lab");
        let txn = db.begin_read().unwrap();
        let get = |t: TableId, k: &str| -> Option<serde_json::Value> {
            let t = txn.open_table(t.definition()).unwrap();
            t.get(k)
                .unwrap()
                .map(|v| serde_json::from_slice(v.value()).unwrap())
        };
        let net = get(TableId::Networks, &id).unwrap();
        assert_eq!(
            (net["id"].as_str(), net["ovn_key"].as_str()),
            (Some(id.as_str()), Some("lab"))
        );
        assert!(get(TableId::Networks, "lab").is_none());
        let n: crate::network::Network = serde_json::from_value(net).unwrap();
        assert_eq!(n.ovn_key(), "lab");
        assert_eq!(
            get(TableId::IpamSubnets, &id).unwrap()["network"],
            id.as_str()
        );
        assert!(get(TableId::IpamSubnets, "lab").is_none());
        let r = get(
            TableId::IpamReservations,
            &format!("{id}/02:00:00:00:00:01"),
        )
        .unwrap();
        assert_eq!(r["network"], id.as_str());
        drop(txn);
        let vms = store.load_all().unwrap();
        let nets: Vec<&str> = vms[0]
            .config()
            .networks
            .iter()
            .map(|a| a.network.as_str())
            .collect();
        // A NIC on a network that no longer exists keeps what it had.
        assert_eq!(nets, vec![id.as_str(), "gone"]);
        assert_eq!(vms[0].status.nics[0].network, id);
        // Idempotent.
        store.migrate(HostBootPolicy::Stop).unwrap();
        assert_eq!(
            store.load_all().unwrap()[0].config().networks[0].network,
            id
        );
    }

    /// #769: a three-way merge keeps the store's changes where the writer
    /// left a value as it read it; the writer's own changes, removals
    /// included, win.
    #[test]
    fn a_merge_keeps_what_only_the_store_changed() {
        use serde_json::json;
        let read = json!({"a": 1, "b": {"x": 1, "y": 1}, "c": "keep", "gone": 1, "l": [1]});
        let stored = json!({"a": 2, "b": {"x": 2, "y": 1}, "c": "keep", "gone": 1, "l": [1, 2]});
        let edited = json!({"a": 1, "b": {"x": 1, "y": 3}, "c": "mine", "new": 1, "l": [1]});
        assert_eq!(
            merge3(stored.clone(), &read, edited),
            json!({"a": 2, "b": {"x": 2, "y": 3}, "c": "mine", "new": 1, "l": [1, 2]})
        );
        // A writer that changed nothing writes the stored record.
        assert_eq!(merge3(stored.clone(), &read, read.clone()), stored);
        // #914: a key the store has since removed stays removed unless the
        // writer changed it; brought back, a migration target's write of
        // its step differed from the leader's record in more than the step.
        let read = json!({"s": {"op": "evacuate", "m": {"phase": 1}, "gone": 1}});
        let stored = json!({"s": {"m": {"phase": 1}}});
        let edited = json!({"s": {"op": "evacuate", "m": {"phase": 2}, "gone": 2}});
        assert_eq!(
            merge3(stored, &read, edited),
            json!({"s": {"m": {"phase": 2}, "gone": 2}})
        );
    }

    /// A commit reserves a NIC's address only for a MAC no other VM's NIC
    /// has on the network; a reservation whose NIC is gone is taken over,
    /// and a VM stored with a taken MAC before the check still saves.
    #[test]
    fn commits_reserve_a_mac_for_one_vm() {
        let dir = tempfile::tempdir().unwrap();
        let store = VmStore::open(dir.path().join("db")).unwrap();
        store.migrate(HostBootPolicy::Resume).unwrap();
        let db = store.database();
        db.write(Origin::Network, |tx| {
            crate::ipam::allocate_subnet(
                tx,
                "n",
                Some("10.89.9.0/29".parse().unwrap()),
                "10.89.0.0/16".parse().unwrap(),
                &[],
            )
        })
        .unwrap();
        let mac = "52:54:00:00:00:01";
        let new_vm = |name: &str| {
            let config: VmConfig = serde_json::from_value(serde_json::json!({
                "vcpu_count": 1, "mem_size_mib": 512, "rootfs_path": "/r", "kernel_args": "",
                "networks": [{"network": "n", "mac": mac}]
            }))
            .unwrap();
            Vm::new(name.into(), config)
        };
        let put = |vm: &Vm| {
            store.commit(Commit {
                put_vm: Some(vm),
                reserve_ips: vec![("n".into(), mac.into(), vm.id.clone(), 0)],
                ..Default::default()
            })
        };
        let owner = || {
            crate::ipam::list_reservations(&db).unwrap()[0]
                .vm_id
                .clone()
        };
        let a = new_vm("a");
        put(&a).unwrap();
        put(&a).unwrap();
        assert_eq!(owner(), a.id);

        let b = new_vm("b");
        assert!(matches!(put(&b), Err(PersistenceError::MacInUse(_))));
        assert!(store.load_all().unwrap().iter().all(|v| v.id != b.id));

        // Stored before MACs were checked: b saves, a keeps the address.
        store.save(&b).unwrap();
        put(&b).unwrap();
        assert_eq!(owner(), a.id);

        // a's NIC is gone: c takes the address over.
        store
            .commit(Commit {
                delete_vm: Some(&a.id),
                ..Default::default()
            })
            .unwrap();
        store
            .commit(Commit {
                delete_vm: Some(&b.id),
                ..Default::default()
            })
            .unwrap();
        let c = new_vm("c");
        put(&c).unwrap();
        assert_eq!(owner(), c.id);
        assert_eq!(crate::ipam::list_reservations(&db).unwrap().len(), 1);
    }
}
