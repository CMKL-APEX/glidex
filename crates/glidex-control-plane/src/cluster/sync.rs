//! What a server gives its nodes (spec/14-clustering.md §6.5, §8, §12.3): a
//! filtered copy of the store (`list`), the changes after a revision
//! (`watch`), heartbeats, and the rules for the status writes a node may
//! make. A node sees and changes only what is placed or bound on it.

use super::runtime::Cluster;
use crate::store::{Db, Op, Origin, StoreError, TableId, WRITE_SET_FORMAT, WriteSet};
use redb::ReadableTable;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One write log entry: its revision and the writes.
pub type Entry = (u64, Arc<WriteSet>);

/// Recent applied write sets, for watches. A node that asks for older ones
/// re-lists (`410 Gone`).
pub struct WriteLog {
    inner: Mutex<LogInner>,
    notify: tokio::sync::watch::Sender<u64>,
    cap: usize,
}

struct LogInner {
    entries: VecDeque<(u64, Arc<WriteSet>)>,
    /// Revision up to which the log is complete from `first`.
    last: u64,
    first: u64,
}

impl WriteLog {
    pub fn new(cap: usize) -> Arc<WriteLog> {
        Arc::new(WriteLog {
            inner: Mutex::new(LogInner {
                entries: VecDeque::new(),
                last: 0,
                first: 0,
            }),
            notify: tokio::sync::watch::channel(0).0,
            cap,
        })
    }

    /// Follow `db` from now on.
    pub fn follow(self: &Arc<Self>, db: &Arc<Db>) {
        let me = self.clone();
        let mut rx = db.subscribe();
        me.reset(db.revision());
        let db = db.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    // An installed snapshot (or a re-list): its changes are in
                    // no write set, so watches from before it list again.
                    Ok(a) if a.keys.is_empty() => me.reset(a.revision),
                    Ok(a) => me.push(a.revision, a.ws),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        me.reset(db.revision())
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    }

    fn push(&self, rev: u64, ws: Arc<WriteSet>) {
        let mut g = self.inner.lock().unwrap();
        // Already covered: a lagged receiver catching up past a reset.
        if rev <= g.last {
            return;
        }
        g.entries.push_back((rev, ws));
        g.last = rev;
        while g.entries.len() > self.cap {
            if let Some((i, _)) = g.entries.pop_front() {
                g.first = i;
            }
        }
        drop(g);
        let _ = self.notify.send(rev);
    }

    /// Forget the log: it is complete again from `rev`, so a watch from
    /// before it gets `410` and lists, and the list (at `rev` or later) can
    /// watch on.
    fn reset(&self, rev: u64) {
        let mut g = self.inner.lock().unwrap();
        g.entries.clear();
        g.first = rev;
        g.last = rev;
        drop(g);
        let _ = self.notify.send(rev);
    }

    /// Entries after `from`, or `None` if `from` is older than the log.
    /// The returned revision is how far the log has seen.
    pub fn after(&self, from: u64, max: usize) -> Option<(u64, Vec<Entry>)> {
        let g = self.inner.lock().unwrap();
        if from < g.first {
            return None;
        }
        let out: Vec<_> = g
            .entries
            .iter()
            .filter(|(i, _)| *i > from)
            .take(max)
            .cloned()
            .collect();
        let upto = out.last().map(|(i, _)| *i).unwrap_or(g.last);
        Some((upto.max(from), out))
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.notify.subscribe()
    }

    pub fn last(&self) -> u64 {
        self.inner.lock().unwrap().last
    }
}

fn get_json(db: &Db, table: TableId, key: &str) -> Option<Value> {
    let txn = db.begin_read().ok()?;
    let t = txn.open_table(table.definition()).ok()?;
    let v = t.get(key).ok()??;
    serde_json::from_slice(v.value()).ok()
}

fn placed_on(rec: &Value, node: &str) -> bool {
    rec.pointer("/status/placement/node")
        .and_then(|n| n.as_str())
        == Some(node)
}

/// Whether a VM record is `node`'s to see: placed on it, or migrating to
/// it (spec/32-live-migration.md §4: the target prepares from the record
/// and relays only for it). A failed migration's last write the target
/// sees says `Failed`; its copy goes at its next list.
fn vm_is_nodes(rec: &Value, node: &str) -> bool {
    placed_on(rec, node)
        || rec
            .pointer("/status/migration/target")
            .and_then(|n| n.as_str())
            == Some(node)
}

/// Ids of the VMs placed on `node`.
pub fn node_vms(db: &Db, node: &str) -> Vec<(String, Value)> {
    let Ok(txn) = db.begin_read() else {
        return Vec::new();
    };
    let Ok(t) = txn.open_table(TableId::Vms.definition()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Ok(it) = t.iter() {
        for r in it.flatten() {
            if let Ok(v) = serde_json::from_slice::<Value>(r.1.value())
                && placed_on(&v, node)
            {
                out.push((r.0.value().to_string(), v));
            }
        }
    }
    out
}

/// Tables a node receives in full: catalogs and names that hold no secrets.
/// The deny list and the issued certificates (serials, nodes, expiry) let
/// an agent refuse a revoked peer as a server does (spec/14-clustering.md
/// D33).
const SHARED: [TableId; 10] = [
    TableId::Projects,
    TableId::Meta,
    TableId::Images,
    TableId::Networks,
    TableId::Nodes,
    TableId::ImageMeta,
    TableId::ImageCaches,
    TableId::CaBundle,
    TableId::NodeDenylist,
    TableId::IssuedCerts,
];

/// Shared like `SHARED`, but only with nodes that know these tables
/// (`DATASTORE_FEATURE_LEVEL`): an older agent can't read a write set that
/// names a table it doesn't know (spec/14-clustering.md §6.6).
const SHARED_DATASTORES: [TableId; 2] = [TableId::Datastores, TableId::DatastoreNodes];

/// Whether `node` acts on disk `d`: bound to it, or (a shared disk, bound
/// to none) its worker (spec/24-storage.md S6).
fn disk_is_nodes(d: &Value, node: &str) -> bool {
    d["node"] == node || (d["node"].is_null() && d["worker"] == node)
}

/// Whether `node` is to remove what a move of disk `d` left behind
/// (spec/24-storage.md S54), whether it acts on the disk or not.
fn disk_left_to(d: &Value, node: &str) -> bool {
    d["left_behind"]
        .as_array()
        .is_some_and(|l| l.iter().any(|l| l["by"] == node))
}

/// The feature level `node` reports (1 when it says nothing).
fn node_level(db: &Db, node: &str) -> u32 {
    get_json(db, TableId::Nodes, node)
        .and_then(|n| n.pointer("/status/features/feature_level")?.as_u64())
        .map(|l| l as u32)
        .unwrap_or(1)
}

/// The part of `ws` a node may see: shared catalogs, and the VMs, disks,
/// events and credentials that are its own. Deletions of keys in its tables
/// pass (an id reveals nothing).
pub fn filter_for(db: &Db, node: &str, ws: &WriteSet) -> WriteSet {
    let mut mine: Option<HashSet<String>> = None;
    let mut creds: Option<HashSet<String>> = None;
    let mut level: Option<u32> = None;
    let mut ops = Vec::new();
    for op in &ws.ops {
        let t = op.table();
        let key = String::from_utf8_lossy(op.key()).into_owned();
        let keep = if SHARED.contains(&t) {
            true
        } else if SHARED_DATASTORES.contains(&t) {
            *level.get_or_insert_with(|| node_level(db, node))
                >= crate::datastore::record::DATASTORE_FEATURE_LEVEL
        } else if t == TableId::Checkpoints {
            // A checkpoint is its VM's node's (spec/33-agent-sandboxes.md
            // D15), and only for a node that knows the table.
            *level.get_or_insert_with(|| node_level(db, node))
                >= crate::sandbox::checkpoint::CHECKPOINT_FEATURE_LEVEL
                && match op {
                    Op::Put { value, .. } => serde_json::from_slice::<Value>(value)
                        .map(|v| v["node"] == node)
                        .unwrap_or(false),
                    Op::Delete { .. } => true,
                }
        } else {
            match (t, op) {
                (TableId::Vms, Op::Put { value, .. }) => serde_json::from_slice::<Value>(value)
                    .map(|v| vm_is_nodes(&v, node))
                    .unwrap_or(false),
                (TableId::Vms, Op::Delete { .. }) => true,
                // A shared disk goes to every node: when the leader moves its
                // worker, the old one must hear it is no longer (S6).
                (TableId::Disks, Op::Put { value, .. }) => serde_json::from_slice::<Value>(value)
                    .map(|v| {
                        disk_is_nodes(&v, node)
                            || disk_left_to(&v, node)
                            || (v["node"].is_null() && !v["worker"].is_null())
                    })
                    .unwrap_or(false),
                (TableId::Disks, Op::Delete { .. }) => true,
                (TableId::Events, Op::Delete { .. }) => true,
                (TableId::Events, Op::Put { .. }) => {
                    let m = mine.get_or_insert_with(|| {
                        node_vms(db, node).into_iter().map(|(id, _)| id).collect()
                    });
                    let local_put = ws.ops.iter().filter_map(|o| match o {
                        Op::Put {
                            table: TableId::Vms,
                            key,
                            value,
                        } if serde_json::from_slice::<Value>(value)
                            .map(|v| placed_on(&v, node))
                            .unwrap_or(false) =>
                        {
                            Some(String::from_utf8_lossy(key).into_owned())
                        }
                        _ => None,
                    });
                    let ids: HashSet<String> = local_put.collect();
                    match key.split_once('/') {
                        Some(("vm", id)) => m.contains(id) || ids.contains(id),
                        Some(("disk", id)) => get_json(db, TableId::Disks, id)
                            .is_some_and(|d| disk_is_nodes(&d, node) || disk_left_to(&d, node)),
                        _ => false,
                    }
                }
                (TableId::Credentials, Op::Delete { .. }) => true,
                (TableId::Credentials, Op::Put { .. }) => {
                    let c = creds.get_or_insert_with(|| {
                        node_vms(db, node)
                            .into_iter()
                            .filter_map(|(_, v)| {
                                Some(format!(
                                    "{}/{}",
                                    v.pointer("/meta/project")?.as_str()?,
                                    v.pointer("/spec/config/credential")?.as_str()?
                                ))
                            })
                            .collect()
                    });
                    c.contains(&key)
                }
                _ => false,
            }
        };
        if keep {
            ops.push(op.clone());
        } else if let (TableId::Disks, Op::Put { key, value, .. }) = (t, op)
            && serde_json::from_slice::<Value>(value).is_ok_and(|v| v["node"].is_string())
        {
            // Another node's now: a copy of its record from when it was this
            // node's would go on telling this one what to do with it, such as
            // to remove an old copy from where the disk has since come back
            // (spec/24-storage.md S54).
            ops.push(Op::Delete {
                table: t,
                key: key.clone(),
            });
        }
    }
    // A VM placed here brings the credential it names: written before
    // the VM was, that credential concerned no VM of this node then.
    let sent: HashSet<Vec<u8>> = ops
        .iter()
        .filter(|o| o.table() == TableId::Credentials)
        .map(|o| o.key().to_vec())
        .collect();
    let mut brought = Vec::new();
    for op in &ops {
        if let Op::Put {
            table: TableId::Vms,
            value,
            ..
        } = op
        {
            let Ok(v) = serde_json::from_slice::<Value>(value) else {
                continue;
            };
            let (Some(project), Some(user)) = (
                v.pointer("/meta/project").and_then(Value::as_str),
                v.pointer("/spec/config/credential").and_then(Value::as_str),
            ) else {
                continue;
            };
            let key = format!("{project}/{user}");
            if sent.contains(key.as_bytes())
                || brought.iter().any(|o: &Op| o.key() == key.as_bytes())
            {
                continue;
            }
            if let Some(c) = get_raw(db, TableId::Credentials, &key) {
                brought.push(Op::Put {
                    table: TableId::Credentials,
                    key: key.into_bytes(),
                    value: c,
                });
            }
        }
    }
    // Before the VMs, so the credential is there when the VM arrives.
    brought.extend(ops);
    WriteSet {
        format: ws.format,
        origin: ws.origin,
        ops: brought,
    }
}

fn get_raw(db: &Db, table: TableId, key: &str) -> Option<Vec<u8>> {
    let txn = db.begin_read().ok()?;
    let t = txn.open_table(table.definition()).ok()?;
    t.get(key).ok()?.map(|v| v.value().to_vec())
}

/// Everything `node` is entitled to, as one write set (a `list`).
pub fn snapshot_for(db: &Db, node: &str) -> Result<WriteSet, StoreError> {
    let mut all = WriteSet {
        format: WRITE_SET_FORMAT,
        origin: Origin::System,
        ops: Vec::new(),
    };
    let txn = db.begin_read()?;
    for &t in TableId::ALL.iter().filter(|t| !t.is_local()) {
        let relevant = SHARED.contains(&t)
            || SHARED_DATASTORES.contains(&t)
            || matches!(
                t,
                TableId::Vms
                    | TableId::Disks
                    | TableId::Events
                    | TableId::Credentials
                    | TableId::Checkpoints
            );
        if !relevant {
            continue;
        }
        let table = txn.open_table(t.definition())?;
        for r in table.iter()? {
            let (k, v) = r?;
            all.ops.push(Op::Put {
                table: t,
                key: k.value().as_bytes().to_vec(),
                value: v.value().to_vec(),
            });
        }
    }
    let mut ws = filter_for(db, node, &all);
    // A list replaces what the node had: nothing in it to forget.
    ws.ops.retain(|o| matches!(o, Op::Put { .. }));
    Ok(ws)
}

/// Liveness (§7.2), kept in the leader's memory.
pub struct Liveness {
    seen: Mutex<HashMap<String, Instant>>,
    /// When this leader took over: every node's grace starts then (D7).
    since: Mutex<Instant>,
}

impl Default for Liveness {
    fn default() -> Self {
        Liveness {
            seen: Mutex::new(HashMap::new()),
            since: Mutex::new(Instant::now()),
        }
    }
}

impl Liveness {
    pub fn beat(&self, node: &str) {
        self.seen
            .lock()
            .unwrap()
            .insert(node.to_string(), Instant::now());
    }

    pub fn new_term(&self) {
        *self.since.lock().unwrap() = Instant::now();
    }

    /// How long since `node` was last heard from (or since this leader began).
    pub fn silent_for(&self, node: &str) -> Duration {
        let since = *self.since.lock().unwrap();
        let last = self
            .seen
            .lock()
            .unwrap()
            .get(node)
            .copied()
            .unwrap_or(since)
            .max(since);
        last.elapsed()
    }
}

/// Reject what a node may not write (§8.3, §12.3); run inside the write, so
/// the state it checks is the state the write lands on.
pub fn check_status_write(
    tx: &crate::store::Tx<'_>,
    node: &str,
    ws: &WriteSet,
) -> Result<(), String> {
    let table = |t: TableId| tx.open_table(t.definition()).map_err(|e| e.to_string());
    let get = |t: TableId, key: &str| -> Result<Option<Value>, String> {
        let tb = table(t)?;
        let v = tb.get(key).map_err(|e| e.to_string())?;
        Ok(v.and_then(|v| serde_json::from_slice::<Value>(v.value()).ok()))
    };
    for op in &ws.ops {
        let key = std::str::from_utf8(op.key()).map_err(|_| "non-text key".to_string())?;
        match (op.table(), op) {
            (TableId::Vms, op) => {
                let cur =
                    get(TableId::Vms, key)?.ok_or_else(|| format!("VM {key} does not exist"))?;
                if !placed_on(&cur, node) {
                    // A migration's target writes its steps into the record
                    // (spec/32-live-migration.md decision 13).
                    if let Op::Put { value, .. } = op
                        && migration_of(&cur).is_some_and(|m| m.target == node)
                    {
                        let new: Value =
                            serde_json::from_slice(value).map_err(|e| e.to_string())?;
                        check_migration_target_write(&cur, &new)?;
                        continue;
                    }
                    return Err(format!("VM {key} is not placed on this node"));
                }
                match op {
                    Op::Delete { .. } => {
                        if cur
                            .pointer("/meta/deletion_requested_at")
                            .is_none_or(|v| v.is_null())
                        {
                            return Err(format!("VM {key} has not been asked to be deleted"));
                        }
                    }
                    Op::Put { value, .. } => {
                        let new: Value =
                            serde_json::from_slice(value).map_err(|e| e.to_string())?;
                        check_vm_status_only(&cur, &new)?;
                        crate::controller::migration::source_may_write(
                            migration_of(&cur).as_ref(),
                            migration_of(&new).as_ref(),
                        )?;
                    }
                }
            }
            (TableId::Disks, op) => {
                let cur = get(TableId::Disks, key)?
                    .ok_or_else(|| format!("disk {key} does not exist"))?;
                // Its VM's node releases it, or asks its deletion, whether it
                // works on the disk itself or not: a hyperstor disk's worker
                // may be another server (S22).
                if let Op::Put { value, .. } = op {
                    let new: Value = serde_json::from_slice(value).map_err(|e| e.to_string())?;
                    if vms_node_disk_write(&get, ws, &cur, &new, node)? {
                        continue;
                    }
                }
                // Another node's, which left something here (S54).
                if !disk_is_nodes(&cur, node)
                    && disk_left_to(&cur, node)
                    && let Op::Put { value, .. } = op
                {
                    let new: Value = serde_json::from_slice(value).map_err(|e| e.to_string())?;
                    same_except(&cur, &new, &["left_behind"])?;
                    check_left_behind(&cur, &new, node)?;
                    continue;
                }
                if !disk_is_nodes(&cur, node) {
                    return Err(format!("disk {key} is not bound to this node"));
                }
                if let Op::Put { value, .. } = op {
                    let new: Value = serde_json::from_slice(value).map_err(|e| e.to_string())?;
                    check_disk_status_only(&cur, &new, node)?;
                }
            }
            (TableId::Networks, op) => {
                let cur = get(TableId::Networks, key)?
                    .ok_or_else(|| format!("network {key} does not exist"))?;
                if cur["node"] != node {
                    return Err(format!("network {key} belongs to another node"));
                }
                match op {
                    Op::Delete { .. } => {
                        if cur.get("deletion_requested_at").is_none_or(|v| v.is_null()) {
                            return Err(format!("network {key} has not been asked to be deleted"));
                        }
                    }
                    Op::Put { value, .. } => {
                        let new: Value =
                            serde_json::from_slice(value).map_err(|e| e.to_string())?;
                        same_except(&cur, &new, &["phase", "conditions", "owns_bridge"])?;
                    }
                }
            }
            (TableId::Events, _) => match key.split_once('/') {
                Some(("vm", id)) => {
                    let cur = get(TableId::Vms, id)?;
                    // The event ring of a VM the same write deletes is deleted with it.
                    let deleted_here = ws.ops.iter().any(|o| matches!(o, Op::Delete { table: TableId::Vms, key } if key == id.as_bytes()));
                    if !deleted_here && !cur.is_some_and(|v| placed_on(&v, node)) {
                        return Err(format!("VM {id} is not placed on this node"));
                    }
                }
                Some(("disk", id)) => {
                    let Some(d) = get(TableId::Disks, id)? else {
                        return Err(format!("disk {id} is not bound to this node"));
                    };
                    // The event of a release this write makes (above).
                    let released_here = || -> Result<bool, String> {
                        for o in &ws.ops {
                            if let Op::Put {
                                table: TableId::Disks,
                                key,
                                value,
                            } = o
                                && key == id.as_bytes()
                            {
                                let new: Value =
                                    serde_json::from_slice(value).map_err(|e| e.to_string())?;
                                return vms_node_disk_write(&get, ws, &d, &new, node);
                            }
                        }
                        Ok(false)
                    };
                    if !disk_is_nodes(&d, node) && !disk_left_to(&d, node) && !released_here()? {
                        return Err(format!("disk {id} is not bound to this node"));
                    }
                }
                _ => return Err(format!("events {key}: not a node's to write")),
            },
            // A kernel to extract on this node from the root disk of one of
            // its VMs (spec/23-kernel-boot.md §10.5): created, never changed;
            // the leader records how it went.
            (TableId::Images, op) => {
                let Op::Put { value, .. } = op else {
                    return Err(format!("a node may not delete image {key}"));
                };
                if get(TableId::Images, key)?.is_some() {
                    return Err(format!("image {key}: a node may only create one"));
                }
                let new: Value = serde_json::from_slice(value).map_err(|e| e.to_string())?;
                let disk = new.pointer("/source/disk_id").and_then(|d| d.as_str());
                let vm = new["owner"].as_str();
                let unset = |f: &str| {
                    new.get(f)
                        .is_none_or(|v| v.is_null() || v.as_array().is_some_and(|a| a.is_empty()))
                };
                if new["id"] != key
                    || new["kind"] != "kernel"
                    || new.pointer("/status/state").and_then(|s| s.as_str()) != Some("extracting")
                    || new.pointer("/source/kind").and_then(|s| s.as_str()) != Some("extracted")
                    || new["extract_node"] != node
                    || !["for_image", "deletion_requested_at", "pinned", "release"]
                        .iter()
                        .all(|f| unset(f))
                {
                    return Err(format!(
                        "image {key}: a node creates only a kernel it extracts from a disk"
                    ));
                }
                if !disk
                    .map(|d| get(TableId::Disks, d))
                    .transpose()?
                    .flatten()
                    .is_some_and(|d| disk_is_nodes(&d, node))
                {
                    return Err(format!("image {key}: its disk is not bound to this node"));
                }
                if !vm
                    .map(|v| get(TableId::Vms, v))
                    .transpose()?
                    .flatten()
                    .is_some_and(|v| placed_on(&v, node))
                {
                    return Err(format!("image {key}: its VM is not placed on this node"));
                }
            }
            (TableId::ImageCaches, _) => {
                let whose = key.rsplit_once('/').map(|(_, n)| n).unwrap_or_default();
                // A shared datastore's copy: any node that reaches it may say
                // (spec/24-storage.md S9).
                if let Some(ds) = whose.strip_prefix(crate::controller::store_copies::DS_PREFIX) {
                    let reaches = get(TableId::DatastoreNodes, &format!("{ds}/{node}"))?
                        .is_some_and(|r| r["reachable"] == true);
                    if !reaches {
                        return Err(format!("{key}: a datastore this node doesn't reach"));
                    }
                } else if whose != node {
                    return Err(format!("{key}: another node's image cache"));
                }
            }
            (TableId::DatastoreNodes, _) => {
                if !key.rsplit_once('/').is_some_and(|(_, n)| n == node) {
                    return Err(format!("{key}: another node's datastore row"));
                }
            }
            (TableId::Nodes, op) => {
                if key != node {
                    return Err("a node writes only its own record".into());
                }
                if let Op::Put { value, .. } = op {
                    let cur = get(TableId::Nodes, key)?.ok_or("no such node")?;
                    let new: Value = serde_json::from_slice(value).map_err(|e| e.to_string())?;
                    same_except(&cur, &new, &["status", "meta"])?;
                    // The address is the servers' to set (D34): others dial
                    // it on users' behalf.
                    for f in ["phase", "departed_ids", "raft_id", "advertise"] {
                        if cur["status"][f] != new["status"][f] {
                            return Err(format!("a node may not change its own status.{f}"));
                        }
                    }
                    // The leader's to clear (§5.9), never the node's to set: a
                    // node could undrain itself. A node of an older version
                    // leaves it out, which is no change: the leader decides
                    // from its own record (`confirm_import`).
                    if awaiting(&new) && !awaiting(&cur) {
                        return Err(
                            "a node may not change its own status.awaiting_confirmation".into()
                        );
                    }
                }
            }
            // A checkpoint's node writes its progress, and removes it once
            // asked (spec/33-agent-sandboxes.md §5.1).
            (TableId::Checkpoints, op) => {
                let cur = get(TableId::Checkpoints, key)?
                    .ok_or_else(|| format!("checkpoint {key} does not exist"))?;
                if cur["node"] != node {
                    return Err(format!("checkpoint {key} is another node's"));
                }
                match op {
                    Op::Delete { .. } => {
                        if cur["deletion_requested_at"].is_null() {
                            return Err(format!(
                                "checkpoint {key} has not been asked to be deleted"
                            ));
                        }
                    }
                    Op::Put { value, .. } => {
                        use crate::sandbox::checkpoint::Checkpoint;
                        let parse = |v: &[u8]| {
                            serde_json::from_slice::<Checkpoint>(v).map_err(|e| e.to_string())
                        };
                        let cur = parse(&serde_json::to_vec(&cur).map_err(|e| e.to_string())?)?;
                        if !parse(value)?.same_request(&cur) {
                            return Err(format!(
                                "a node may change only checkpoint {key}'s progress"
                            ));
                        }
                    }
                }
            }
            (t, _) => return Err(format!("a node may not write {}", t.name())),
        }
    }
    Ok(())
}

/// A node record's `status.awaiting_confirmation` (§5.9 step 6).
fn awaiting(rec: &Value) -> bool {
    rec["status"]["awaiting_confirmation"] == true
}

/// §5.9 step 6: an imported node confirms with its first report, a write of
/// its own record, which it can make only once it has switched to the
/// cluster (its certificate is from the commit, and its cache must hold the
/// record). `cur` is the leader's record before the write: while it is
/// `Draining` only because of the import, the report is written `Active`
/// and schedulable. A drain by a person cleared the mark, so it stands. The
/// mark is replicated with the record, so whichever leader takes the report
/// confirms it, and in the same write as the report.
///
/// Only the first report confirms: the record must show none yet (feature
/// level 0, as the commit wrote it). Every phase change clears the mark
/// too, but a mark left behind on a node that has reported, by a path that
/// missed it or a server of another version, then can't undo a drain.
pub(crate) fn confirm_import(cur: &Value, report: &[u8]) -> Option<Vec<u8>> {
    let unreported = cur
        .pointer("/status/features/feature_level")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        == 0;
    if !(awaiting(cur) && cur["status"]["phase"] == "Draining" && unreported) {
        return None;
    }
    let mut new: Value = serde_json::from_slice(report).ok()?;
    new["status"]["phase"] = "Active".into();
    new["status"]
        .as_object_mut()?
        .remove("awaiting_confirmation");
    new["spec"]["unschedulable"] = false.into();
    let generation = new["meta"]["generation"].as_u64().unwrap_or(0);
    new["meta"]["generation"] = (generation + 1).into();
    serde_json::to_vec(&new).ok()
}

/// `new` equals `cur` but for the listed top-level fields.
fn same_except(cur: &Value, new: &Value, except: &[&str]) -> Result<(), String> {
    let (Some(c), Some(n)) = (cur.as_object(), new.as_object()) else {
        return Err("not a record".into());
    };
    let keys: HashSet<&String> = c.keys().chain(n.keys()).collect();
    for k in keys {
        if except.contains(&k.as_str()) {
            continue;
        }
        if c.get(k).unwrap_or(&Value::Null) != n.get(k).unwrap_or(&Value::Null) {
            return Err(format!("field {k} is not the node's to change"));
        }
    }
    Ok(())
}

fn migration_of(rec: &Value) -> Option<crate::models::Migration> {
    serde_json::from_value(rec.pointer("/status/migration")?.clone()).ok()
}

/// A migration's target writes the VM's `status.migration`, and nothing
/// else of it, as the target's steps allow
/// ([`crate::controller::migration::target_may_write`]).
fn check_migration_target_write(cur: &Value, new: &Value) -> Result<(), String> {
    let rv = |v: &Value| {
        v.pointer("/meta/resource_version")
            .and_then(|x| x.as_u64())
            .unwrap_or(0)
    };
    if rv(new) != rv(cur) + 1 {
        return Err(format!(
            "conflict: the VM changed (resource_version {} is not {}+1)",
            rv(new),
            rv(cur)
        ));
    }
    let (mut c, mut n) = (cur.clone(), new.clone());
    for v in [&mut c, &mut n] {
        v["meta"]["resource_version"] = Value::Null;
        v["status"]["migration"] = Value::Null;
    }
    if c != n {
        return Err("a migration's target writes only the migration".into());
    }
    match (migration_of(cur), migration_of(new)) {
        (Some(c), Some(n)) => crate::controller::migration::target_may_write(&c, &n),
        _ => Err("only the leader starts or ends a migration".into()),
    }
}

/// A node writes a VM's `status` (and, per D12, `spec.power = stopped` when
/// the generation it saw is current): never anything else.
fn check_vm_status_only(cur: &Value, new: &Value) -> Result<(), String> {
    let rv = |v: &Value| {
        v.pointer("/meta/resource_version")
            .and_then(|x| x.as_u64())
            .unwrap_or(0)
    };
    if rv(new) != rv(cur) + 1 {
        return Err(format!(
            "conflict: the VM changed (resource_version {} is not {}+1)",
            rv(new),
            rv(cur)
        ));
    }
    if cur["status"]["placement"] != new["status"]["placement"] {
        return Err("a node may not move a VM".into());
    }
    let power_stop = cur.pointer("/spec/power") != new.pointer("/spec/power")
        && new.pointer("/spec/power").and_then(|p| p.as_str()) == Some("stopped");
    let generation = |v: &Value| {
        v.pointer("/meta/generation")
            .and_then(|x| x.as_u64())
            .unwrap_or(0)
    };
    if power_stop {
        if generation(new) != generation(cur) + 1 {
            return Err("spec.power changes with a generation bump".into());
        }
        let (mut c, mut n) = (cur.clone(), new.clone());
        for v in [&mut c, &mut n] {
            v["spec"]["power"] = Value::Null;
            v["meta"]["generation"] = Value::Null;
            v["meta"]["resource_version"] = Value::Null;
            v["status"] = Value::Null;
        }
        return if c == n {
            Ok(())
        } else {
            Err("only spec.power may change besides status".into())
        };
    }
    if cur["spec"] != new["spec"] {
        return Err("a node may not change a VM's spec".into());
    }
    let (mut c, mut n) = (cur["meta"].clone(), new["meta"].clone());
    // Finalizers are removed as their cleanup finishes.
    let (cf, nf) = (
        c["finalizers"].as_array().cloned().unwrap_or_default(),
        n["finalizers"].as_array().cloned().unwrap_or_default(),
    );
    if !nf.iter().all(|f| cf.contains(f)) {
        return Err("a node may only remove finalizers".into());
    }
    for m in [&mut c, &mut n] {
        m["finalizers"] = Value::Null;
        m["resource_version"] = Value::Null;
    }
    if c != n {
        return Err("a node may not change a VM's meta".into());
    }
    Ok(())
}

/// What a mover may write: the move done exactly as asked (the datastore
/// and node it names, itself the worker of a shared one, linked made full
/// only when flattening), or ended with the disk where it was.
///
/// A cancel (spec/34-operations.md D26) is the leader's write of
/// `moving.cancel_asked`, which a node can't make: while it moves, a mover
/// keeps `moving` exactly as it is (so it can't ask, or drop, a cancel).
/// Its ending after a cancel is the ending of a failed move, `moving` and
/// the operation cleared with the disk where it was, which is allowed
/// whether a cancel was asked or not: the leader needn't tell the two
/// apart, since both leave the disk as it was, and the operation tells them
/// by the cancel it records. Past the point of no return, the move done is
/// allowed as ever.
///
/// While it copies, a mover records its progress (spec/34-operations.md
/// D27): `moving.bytes`, only forwards, and only on a move with an
/// operation (D30); nothing else of `moving` changes, so a progress write
/// made before the leader's cancel, which would drop it, is refused.
fn check_move_write(cur: &Value, new: &Value, node: &str) -> Result<(), String> {
    let m = &cur["moving"];
    if !new["moving"].is_null() && new["moving"] != *m {
        return check_move_progress(m, &new["moving"]);
    }
    // The operation that follows the move (spec/34-operations.md D24) is
    // the disk's until the move ends; the mover clears it with `moving`.
    if new["operation"] != cur["operation"]
        && !(new["operation"].is_null()
            && new["moving"].is_null()
            && cur["operation"] == m["operation"])
    {
        return Err("a node may only clear a move's operation as the move ends".into());
    }
    // A move onto hyperstor is the leader's to end, since the volume it
    // made goes first, unless it is done (spec/24-storage.md §8.6).
    let onto_volume = !m["volume_made"].is_null();
    let datastore = datastore_of;
    if datastore(new) == datastore(cur) {
        if onto_volume && new["moving"].is_null() {
            return Err("the leader ends a move onto hyperstor that didn't happen".into());
        }
        if new["node"] != cur["node"]
            || new["worker"] != cur["worker"]
            || new["origin"] != cur["origin"]
            || new["format"] != cur["format"]
        {
            return Err("a move that didn't happen changes nothing".into());
        }
        return Ok(());
    }
    if !new["moving"].is_null() || datastore(new) != datastore(m) || new["node"] != m["node"] {
        return Err("not the move that was asked for".into());
    }
    // Done only if nothing stopped it: a cancel, or the disk's deletion,
    // recorded first wins.
    if onto_volume
        && (m["volume_made"] != true
            || !m["stopped"].is_null()
            || m["cancel_asked"] == true
            || !cur["deletion_requested_at"].is_null())
    {
        return Err("a move onto hyperstor ends done only while it goes on".into());
    }
    let worker = if m["node"].is_null() && !onto_volume {
        Value::from(node)
    } else {
        Value::Null
    };
    if new["worker"] != worker {
        return Err("a moved disk's worker is its mover, on a shared datastore".into());
    }
    // What it leaves, exactly where the disk was, when the move was to
    // record it (spec/24-storage.md S54).
    let mut left = cur["left_behind"].as_array().cloned().unwrap_or_default();
    if m["records_source"] == true {
        let mut l = serde_json::json!({
            "datastore": datastore(cur),
            "by": node,
            "format": cur["format"],
        });
        if !cur["node"].is_null() {
            l["node"] = cur["node"].clone();
        }
        left.push(l);
    }
    if new["left_behind"].as_array().cloned().unwrap_or_default() != left {
        return Err("a moved disk names what it left where it was, and nothing else".into());
    }
    if new["origin"] != cur["origin"] {
        let mut full = cur["origin"].clone();
        full["mode"] = "full".into();
        if m["flatten"] != true || new["origin"] != full {
            return Err("only a flattened move makes a disk full".into());
        }
    }
    // A move onto block volumes makes it raw, and nothing else changes the
    // format (spec/24-storage.md §11.1).
    if new["format"] != cur["format"] && (m["raw"] != true || new["format"] != "raw") {
        return Err("only a move onto block volumes makes a disk raw".into());
    }
    Ok(())
}

/// Disk record `v`'s datastore: one on `local` leaves it out
/// (images::Disk).
fn datastore_of(v: &Value) -> String {
    v["datastore"].as_str().unwrap_or("local").to_string()
}

/// Whether `new` is the mover's record of its progress on move `cur`
/// (spec/34-operations.md D27): only `bytes` changed, forwards, on a move
/// with an operation. On a move onto hyperstor whose volume is made, also
/// whether it reads the copy back, and, once, that it has stopped
/// (spec/24-storage.md §8.6).
fn check_move_progress(cur: &Value, new: &Value) -> Result<(), String> {
    let onto_volume = cur["volume_made"] == true && cur["stopped"].is_null();
    let without = |v: &Value| {
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut() {
            o.remove("bytes");
            if onto_volume {
                o.remove("checking");
                o.remove("stopped");
            }
        }
        v
    };
    if without(cur) != without(new) {
        return Err("a node may only end a move, or record its progress".into());
    }
    let bytes = |v: &Value| match &v["bytes"] {
        Value::Null => Some(0),
        b => b.as_u64(),
    };
    match (bytes(cur), bytes(new)) {
        _ if cur["operation"].is_null() => {
            Err("only a move with an operation records its progress".into())
        }
        (Some(c), Some(n)) if n > c => Ok(()),
        // Something else of it changed, which the above lets a mover do.
        (Some(c), Some(n)) if n == c && onto_volume => Ok(()),
        _ => Err("a move's progress only goes forwards".into()),
    }
}

/// Whether `new` is a write to disk `cur` that `node` may make as the node
/// of the VM that holds it, even without working on it (spec/24-storage.md
/// S22, D11): a hyperstor disk's worker is a server, maybe another one,
/// and only the VM's node sees its instance end and its record go. That is
/// the claim released while the VM is placed there; or, in the write that
/// deletes the VM, the claim released, a kept disk's owner cleared, and
/// the VM's own disk's deletion asked of its worker.
fn vms_node_disk_write(
    get: &impl Fn(TableId, &str) -> Result<Option<Value>, String>,
    ws: &WriteSet,
    cur: &Value,
    new: &Value,
    node: &str,
) -> Result<bool, String> {
    let Some(vm) = cur["attached_to"].as_str().or(cur["owner"].as_str()) else {
        return Ok(false);
    };
    let Some(vm_rec) = get(TableId::Vms, vm)?.filter(|v| placed_on(v, node)) else {
        return Ok(false);
    };
    if !new["attached_to"].is_null() {
        return Ok(false);
    }
    if same_except(cur, new, &["attached_to"]).is_ok() {
        return Ok(cur["attached_to"] == vm);
    }
    let deleted_here = ws
        .ops
        .iter()
        .any(|o| matches!(o, Op::Delete { table: TableId::Vms, key } if key == vm.as_bytes()));
    if !deleted_here
        || same_except(
            cur,
            new,
            &["attached_to", "owner", "deletion_requested_at", "purge"],
        )
        .is_err()
    {
        return Ok(false);
    }
    let owned = cur["owner"] == vm;
    let asked = new["deletion_requested_at"] != cur["deletion_requested_at"];
    let owner_ok = new["owner"] == cur["owner"] || (owned && new["owner"].is_null() && !asked);
    let asked_ok = !asked
        || (owned
            && cur["deletion_requested_at"].is_null()
            && new["deletion_requested_at"].is_u64()
            && new["owner"] == cur["owner"]);
    // Purged too, when the VM's deletion asked for it (spec/24-storage.md
    // S46), and only with its deletion.
    let purge_asked = vm_rec["meta"]["finalizers"].as_array().is_some_and(|f| {
        f.iter()
            .any(|x| x == crate::controller::vm::FINALIZER_PURGE_OWNED_DISKS)
    });
    let purge_ok = new["purge"] == cur["purge"] || (asked && purge_asked && new["purge"] == true);
    Ok(owner_ok && asked_ok && purge_ok)
}

/// What `node` may change of a disk's `left_behind` (spec/24-storage.md
/// S54), but for the mover's addition as its move is done
/// ([`check_move_write`]): of what it removes itself, take off what is gone,
/// or say why it isn't.
fn check_left_behind(cur: &Value, new: &Value, node: &str) -> Result<(), String> {
    let list = |v: &Value| v["left_behind"].as_array().cloned().unwrap_or_default();
    let without_why = |l: &Value| {
        let mut l = l.clone();
        if let Some(o) = l.as_object_mut() {
            o.remove("failed");
        }
        l
    };
    let mut new = list(new).into_iter().peekable();
    for c in list(cur) {
        let same = new
            .peek()
            .is_some_and(|n| *n == c || (c["by"] == node && without_why(n) == without_why(&c)));
        if same {
            new.next();
        } else if c["by"] != node {
            return Err("a node may only remove what was left to it".into());
        }
    }
    match new.next() {
        Some(_) => Err("a node may not add to what a disk left behind".into()),
        None => Ok(()),
    }
}

/// `new` without what its mover `node` may add as it ends a move that didn't
/// happen (`ended`): the copy it made and couldn't remove, last in the list,
/// exactly where the disk was to go (spec/24-storage.md §8.6, S59).
fn without_failed_moves_copy(cur: &Value, new: &Value, node: &str, ended: bool) -> Value {
    let m = &cur["moving"];
    let mut v = new.clone();
    let Some(list) = v["left_behind"].as_array_mut().filter(|_| ended) else {
        return v;
    };
    if list.last().is_some_and(|l| {
        datastore_of(l) == datastore_of(m)
            && l["node"] == m["node"]
            && l["by"] == node
            && l["purge"] == true
    }) {
        list.pop();
    }
    v
}

pub(crate) fn check_disk_status_only(cur: &Value, new: &Value, node: &str) -> Result<(), String> {
    let mut allowed = vec![
        "size_bytes",
        "phase",
        "conditions",
        "pending_growpart",
        "applied_extend_root_seq",
        "attached_to",
        "create",
        "resize",
        "extend_root",
        "left_behind",
    ];
    // A move's mover records it, or ends it (spec/24-storage.md §8.3).
    let m = &cur["moving"];
    let mover = !m.is_null() && m["mover"] == node;
    if mover {
        allowed.extend([
            "moving",
            "datastore",
            "node",
            "worker",
            "origin",
            "format",
            "operation",
        ]);
    }
    same_except(cur, new, &allowed)?;
    if mover {
        check_move_write(cur, new, node)?;
    }
    // A move done was checked with the move: it adds what it left.
    let ended = mover && new["moving"].is_null();
    let moved = ended && datastore_of(new) != datastore_of(cur);
    if !moved {
        check_left_behind(cur, &without_failed_moves_copy(cur, new, node, ended), node)?;
    }
    // Requests are the API's to make, the node's to complete.
    for f in ["create", "resize", "extend_root"] {
        if !new[f].is_null() && cur[f] != new[f] {
            return Err(format!("a node may only clear {f}"));
        }
    }
    if !new["attached_to"].is_null() && cur["attached_to"] != new["attached_to"] {
        return Err("a node may only release a disk".into());
    }
    Ok(())
}

impl Cluster {
    /// Apply a node's write set after checking it (§8.3). Returns the log index.
    pub fn apply_status_write(&self, node: &str, ws: WriteSet) -> Result<(), String> {
        let r = self
            .db
            .write(Origin::Controller, |tx| apply_checked(tx, node, &ws))
            .map_err(|e| match e {
                StatusWriteError::Refused(m) => m,
                StatusWriteError::Store(e) => e,
            })?;
        if r {
            tracing::info!(node, "the node confirmed its import: it is Active");
        }
        Ok(())
    }
}

/// Check a node's write set and apply it, in the caller's write. True when
/// it confirmed the node's import (§5.9 step 6).
fn apply_checked(
    tx: &crate::store::Tx<'_>,
    node: &str,
    ws: &WriteSet,
) -> Result<bool, StatusWriteError> {
    check_status_write(tx, node, ws).map_err(StatusWriteError::Refused)?;
    // Decided on the record before the write: every report of the node's
    // own record in this write set carries the confirmation.
    let before: Option<Value> = tx
        .open_table(TableId::Nodes.definition())?
        .get(node)?
        .and_then(|v| serde_json::from_slice(v.value()).ok());
    let mut confirmed = false;
    for op in &ws.ops {
        let key = std::str::from_utf8(op.key()).unwrap_or("");
        let mut t = tx.open_table(op.table().definition())?;
        match op {
            Op::Put { table, value, .. } => {
                let active = (*table == TableId::Nodes && key == node)
                    .then(|| before.as_ref().and_then(|b| confirm_import(b, value)))
                    .flatten();
                confirmed |= active.is_some();
                t.insert(key, active.as_deref().unwrap_or(value))?;
            }
            Op::Delete { .. } => {
                t.remove(key)?;
            }
        }
    }
    Ok(confirmed)
}

enum StatusWriteError {
    Refused(String),
    Store(String),
}

macro_rules! swe {
    ($($t:ty),*) => {$(impl From<$t> for StatusWriteError { fn from(e: $t) -> Self { StatusWriteError::Store(e.to_string()) } })*};
}
swe!(StoreError, redb::TableError, redb::StorageError);

#[cfg(test)]
mod tests {
    use super::*;

    fn put(table: TableId, key: &str, v: &Value) -> Op {
        Op::Put {
            table,
            key: key.as_bytes().to_vec(),
            value: v.to_string().into_bytes(),
        }
    }

    /// The mover records exactly the move it was asked for (spec/24-storage.md
    /// §8.3): onto block volumes that makes the disk raw and full.
    #[test]
    fn a_mover_records_only_its_move() {
        let cur = serde_json::json!({
            "name": "d", "format": "qcow2", "datastore": "local", "node": "n1",
            "origin": {"kind": "image", "image_id": "i", "mode": "linked"},
            "moving": {"datastore": "thin", "node": "n1", "mover": "n1", "flatten": true, "raw": true},
        });
        let mut done = cur.clone();
        done["datastore"] = "thin".into();
        done["moving"] = Value::Null;
        done["origin"]["mode"] = "full".into();
        done["format"] = "raw".into();
        assert_eq!(check_disk_status_only(&cur, &done, "n1"), Ok(()));
        // Not raw: no format change.
        let mut not_raw = cur.clone();
        not_raw["moving"]["raw"] = false.into();
        assert!(check_disk_status_only(&not_raw, &done, "n1").is_err());
        // Another node, or another datastore.
        assert!(check_disk_status_only(&cur, &done, "n2").is_err());
        let mut elsewhere = done.clone();
        elsewhere["datastore"] = "other".into();
        assert!(check_disk_status_only(&cur, &elsewhere, "n1").is_err());
        // A move that didn't happen keeps the format.
        let mut ended = cur.clone();
        ended["moving"] = Value::Null;
        ended["format"] = "raw".into();
        assert!(check_disk_status_only(&cur, &ended, "n1").is_err());
        // Back to `local`, which a disk record leaves out: the move asked.
        let shared = serde_json::json!({
            "name": "d", "format": "qcow2", "datastore": "nfs", "worker": "n1",
            "origin": {"kind": "blank"},
            "moving": {"datastore": "local", "node": "n1", "mover": "n1"},
        });
        let mut home = shared.clone();
        home.as_object_mut().unwrap().remove("datastore");
        home.as_object_mut().unwrap().remove("worker");
        home["node"] = "n1".into();
        home["moving"] = Value::Null;
        assert_eq!(check_disk_status_only(&shared, &home, "n1"), Ok(()));
    }

    /// What a move leaves is named by its mover as the move is done, exactly
    /// where the disk was, and taken off by the node it was left to, which
    /// may change nothing else of a disk that isn't its own (S54).
    #[test]
    fn what_a_move_leaves_is_named_and_cleared_by_its_nodes() {
        let left = serde_json::json!({
            "datastore": "local", "node": "n1", "by": "n1", "format": "qcow2",
        });
        let cur = serde_json::json!({
            "name": "d", "format": "qcow2", "node": "n1", "origin": {"kind": "blank"},
            "moving": {"datastore": "nfs", "mover": "n1", "records_source": true},
        });
        let mut done = cur.clone();
        done["datastore"] = "nfs".into();
        done["node"] = Value::Null;
        done["worker"] = "n1".into();
        done["moving"] = Value::Null;
        // Not without it, nor naming another place.
        assert!(check_disk_status_only(&cur, &done, "n1").is_err());
        let with = |v: &Value, l: Vec<Value>| {
            let mut v = v.clone();
            v["left_behind"] = l.into();
            v
        };
        let mut other = left.clone();
        other["datastore"] = "ssd".into();
        assert!(check_disk_status_only(&cur, &with(&done, vec![other.clone()]), "n1").is_err());
        let done = with(&done, vec![left.clone()]);
        assert_eq!(check_disk_status_only(&cur, &done, "n1"), Ok(()));
        // A move that wasn't to record it doesn't.
        let mut unasked = cur.clone();
        unasked["moving"]["records_source"] = false.into();
        assert!(check_disk_status_only(&unasked, &done, "n1").is_err());
        // Nor does one that didn't happen.
        let mut ended = with(&cur, vec![left.clone()]);
        ended["moving"] = Value::Null;
        assert!(check_disk_status_only(&cur, &ended, "n1").is_err());

        // Later the disk is another node's: this one may still say why it
        // couldn't remove it, and take it off, but no more.
        let mut away = done.clone();
        away["datastore"] = "ssd".into();
        away["node"] = "n2".into();
        away["worker"] = Value::Null;
        assert!(!disk_is_nodes(&away, "n1") && disk_left_to(&away, "n1"));
        assert!(!disk_left_to(&away, "n2"));
        let mut why = left.clone();
        why["failed"] = "no".into();
        let (why, none) = (with(&away, vec![why]), with(&away, vec![]));
        assert_eq!(check_left_behind(&away, &why, "n1"), Ok(()));
        assert_eq!(check_left_behind(&away, &none, "n1"), Ok(()));
        assert_eq!(check_left_behind(&why, &none, "n1"), Ok(()));
        for new in [&why, &none, &with(&away, vec![left.clone(), other.clone()])] {
            assert!(check_left_behind(&away, new, "n2").is_err());
        }
        assert!(check_left_behind(&away, &with(&away, vec![left.clone(), other]), "n1").is_err());
        assert!(check_left_behind(&none, &away, "n1").is_err());
    }

    /// What the mover of a move onto hyperstor may write (§8.6): how far it
    /// is and that it stopped, once the volume is made; the move done, unless
    /// a cancel, its own stop or the disk's deletion came first; and never
    /// that the move has ended otherwise, or what is the leader's to say.
    #[test]
    fn a_move_onto_hyperstor_is_done_by_its_mover_and_ended_by_the_leader() {
        let cur = serde_json::json!({
            "node": "n1", "worker": null, "format": "qcow2", "size_bytes": 10,
            "origin": {"type": "image", "image_id": "i", "mode": "linked"}, "operation": "op1",
            "moving": {"datastore": "hs", "mover": "n1", "flatten": true, "raw": true,
                       "operation": "op1", "records_source": true, "volume_made": true},
        });
        let set = |v: &Value, at: &str, to: Value| {
            let mut v = v.clone();
            match at.split_once('/') {
                Some((a, b)) => v[a][b] = to,
                None => v[at] = to,
            }
            v
        };
        let ok = |c: &Value, n: &Value| check_disk_status_only(c, n, "n1").is_ok();
        let t = Value::from(true);
        let stopped = set(&cur, "moving/stopped", serde_json::json!({}));
        for new in [
            set(&cur, "moving/bytes", 5.into()),
            set(&cur, "moving/checking", t.clone()),
            set(
                &set(&cur, "moving/bytes", 9.into()),
                "moving/checking",
                t.clone(),
            ),
            stopped.clone(),
            set(&cur, "moving/stopped", serde_json::json!({"failed": "why"})),
        ] {
            assert!(ok(&cur, &new), "{new}");
            let early = set(&cur, "moving/volume_made", false.into());
            let new = set(&new, "moving/volume_made", false.into());
            let only_bytes =
                new["moving"]["checking"].is_null() && new["moving"]["stopped"].is_null();
            assert_eq!(
                ok(&early, &new),
                only_bytes,
                "before the volume is made: {new}"
            );
        }
        let early = set(&cur, "moving/volume_made", false.into());
        assert!(!ok(&early, &cur), "the leader's to say");
        assert!(!ok(&stopped, &cur), "a stop isn't taken back");
        assert!(!ok(&stopped, &set(&stopped, "moving/checking", t.clone())));
        assert!(!ok(&cur, &set(&cur, "moving/cancel_asked", t.clone())));

        let mut ended = cur.clone();
        ended["moving"] = Value::Null;
        ended["operation"] = Value::Null;
        assert!(!ok(&cur, &ended), "its volume would be left");
        let mut done = ended.clone();
        done["datastore"] = "hs".into();
        done["node"] = Value::Null;
        done["format"] = "raw".into();
        done["size_bytes"] = 4096.into();
        done["origin"]["mode"] = "full".into();
        done["left_behind"] = serde_json::json!([
            {"datastore": "local", "node": "n1", "by": "n1", "format": "qcow2"}
        ]);
        assert_eq!(check_disk_status_only(&cur, &done, "n1"), Ok(()));
        assert!(!ok(&cur, &set(&done, "worker", "n1".into())), "a server's");
        assert!(!ok(&cur, &set(&done, "left_behind", serde_json::json!([]))));
        assert!(check_disk_status_only(&cur, &done, "n2").is_err());
        assert!(!ok(&early, &done));
        assert!(!ok(&stopped, &done));
        assert!(!ok(&set(&cur, "moving/cancel_asked", t), &done));
        let deleting = set(&cur, "deletion_requested_at", 1.into());
        assert!(!ok(
            &deleting,
            &set(&done, "deletion_requested_at", 1.into())
        ));
    }

    /// A node hears of a disk that left something to it, and is told to
    /// forget one that is another node's now (S54).
    #[test]
    fn a_node_forgets_a_disk_that_left_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("t.db")).unwrap();
        let mut d = serde_json::json!({
            "name": "d", "datastore": "ssd", "node": "n2",
            "left_behind": [{"datastore": "nfs", "by": "n1", "format": "raw"}],
        });
        let seen = |d: &Value, node: &str| {
            let ws = WriteSet {
                format: WRITE_SET_FORMAT,
                origin: Origin::System,
                ops: vec![put(TableId::Disks, "d1", d)],
            };
            filter_for(&db, node, &ws).ops
        };
        assert!(matches!(seen(&d, "n1")[..], [Op::Put { .. }]));
        assert!(matches!(seen(&d, "n2")[..], [Op::Put { .. }]));
        assert!(matches!(seen(&d, "n3")[..], [Op::Delete { .. }]));
        d["left_behind"] = Value::Null;
        assert!(matches!(seen(&d, "n1")[..], [Op::Delete { .. }]));
        assert!(matches!(seen(&d, "n2")[..], [Op::Put { .. }]));
        // Bound to none: nobody's to forget.
        d["node"] = Value::Null;
        assert!(seen(&d, "n1").is_empty());
    }

    /// A move that an operation follows (spec/34-operations.md D24, D30):
    /// the mover keeps `moving.operation` and the disk's `operation` while
    /// it writes the disk, and clears the disk's only as the move ends.
    #[test]
    fn a_mover_keeps_a_moves_operation_and_clears_it_at_the_end() {
        let cur = serde_json::json!({
            "name": "d", "format": "qcow2", "datastore": "local", "node": "n1",
            "origin": {"kind": "blank"}, "operation": "op1",
            "moving": {"datastore": "nfs", "mover": "n1", "operation": "op1"},
        });
        // A condition while it waits, the operation kept.
        let mut pending = cur.clone();
        pending["conditions"] = serde_json::json!([{"kind": "Ready", "reason": "MovePending"}]);
        assert_eq!(check_disk_status_only(&cur, &pending, "n1"), Ok(()));
        // Done, or failed: both go together.
        let mut done = cur.clone();
        done["datastore"] = "nfs".into();
        done["node"] = Value::Null;
        done["worker"] = "n1".into();
        done["moving"] = Value::Null;
        done["operation"] = Value::Null;
        assert_eq!(check_disk_status_only(&cur, &done, "n1"), Ok(()));
        let mut failed = cur.clone();
        failed["moving"] = Value::Null;
        failed["operation"] = Value::Null;
        assert_eq!(check_disk_status_only(&cur, &failed, "n1"), Ok(()));
        // A mover of the release before drops them while it waits: refused
        // (why such a move has no operation).
        let mut dropped = pending.clone();
        dropped["operation"] = Value::Null;
        dropped["moving"]["operation"] = Value::Null;
        assert!(check_disk_status_only(&cur, &dropped, "n1").is_err());
        let mut kept_moving = pending.clone();
        kept_moving["operation"] = Value::Null;
        assert!(check_disk_status_only(&cur, &kept_moving, "n1").is_err());
        // Nor may a node name another operation, or one that isn't a mover.
        let mut other = cur.clone();
        other["operation"] = "op2".into();
        assert!(check_disk_status_only(&cur, &other, "n1").is_err());
        assert!(check_disk_status_only(&cur, &failed, "n2").is_err());
    }

    /// A move's cancel (spec/34-operations.md D26): the mover ends it with
    /// the disk where it was, or finishes it past the point of no return;
    /// no node asks a cancel, drops one, ends another's move, or ends a
    /// cancelled move elsewhere.
    #[test]
    fn a_cancelled_moves_ending_is_the_movers_and_its_ask_the_leaders() {
        let asked = serde_json::json!({
            "name": "d", "format": "qcow2", "datastore": "local", "node": "n1",
            "origin": {"kind": "blank"}, "operation": "op1",
            "moving": {"datastore": "nfs", "mover": "n1", "operation": "op1", "cancel_asked": true},
        });
        // Waiting, the cancel kept.
        let mut pending = asked.clone();
        pending["conditions"] = serde_json::json!([{"kind": "Ready", "reason": "MovePending"}]);
        assert_eq!(check_disk_status_only(&asked, &pending, "n1"), Ok(()));
        // The cancel's ending: the disk where it was, nothing else changed.
        let mut ended = pending.clone();
        ended["moving"] = Value::Null;
        ended["operation"] = Value::Null;
        ended["conditions"] = serde_json::json!([]);
        assert_eq!(check_disk_status_only(&asked, &ended, "n1"), Ok(()));
        // Past the point of no return: the move done.
        let mut done = asked.clone();
        done["datastore"] = "nfs".into();
        done["node"] = Value::Null;
        done["worker"] = "n1".into();
        done["moving"] = Value::Null;
        done["operation"] = Value::Null;
        assert_eq!(check_disk_status_only(&asked, &done, "n1"), Ok(()));

        // Forged: a mover that asks a cancel itself, or drops one asked.
        let mut not_asked = asked.clone();
        not_asked["moving"]
            .as_object_mut()
            .unwrap()
            .remove("cancel_asked");
        assert!(check_disk_status_only(&not_asked, &asked, "n1").is_err());
        assert!(check_disk_status_only(&asked, &not_asked, "n1").is_err());
        // Another node's ending.
        assert!(check_disk_status_only(&asked, &ended, "n2").is_err());
        // An ending that moves the disk elsewhere, or rebinds it.
        let mut elsewhere = ended.clone();
        elsewhere["datastore"] = "other".into();
        assert!(check_disk_status_only(&asked, &elsewhere, "n1").is_err());
        let mut rebound = ended.clone();
        rebound["node"] = "n2".into();
        assert!(check_disk_status_only(&asked, &rebound, "n1").is_err());
    }

    /// A move's progress (spec/34-operations.md D27): its mover records
    /// `moving.bytes`, only forwards, on a move with an operation, and
    /// nothing else of `moving`; a write made before the leader's cancel,
    /// which would drop it, is refused, and one made after it keeps it.
    #[test]
    fn a_movers_progress_goes_forwards_and_keeps_the_leaders_cancel() {
        let cur = serde_json::json!({
            "name": "d", "format": "qcow2", "datastore": "local", "node": "n1",
            "origin": {"kind": "blank"}, "operation": "op1",
            "moving": {"datastore": "nfs", "mover": "n1", "operation": "op1", "bytes": 1000},
        });
        let with = |v: &Value, bytes: Value| {
            let mut n = v.clone();
            n["moving"]["bytes"] = bytes;
            n
        };
        // Forwards, with the waiting condition dropped: allowed.
        let mut ahead = with(&cur, 5000.into());
        ahead["conditions"] = serde_json::json!([]);
        assert_eq!(check_disk_status_only(&cur, &ahead, "n1"), Ok(()));
        // The first, on a move without any yet.
        let mut fresh = cur.clone();
        fresh["moving"].as_object_mut().unwrap().remove("bytes");
        assert_eq!(check_disk_status_only(&fresh, &cur, "n1"), Ok(()));
        // Backwards, the same, or not a number: refused.
        assert!(check_disk_status_only(&cur, &with(&cur, 999.into()), "n1").is_err());
        assert!(check_disk_status_only(&ahead, &cur, "n1").is_err());
        assert!(check_disk_status_only(&cur, &fresh, "n1").is_err());
        assert!(check_disk_status_only(&cur, &with(&cur, "5000".into()), "n1").is_err());
        assert!(check_disk_status_only(&cur, &with(&cur, (-1).into()), "n1").is_err());
        // Anything else of `moving` with it: refused.
        let mut elsewhere = ahead.clone();
        elsewhere["moving"]["datastore"] = "other".into();
        assert!(check_disk_status_only(&cur, &elsewhere, "n1").is_err());
        let mut flattened = ahead.clone();
        flattened["moving"]["flatten"] = true.into();
        assert!(check_disk_status_only(&cur, &flattened, "n1").is_err());
        // Nor by another node, nor on a move without an operation (D30).
        assert!(check_disk_status_only(&cur, &ahead, "n2").is_err());
        let mut no_op = cur.clone();
        no_op["operation"] = Value::Null;
        no_op["moving"]["operation"] = Value::Null;
        assert!(check_disk_status_only(&no_op, &with(&no_op, 5000.into()), "n1").is_err());

        // The leader's cancel, then the mover's progress made before it saw
        // it: refused, the cancel kept; made after, allowed with it.
        let mut asked = cur.clone();
        asked["moving"]["cancel_asked"] = true.into();
        assert!(check_disk_status_only(&asked, &ahead, "n1").is_err());
        let after = with(&asked, 5000.into());
        assert_eq!(check_disk_status_only(&asked, &after, "n1"), Ok(()));
        // And the mover's ending after a cancel, from a record with
        // progress, as before.
        let mut ended = after.clone();
        ended["moving"] = Value::Null;
        ended["operation"] = Value::Null;
        assert_eq!(check_disk_status_only(&after, &ended, "n1"), Ok(()));
    }

    #[test]
    fn a_vm_placed_on_a_node_brings_the_credential_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("db")).unwrap();
        // Synthetic credential: a placeholder hash, no real secret.
        let cred = serde_json::json!({ "project": "p", "username": "alice", "passwd_hash": "[test-hash]", "ssh_authorized_keys": [] });
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(TableId::Credentials.definition())?
                .insert("p/alice", cred.to_string().as_bytes())?;
            Ok(())
        })
        .unwrap();
        let ws = |ops| WriteSet {
            format: WRITE_SET_FORMAT,
            origin: Origin::Api,
            ops,
        };

        // Written before any VM of n1 uses it: not n1's.
        assert!(
            filter_for(
                &db,
                "n1",
                &ws(vec![put(TableId::Credentials, "p/alice", &cred)])
            )
            .ops
            .is_empty()
        );

        // The VM placed on n1 brings it, ahead of the VM.
        let vm = serde_json::json!({ "meta": { "project": "p" }, "spec": { "config": { "credential": "alice" } }, "status": { "placement": { "node": "n1" } } });
        let f = filter_for(&db, "n1", &ws(vec![put(TableId::Vms, "vm1", &vm)]));
        let tables: Vec<TableId> = f.ops.iter().map(|o| o.table()).collect();
        assert_eq!(tables, [TableId::Credentials, TableId::Vms]);
        assert_eq!(f.ops[0].key(), b"p/alice");
        // Once, though two VMs name it; another node gets neither.
        assert_eq!(
            filter_for(
                &db,
                "n1",
                &ws(vec![
                    put(TableId::Vms, "vm1", &vm),
                    put(TableId::Vms, "vm2", &vm)
                ])
            )
            .ops
            .len(),
            3
        );
        assert!(
            filter_for(&db, "n2", &ws(vec![put(TableId::Vms, "vm1", &vm)]))
                .ops
                .is_empty()
        );
        // Migrating to n2 (spec/32 §4): n2 sees it, with its credential.
        let mut migrating = vm.clone();
        migrating["status"]["migration"] = serde_json::json!({ "target": "n2" });
        let f = filter_for(&db, "n2", &ws(vec![put(TableId::Vms, "vm1", &migrating)]));
        let tables: Vec<TableId> = f.ops.iter().map(|o| o.table()).collect();
        assert_eq!(tables, [TableId::Credentials, TableId::Vms]);
        assert!(
            filter_for(&db, "n3", &ws(vec![put(TableId::Vms, "vm1", &migrating)]))
                .ops
                .is_empty()
        );
    }

    /// Datastores reach only nodes that know their tables, and a node
    /// writes only its own row (spec/24-storage.md S2).
    #[test]
    fn datastores_go_to_nodes_that_know_them_and_rows_are_each_nodes_own() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("db")).unwrap();
        let node = |level: u32| serde_json::json!({ "status": { "features": { "feature_level": level } } });
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            let mut t = tx.open_table(TableId::Nodes.definition())?;
            t.insert("old", node(1).to_string().as_bytes())?;
            t.insert("new", node(2).to_string().as_bytes())?;
            Ok(())
        })
        .unwrap();
        let ds = serde_json::json!({ "id": "d1" });
        let ws = WriteSet {
            format: WRITE_SET_FORMAT,
            origin: Origin::Api,
            ops: vec![
                put(TableId::Datastores, "d1", &ds),
                put(TableId::DatastoreNodes, "d1/new", &ds),
                put(TableId::Projects, "p", &ds),
            ],
        };
        let tables = |n: &str| -> Vec<TableId> {
            filter_for(&db, n, &ws)
                .ops
                .iter()
                .map(|o| o.table())
                .collect()
        };
        assert_eq!(tables("old"), [TableId::Projects]);
        assert_eq!(
            tables("new"),
            [
                TableId::Datastores,
                TableId::DatastoreNodes,
                TableId::Projects
            ]
        );
        assert_eq!(
            snapshot_for(&db, "old")
                .unwrap()
                .ops
                .iter()
                .filter(|o| SHARED_DATASTORES.contains(&o.table()))
                .count(),
            0
        );

        let row = |key: &str| WriteSet {
            format: WRITE_SET_FORMAT,
            origin: Origin::Controller,
            ops: vec![put(TableId::DatastoreNodes, key, &ds)],
        };
        let check = |n: &str, ws: &WriteSet| {
            db.write(
                Origin::Controller,
                |tx| -> Result<Result<(), String>, StoreError> {
                    Ok(check_status_write(tx, n, ws))
                },
            )
            .unwrap()
        };
        assert!(check("new", &row("d1/new")).is_ok());
        assert!(check("new", &row("d1/old")).is_err());
    }

    /// A checkpoint goes only to its node, and only once that node knows
    /// the table; that node writes its progress, not its request, and
    /// removes it only once asked (spec/33-agent-sandboxes.md §5.1).
    #[test]
    fn checkpoints_are_their_nodes_and_it_writes_only_their_progress() {
        use crate::sandbox::checkpoint::{CHECKPOINT_FEATURE_LEVEL, Checkpoint, CheckpointPhase};
        const LEVEL: u32 = CHECKPOINT_FEATURE_LEVEL;
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("db")).unwrap();
        let node = |level: u32| serde_json::json!({ "status": { "features": { "feature_level": level } } });
        let c = Checkpoint::new("c1".into(), "vm1".into(), "p1".into(), "n3".into(), 1);
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            let mut t = tx.open_table(TableId::Nodes.definition())?;
            t.insert("n2", node(LEVEL - 1).to_string().as_bytes())?;
            t.insert("n3", node(LEVEL).to_string().as_bytes())?;
            t.insert("other", node(LEVEL).to_string().as_bytes())?;
            tx.open_table(TableId::Checkpoints.definition())?
                .insert("c1", serde_json::to_vec(&c).unwrap().as_slice())?;
            Ok(())
        })
        .unwrap();
        let cv = serde_json::to_value(&c).unwrap();
        let ws = WriteSet {
            format: WRITE_SET_FORMAT,
            origin: Origin::Api,
            ops: vec![put(TableId::Checkpoints, "c1", &cv)],
        };
        let kept = |n: &str| filter_for(&db, n, &ws).ops.len();
        assert_eq!(kept("n3"), 1);
        assert_eq!(kept("other"), 0, "another node's");
        // A node below the level, even if it were the checkpoint's, gets none.
        let mut on2 = cv.clone();
        on2["node"] = "n2".into();
        let ws2 = WriteSet {
            ops: vec![put(TableId::Checkpoints, "c1", &on2)],
            ..ws.clone()
        };
        assert_eq!(filter_for(&db, "n2", &ws2).ops.len(), 0);
        let in_snapshot = |n: &str| {
            snapshot_for(&db, n)
                .unwrap()
                .ops
                .iter()
                .filter(|o| o.table() == TableId::Checkpoints)
                .count()
        };
        assert_eq!((in_snapshot("n3"), in_snapshot("other")), (1, 0));

        let check = |n: &str, ws: &WriteSet| {
            db.write(
                Origin::Controller,
                |tx| -> Result<Result<(), String>, StoreError> {
                    Ok(check_status_write(tx, n, ws))
                },
            )
            .unwrap()
        };
        let mut taken = c.clone();
        taken.phase = CheckpointPhase::Ready;
        taken.group = Some("g1".into());
        let progress = WriteSet {
            format: WRITE_SET_FORMAT,
            origin: Origin::Controller,
            ops: vec![put(
                TableId::Checkpoints,
                "c1",
                &serde_json::to_value(&taken).unwrap(),
            )],
        };
        assert!(check("n3", &progress).is_ok());
        assert!(check("other", &progress).is_err(), "another node's");
        let mut moved = taken.clone();
        moved.vm = "vm2".into();
        let request = WriteSet {
            ops: vec![put(
                TableId::Checkpoints,
                "c1",
                &serde_json::to_value(&moved).unwrap(),
            )],
            ..progress.clone()
        };
        assert!(check("n3", &request).unwrap_err().contains("progress"));
        let removal = WriteSet {
            ops: vec![Op::Delete {
                table: TableId::Checkpoints,
                key: b"c1".to_vec(),
            }],
            ..progress.clone()
        };
        assert!(
            check("n3", &removal)
                .unwrap_err()
                .contains("not been asked")
        );
    }

    /// spec/14-clustering.md D34: a node reports its own status, but its
    /// cluster address is the servers' to set.
    #[test]
    fn a_node_may_not_change_its_own_address() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("db")).unwrap();
        let cur = serde_json::json!({
            "meta": { "id": "n1" }, "spec": { "name": "a" },
            "status": { "phase": "Active", "advertise": "10.0.0.1:7443", "uptime": 1 },
        });
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(TableId::Nodes.definition())?
                .insert("n1", cur.to_string().as_bytes())?;
            Ok(())
        })
        .unwrap();
        let check = |v: &Value| {
            let ws = WriteSet {
                format: WRITE_SET_FORMAT,
                origin: Origin::Controller,
                ops: vec![put(TableId::Nodes, "n1", v)],
            };
            db.write(
                Origin::Controller,
                |tx| -> Result<Result<(), String>, StoreError> {
                    Ok(check_status_write(tx, "n1", &ws))
                },
            )
            .unwrap()
        };
        let mut report = cur.clone();
        report["status"]["uptime"] = 2.into();
        report["status"]["roce"] = serde_json::json!([{
            "bridge": "gxbr-up", "uplink": "br0", "address": "192.0.2.1",
            "subnet": "192.0.2.0/24", "mac": "02:00:00:00:00:01", "gid_v2": true,
        }]);
        assert_eq!(check(&report), Ok(()));
        let mut moved = cur.clone();
        moved["status"]["advertise"] = "10.0.0.2:7443".into();
        assert_eq!(
            check(&moved),
            Err("a node may not change its own status.advertise".into())
        );
        let mut dropped = cur.clone();
        dropped["status"]
            .as_object_mut()
            .unwrap()
            .remove("advertise");
        assert!(check(&dropped).is_err());
    }

    /// spec/14-clustering.md §5.9 step 6: an imported node is `Draining`
    /// until its first report, which makes it `Active` and schedulable,
    /// unless a person drained it in between.
    #[test]
    fn an_imported_node_confirms_with_its_first_report_unless_drained_since() {
        use crate::node::{Node, NodePhase, NodeRole, NodeSpec};
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("db")).unwrap();
        let committed = |phase: NodePhase, awaiting: bool| {
            let mut n = Node::new(
                "n1",
                NodeSpec {
                    name: "node-a".into(),
                    role: NodeRole::Agent,
                    unschedulable: true,
                    labels: Default::default(),
                    br_int_datapath: Default::default(),
                    bridge_mappings: Default::default(),
                    drop_spare_files_before: None,
                    cordoned_devices: Default::default(),
                },
            );
            n.status.phase = phase;
            n.status.awaiting_confirmation = awaiting;
            serde_json::to_value(&n).unwrap()
        };
        let store = |v: &Value| {
            db.write(Origin::Api, |tx| -> Result<(), StoreError> {
                tx.open_table(TableId::Nodes.definition())?
                    .insert("n1", v.to_string().as_bytes())?;
                Ok(())
            })
            .unwrap()
        };
        let stored = || -> Node {
            let txn = db.begin_read().unwrap();
            let t = txn.open_table(TableId::Nodes.definition()).unwrap();
            serde_json::from_slice(t.get("n1").unwrap().unwrap().value()).unwrap()
        };
        // What the node writes: its own view of the record, with what it found.
        let report = |cur: &Value| {
            let mut r = cur.clone();
            r["status"]["capacity"]["cpus"] = 8.into();
            r["meta"]["resource_version"] = 2.into();
            r
        };
        let apply = |v: &Value| {
            let ws = WriteSet {
                format: WRITE_SET_FORMAT,
                origin: Origin::Controller,
                ops: vec![put(TableId::Nodes, "n1", v)],
            };
            db.write(Origin::Controller, |tx| apply_checked(tx, "n1", &ws))
                .map_err(|e| match e {
                    StatusWriteError::Refused(m) => m,
                    StatusWriteError::Store(e) => e,
                })
        };

        // The commit's record; the node's first report makes it Active.
        let cur = committed(NodePhase::Draining, true);
        store(&cur);
        assert_eq!(apply(&report(&cur)), Ok(true));
        let n = stored();
        assert_eq!(n.status.phase, NodePhase::Active);
        assert!(!n.spec.unschedulable && !n.status.awaiting_confirmation);
        assert_eq!(n.status.capacity.cpus, 8, "the report itself is kept");
        assert_eq!(n.meta.generation, 2, "the spec changed");
        // Its next report changes nothing more.
        let now = serde_json::to_value(stored()).unwrap();
        let mut next = now.clone();
        next["status"]["capacity"]["cpus"] = 16.into();
        assert_eq!(apply(&next), Ok(false));
        assert_eq!(stored().status.phase, NodePhase::Active);

        // A node of an older version leaves the mark out of its report: the
        // leader's record decides.
        let cur = committed(NodePhase::Draining, true);
        store(&cur);
        let mut old = report(&cur);
        old["status"]
            .as_object_mut()
            .unwrap()
            .remove("awaiting_confirmation");
        assert_eq!(apply(&old), Ok(true));
        assert_eq!(stored().status.phase, NodePhase::Active);

        // Drained by a person before the report (the mark cleared): it stays.
        let cur = committed(NodePhase::Draining, false);
        store(&cur);
        assert_eq!(apply(&report(&cur)), Ok(false));
        let n = stored();
        assert_eq!(n.status.phase, NodePhase::Draining);
        assert!(n.spec.unschedulable);

        // A mark on a node that has reported already is not the import's:
        // only the first report confirms.
        let mut cur = committed(NodePhase::Draining, true);
        cur["status"]["features"]["feature_level"] = crate::node::FEATURE_LEVEL.into();
        store(&cur);
        assert_eq!(apply(&report(&cur)), Ok(false));
        assert_eq!(stored().status.phase, NodePhase::Draining);

        // A detach started before the report: the node stays Departing.
        let cur = committed(NodePhase::Departing, true);
        store(&cur);
        assert_eq!(apply(&report(&cur)), Ok(false));
        assert_eq!(stored().status.phase, NodePhase::Departing);

        // A node may not mark itself, which would undrain it at its next report.
        let cur = committed(NodePhase::Draining, false);
        store(&cur);
        let mut marked = report(&cur);
        marked["status"]["awaiting_confirmation"] = true.into();
        assert_eq!(
            apply(&marked),
            Err("a node may not change its own status.awaiting_confirmation".into())
        );
        assert!(!stored().status.awaiting_confirmation);
    }

    /// A node creates the record of a kernel it extracts from one of its
    /// VMs' disks, and nothing else in the catalog (spec/23-kernel-boot.md §10.5).
    #[test]
    fn a_node_creates_only_kernels_it_extracts_from_its_disks() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("db")).unwrap();
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            let mut vms = tx.open_table(TableId::Vms.definition())?;
            for (id, n) in [("vm1", "n1"), ("vm2", "n2")] {
                let v = serde_json::json!({ "status": { "placement": { "node": n } } });
                vms.insert(id, v.to_string().as_bytes())?;
            }
            let mut disks = tx.open_table(TableId::Disks.definition())?;
            for (id, n) in [("d1", "n1"), ("d2", "n2")] {
                disks.insert(id, serde_json::json!({ "node": n }).to_string().as_bytes())?;
            }
            tx.open_table(TableId::Images.definition())?
                .insert("old", b"{}".as_slice())?;
            Ok(())
        })
        .unwrap();
        let kernel = |id: &str, vm: &str, disk: &str, node: &str| {
            serde_json::json!({
                "id": id, "name": "k", "kind": "kernel", "status": { "state": "extracting" },
                "source": { "kind": "extracted", "image_id": "", "disk_id": disk },
                "owner": vm, "extract_node": node, "format": "raw",
            })
        };
        let check = |ws: Vec<Op>| {
            let ws = WriteSet {
                format: WRITE_SET_FORMAT,
                origin: Origin::Controller,
                ops: ws,
            };
            db.write(
                Origin::Controller,
                |tx| -> Result<Result<(), String>, StoreError> {
                    Ok(check_status_write(tx, "n1", &ws))
                },
            )
            .unwrap()
        };
        let ok = kernel("k1", "vm1", "d1", "n1");
        assert!(check(vec![put(TableId::Images, "k1", &ok)]).is_ok());
        let mut ready = ok.clone();
        ready["status"] = serde_json::json!({ "state": "ready" });
        let mut pinned = ok.clone();
        pinned["pinned"] = serde_json::json!(["n2"]);
        let mut disk_image = ok.clone();
        disk_image["kind"] = serde_json::json!("disk");
        for (what, key, v) in [
            ("ready", "k1", ready),
            ("pinned", "k1", pinned),
            ("a disk image", "k1", disk_image),
            ("another id", "k2", ok.clone()),
            (
                "an existing record",
                "old",
                kernel("old", "vm1", "d1", "n1"),
            ),
            ("another node's disk", "k1", kernel("k1", "vm1", "d2", "n1")),
            ("another node's VM", "k1", kernel("k1", "vm2", "d1", "n1")),
            ("for another node", "k1", kernel("k1", "vm1", "d1", "n2")),
        ] {
            assert!(
                check(vec![put(TableId::Images, key, &v)]).is_err(),
                "{what}"
            );
        }
        assert!(
            check(vec![Op::Delete {
                table: TableId::Images,
                key: b"old".to_vec()
            }])
            .is_err()
        );
    }

    /// A hyperstor disk's worker is a server (S22), maybe not its VM's node;
    /// that node releases it as the instance ends (D11), and as the VM is
    /// deleted asks the worker to delete the VM's own disk or lets a kept one
    /// go. Nothing else.
    #[test]
    fn a_vms_node_releases_or_asks_to_delete_a_disk_another_node_works_on() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("db")).unwrap();
        let disk = serde_json::json!({
            "id": "d1", "node": null, "worker": "n2", "attached_to": "vm1", "phase": "ready",
        });
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            let mut vms = tx.open_table(TableId::Vms.definition())?;
            for (id, n) in [("vm1", "n1"), ("vm2", "n3")] {
                let v = serde_json::json!({
                    "meta": { "deletion_requested_at": 1 },
                    "status": { "placement": { "node": n } },
                });
                vms.insert(id, v.to_string().as_bytes())?;
            }
            tx.open_table(TableId::Disks.definition())?
                .insert("d1", disk.to_string().as_bytes())?;
            Ok(())
        })
        .unwrap();
        let check = |n: &str, ops: Vec<Op>| {
            let ws = WriteSet {
                format: WRITE_SET_FORMAT,
                origin: Origin::Controller,
                ops,
            };
            db.write(
                Origin::Controller,
                |tx| -> Result<Result<(), String>, StoreError> {
                    Ok(check_status_write(tx, n, &ws))
                },
            )
            .unwrap()
        };
        let event = put(TableId::Events, "disk/d1", &serde_json::json!([]));
        let mut released = disk.clone();
        released["attached_to"] = Value::Null;
        assert_eq!(
            check(
                "n1",
                vec![put(TableId::Disks, "d1", &released), event.clone()]
            ),
            Ok(())
        );
        // The worker still may; a node whose VM doesn't hold it may not.
        assert!(check("n2", vec![put(TableId::Disks, "d1", &released)]).is_ok());
        assert!(check("n3", vec![put(TableId::Disks, "d1", &released)]).is_err());
        let mut more = released.clone();
        more["phase"] = "deleting".into();
        let mut moved = disk.clone();
        moved["attached_to"] = "vm2".into();
        for (what, ops) in [
            (
                "more than the release",
                vec![put(TableId::Disks, "d1", &more)],
            ),
            ("another claim", vec![put(TableId::Disks, "d1", &moved)]),
            ("an event alone", vec![event.clone()]),
            (
                "a delete",
                vec![Op::Delete {
                    table: TableId::Disks,
                    key: b"d1".to_vec(),
                }],
            ),
        ] {
            assert!(check("n1", ops).is_err(), "{what}");
        }

        // In the write that deletes its VM: the VM's own disk's deletion
        // asked of the worker, or a kept disk let go; nothing more.
        let gone = Op::Delete {
            table: TableId::Vms,
            key: b"vm1".to_vec(),
        };
        let mut owned = disk.clone();
        owned["owner"] = "vm1".into();
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(TableId::Disks.definition())?
                .insert("d1", owned.to_string().as_bytes())?;
            Ok(())
        })
        .unwrap();
        let mut asked = owned.clone();
        asked["attached_to"] = Value::Null;
        asked["deletion_requested_at"] = 1.into();
        let mut kept = owned.clone();
        kept["attached_to"] = Value::Null;
        kept["owner"] = Value::Null;
        for (what, w) in [("asked", &asked), ("kept", &kept)] {
            let ops = vec![gone.clone(), put(TableId::Disks, "d1", w)];
            assert_eq!(check("n1", ops), Ok(()), "{what}");
            assert!(check("n3", vec![gone.clone(), put(TableId::Disks, "d1", w)]).is_err());
            assert!(
                check("n1", vec![put(TableId::Disks, "d1", w)]).is_err(),
                "{what} alone"
            );
        }
        let mut both = asked.clone();
        both["owner"] = Value::Null;
        let mut grown = asked.clone();
        grown["size_bytes"] = 2.into();
        for (what, w) in [("asked and disowned", both), ("more", grown)] {
            assert!(
                check("n1", vec![gone.clone(), put(TableId::Disks, "d1", &w)]).is_err(),
                "{what}"
            );
        }
        // Purged too only when the VM's deletion asked for it (S46).
        let mut purged = asked.clone();
        purged["purge"] = true.into();
        assert!(
            check("n1", vec![gone.clone(), put(TableId::Disks, "d1", &purged)]).is_err(),
            "purge unasked"
        );
        let purging = serde_json::json!({
            "meta": {
                "deletion_requested_at": 1,
                "finalizers": [crate::controller::vm::FINALIZER_PURGE_OWNED_DISKS],
            },
            "status": { "placement": { "node": "n1" } },
        });
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(TableId::Vms.definition())?
                .insert("vm1", purging.to_string().as_bytes())?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            check("n1", vec![gone.clone(), put(TableId::Disks, "d1", &purged)]),
            Ok(()),
            "purge asked"
        );
        let mut purged_kept = kept.clone();
        purged_kept["purge"] = true.into();
        assert!(
            check(
                "n1",
                vec![gone.clone(), put(TableId::Disks, "d1", &purged_kept)]
            )
            .is_err(),
            "purge without its deletion"
        );
        let plain = serde_json::json!({
            "meta": { "deletion_requested_at": 1 },
            "status": { "placement": { "node": "n1" } },
        });
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(TableId::Vms.definition())?
                .insert("vm1", plain.to_string().as_bytes())?;
            Ok(())
        })
        .unwrap();
        // The same where the VM's node works on the disk itself (a
        // node-local disk of an agent's).
        let mut local = owned.clone();
        local["node"] = "n1".into();
        local["worker"] = Value::Null;
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(TableId::Disks.definition())?
                .insert("d1", local.to_string().as_bytes())?;
            Ok(())
        })
        .unwrap();
        for (what, asked, owner) in [
            ("kept", Value::Null, Value::Null),
            ("asked", 1.into(), "vm1".into()),
        ] {
            let mut w = local.clone();
            w["attached_to"] = Value::Null;
            w["owner"] = owner;
            w["deletion_requested_at"] = asked;
            let ops = vec![gone.clone(), put(TableId::Disks, "d1", &w)];
            assert_eq!(check("n1", ops), Ok(()), "{what}, on its own node");
            assert!(
                check("n1", vec![put(TableId::Disks, "d1", &w)]).is_err(),
                "{what} alone, on its own node"
            );
        }
        // Another's disk: its deletion is not the VM's to ask.
        let mut theirs = disk.clone();
        theirs["owner"] = "vm2".into();
        db.write(Origin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(TableId::Disks.definition())?
                .insert("d1", theirs.to_string().as_bytes())?;
            Ok(())
        })
        .unwrap();
        let mut asked = theirs.clone();
        asked["attached_to"] = Value::Null;
        asked["deletion_requested_at"] = 1.into();
        assert!(check("n1", vec![gone.clone(), put(TableId::Disks, "d1", &asked)]).is_err());
        assert!(
            check(
                "n1",
                vec![
                    gone.clone(),
                    Op::Delete {
                        table: TableId::Disks,
                        key: b"d1".to_vec()
                    }
                ]
            )
            .is_err()
        );
    }

    /// A snapshot (or a lagged receiver) resets the log to a revision: older
    /// watches list again, and a list at that revision watches on.
    #[test]
    fn a_reset_log_serves_watches_from_its_revision() {
        let ws = || {
            Arc::new(WriteSet {
                format: WRITE_SET_FORMAT,
                origin: Origin::Api,
                ops: vec![put(TableId::Vms, "v", &serde_json::json!({}))],
            })
        };
        let log = WriteLog::new(10);
        log.reset(5);
        log.push(6, ws());
        let (upto, got) = log.after(5, 10).unwrap();
        assert_eq!((upto, got.len()), (6, 1));
        // A snapshot at 100: a watch from 6 lists again; one from 100 waits.
        log.reset(100);
        assert!(log.after(6, 10).is_none());
        assert_eq!(
            log.after(100, 10).map(|(u, e)| (u, e.len())),
            Some((100, 0))
        );
        // Entries a lagged receiver still holds from before are dropped.
        log.push(50, ws());
        assert_eq!(
            log.after(100, 10).map(|(u, e)| (u, e.len())),
            Some((100, 0))
        );
        log.push(101, ws());
        assert_eq!(
            log.after(100, 10).map(|(u, e)| (u, e.len())),
            Some((101, 1))
        );
    }
}
