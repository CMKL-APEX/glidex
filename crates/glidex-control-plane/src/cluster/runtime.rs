//! A node's running cluster membership: its TLS identity, its Raft member
//! (servers), the :8842 node API, and the read barrier (§6.4).

use super::config::ClusterConfig;
use super::identity::{Files, Identity};
use super::net::{ClusterTls, PeerCert, PeerClient, TlsMaterial};
use super::pki::{Ca, PkiError};
use super::raft::{ClusterNode, RaftId, Rpc, Transport, TransportError};
use crate::node::NodeRole;
use crate::store::Db;
use bytes::Bytes;
use redb::ReadableTable as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ClusterError {
    #[error("{0}")]
    Pki(#[from] PkiError),
    #[error("{0}")]
    Net(#[from] super::net::NetError),
    #[error("{0}")]
    Store(#[from] crate::store::StoreError),
    #[error("{0}")]
    Other(String),
}

/// A node's answer about an upload it stages.
pub type UploadReply<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<serde_json::Value, (u16, String)>> + Send + 'a>,
>;

/// What a node's own manager answers when a server relays a request to it.
pub trait NodeHandlers: Send + Sync {
    fn vm_stats(&self, vm_id: &str) -> Option<serde_json::Value>;
    /// A file of image `id` this node holds (`main`, or a firmware `vars`
    /// template).
    fn image_file(&self, id: &str, part: &str) -> Option<std::path::PathBuf>;
    /// This node's departure committed and its receipt is on disk: the
    /// process should restart as a standalone host (§5.8.2 step 4).
    fn departed(&self) {}
    /// A node left the cluster with its resources: take it out of OVN
    /// (NB/SB clusters, chassis), as a removal does.
    fn left_ovn<'a>(
        &'a self,
        _node: &'a crate::node::Node,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }
    /// This node's NUMA and PCIe topology (spec/22-host-topology.md §3.2), as
    /// `TopologyTree` JSON.
    fn topology(&self) -> Option<serde_json::Value> {
        None
    }
    /// `prepare` or `release` this node's PCI device (spec/22-host-topology.md
    /// §5.3); an error is netd's (code, message).
    fn device_op(&self, _address: &str, _op: &str) -> Result<serde_json::Value, (String, String)> {
        Err(("unavailable".into(), "not available".into()))
    }
    /// A range of an upload this node stages (spec/36-image-service.md §5);
    /// an error is (HTTP status, message).
    fn upload_range<'a>(
        &'a self,
        _id: &'a str,
        _offset: u64,
        _bytes: bytes::Bytes,
    ) -> UploadReply<'a> {
        Box::pin(async { Err((404, "not available".to_string())) })
    }
    /// What an upload this node stages has received.
    fn upload_state<'a>(&'a self, _id: &'a str) -> UploadReply<'a> {
        Box::pin(async { Err((404, "not available".to_string())) })
    }
    /// Check and install an upload this node stages: `virtual_size`,
    /// `actual_size`, `sha256`.
    fn upload_finish<'a>(&'a self, _id: &'a str) -> UploadReply<'a> {
        Box::pin(async { Err((404, "not available".to_string())) })
    }
    /// This node's OVN chassis and tunnels from its netd (spec/16-clustering-ui.md §8b).
    fn ovn_status<'a>(
        &'a self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send + 'a>,
    > {
        Box::pin(async { Err("not available".to_string()) })
    }
}

/// The host's secrets key (spec/19-tenancy.md §13): the leader sends it to a
/// new server with the CA key, and to every server when it rotates it,
/// outside Raft.
pub trait SecretsKey: Send + Sync {
    /// The current key, and the previous one during a rotation.
    fn kek(
        &self,
    ) -> (
        zeroize::Zeroizing<Vec<u8>>,
        Option<zeroize::Zeroizing<Vec<u8>>>,
    );
    fn install_kek(&self, bytes: &[u8], previous: Option<&[u8]>) -> Result<(), String>;
    /// `Err` with why when this key can't be rotated here (a credential).
    fn can_rotate(&self) -> Result<(), String>;
    /// Re-wrap every data key with the current key; how many changed.
    fn rewrap(&self) -> Result<usize, String>;
    fn kek_id(&self) -> String;
    /// Seals `value` as `owner`'s `field` in the replicated store, under a
    /// data key the KEK wraps (a hyperstor datastore's key, spec/24-storage.md
    /// S20).
    fn seal_value(&self, owner: &str, field: &str, value: &str) -> Result<(), String>;
    /// The value sealed as `owner`'s `field`, if any; `Err` where this
    /// node's key can't open it (an agent).
    fn open_value(
        &self,
        owner: &str,
        field: &str,
    ) -> Result<Option<zeroize::Zeroizing<String>>, String>;
    fn forget_value(&self, owner: &str, field: &str) -> Result<(), String>;
}

pub struct Cluster {
    pub(crate) handlers: OnceLock<Arc<dyn NodeHandlers>>,
    /// Set once the API's auth service exists.
    pub(crate) secrets: OnceLock<Arc<dyn SecretsKey>>,
    pub identity: Identity,
    pub files: Files,
    pub db: Arc<Db>,
    pub node: Option<Arc<ClusterNode>>,
    pub tls: Arc<ClusterTls>,
    pub client: Arc<PeerClient>,
    pub config: ClusterConfig,
    pub(crate) ca: Mutex<Option<Ca>>,
    /// The API router, served to forwarded requests; set once the app exists.
    pub(crate) api: OnceLock<axum::Router>,
    /// The API's app, for the metadata questions nodes ask the leader
    /// (spec/29-workload-identity.md §15).
    pub(crate) app: OnceLock<Arc<crate::api::App>>,
    stop: tokio::sync::watch::Sender<bool>,
    barrier: Arc<Barrier>,
    /// `true` while this leader hands leadership over (D38): ReadIndex
    /// checks wait, as their heartbeat round would renew the voters' lease.
    pub(crate) transfer: tokio::sync::watch::Sender<bool>,
    /// API writes this leader is running (the gate counts them): a
    /// transfer waits for them before it pauses writes, so none is caught
    /// half way and refused (D38).
    pub(crate) leader_writes: Arc<std::sync::atomic::AtomicUsize>,
    /// Servers only: recent applied write sets for watches.
    pub(crate) log: Option<Arc<super::sync::WriteLog>>,
    pub(crate) liveness: super::sync::Liveness,
    /// One CA operation at a time (rotation, retirement); and when the last
    /// rotation attempt failed, so a retry waits a while.
    pub(crate) ca_op: tokio::sync::Mutex<Option<std::time::Instant>>,
    /// One writer of the departure files (pending database, its checksum,
    /// the receipt) at a time: the node's departure tick, or a dissolve.
    /// Without it the tick, finding no plan, discarded the pending database
    /// a dissolve was writing.
    pub(crate) departure_files: tokio::sync::Mutex<()>,
    /// The replicated CA bundle was last seen older than this node's own
    /// certificate (`trust_sync`): logged once, not every tick.
    pub(crate) ca_state_behind: std::sync::atomic::AtomicBool,
}

/// Raft messages over mTLS HTTP/2.
pub struct HttpTransport {
    pub client: Arc<PeerClient>,
}

#[async_trait::async_trait]
impl Transport for HttpTransport {
    async fn call(
        &self,
        _target: RaftId,
        addr: &str,
        rpc: Rpc,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, TransportError> {
        let r = self
            .client
            .request(
                crate::cluster::net::Target::server(addr),
                hyper::Method::POST,
                rpc.path(),
                &[("content-type", "application/json".into())],
                Bytes::from(body),
            )
            .await
            .map_err(|e| TransportError(e.to_string()))?;
        if !r.status.is_success() {
            return Err(TransportError(format!(
                "{addr}{}: {}",
                rpc.path(),
                r.status
            )));
        }
        Ok(r.body.to_vec())
    }

    async fn snapshot(
        &self,
        _target: RaftId,
        addr: &str,
        header: Vec<u8>,
        data: PathBuf,
    ) -> Result<Vec<u8>, TransportError> {
        use base64::Engine;
        let h = base64::engine::general_purpose::STANDARD.encode(header);
        let r = self
            .client
            .post_file(addr, "/raft/snapshot", &[("x-glidex-snapshot", h)], &data)
            .await
            .map_err(|e| TransportError(e.to_string()))?;
        if !r.status.is_success() {
            return Err(TransportError(format!(
                "{addr}/raft/snapshot: {}",
                r.status
            )));
        }
        Ok(r.body.to_vec())
    }
}

/// Coalesces concurrent read-index requests: a caller that arrives while a
/// round is in flight waits for the next one, so what it reads is never older
/// than its request (§6.4).
#[derive(Default)]
struct Barrier {
    state: Mutex<BarrierState>,
}

#[derive(Default)]
struct BarrierState {
    running: bool,
    waiters: Vec<tokio::sync::oneshot::Sender<Result<u64, String>>>,
}

impl Barrier {
    async fn index<F, Fut>(self: &Arc<Self>, round: F) -> Result<u64, String>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<u64, String>> + Send + 'static,
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let start = {
            let mut s = self.state.lock().unwrap();
            s.waiters.push(tx);
            !std::mem::replace(&mut s.running, true)
        };
        if start {
            let me = self.clone();
            tokio::spawn(async move {
                loop {
                    let batch = {
                        let mut s = me.state.lock().unwrap();
                        if s.waiters.is_empty() {
                            s.running = false;
                            return;
                        }
                        std::mem::take(&mut s.waiters)
                    };
                    let r = round().await;
                    for w in batch {
                        let _ = w.send(r.clone());
                    }
                }
            });
        }
        rx.await.map_err(|_| "read barrier dropped".to_string())?
    }
}

impl Cluster {
    /// Start this node's membership: TLS, Raft (servers) and the :8842 API.
    /// `listen` is where the node API binds.
    pub async fn start(
        db: Arc<Db>,
        files: Files,
        identity: Identity,
        config: ClusterConfig,
        listen: std::net::SocketAddr,
    ) -> Result<Arc<Cluster>, ClusterError> {
        let material = TlsMaterial::from_pem(
            &files.read(files.cert())?,
            &files.read(files.key())?,
            &files.read(files.trust())?,
        )?;
        let tls = ClusterTls::new(material)?;
        let client = PeerClient::new(tls.clone());
        let node = match identity.role {
            NodeRole::Server => {
                let transport: Arc<dyn Transport> = Arc::new(HttpTransport {
                    client: client.clone(),
                });
                Some(
                    super::raft::start_node(
                        db.clone(),
                        &files.raft(),
                        identity.raft_id,
                        &config.raft_settings(),
                        transport,
                    )
                    .await?,
                )
            }
            NodeRole::Agent => None,
        };
        let ca = files.load_ca()?;
        let log = node.is_some().then(|| {
            let l = super::sync::WriteLog::new(20_000);
            l.follow(&db);
            l
        });
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let cluster = Arc::new(Cluster {
            identity,
            files,
            db,
            node,
            tls: tls.clone(),
            client,
            config,
            ca: Mutex::new(ca),
            api: OnceLock::new(),
            app: OnceLock::new(),
            secrets: OnceLock::new(),
            stop,
            barrier: Arc::new(Barrier::default()),
            transfer: tokio::sync::watch::Sender::new(false),
            leader_writes: Default::default(),
            log,
            liveness: Default::default(),
            handlers: OnceLock::new(),
            ca_op: tokio::sync::Mutex::new(None),
            departure_files: tokio::sync::Mutex::new(()),
            ca_state_behind: Default::default(),
        });
        // A runtime that was just stopped may still hold the port for a moment.
        let mut bound = tokio::net::TcpListener::bind(listen).await;
        for _ in 0..50 {
            if bound.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            bound = tokio::net::TcpListener::bind(listen).await;
        }
        let listener =
            bound.map_err(|e| ClusterError::Other(format!("cannot listen on {listen}: {e}")))?;
        let router = super::server::router(cluster.clone());
        tokio::spawn(super::net::serve(listener, tls, router, stop_rx));
        if let Some(n) = &cluster.node {
            n.replicate();
            cluster.db.set_forwarder(Arc::new(LeaderForwarder {
                cluster: Arc::downgrade(&cluster),
                runtime: tokio::runtime::Handle::current(),
            }));
        }
        cluster.start_lifecycle();
        cluster.start_ca_tasks();
        cluster.start_departure_tasks();
        Ok(cluster)
    }

    pub fn role(&self) -> NodeRole {
        self.identity.role
    }

    pub fn is_leader(&self) -> bool {
        self.node.as_ref().is_some_and(|n| n.is_leader())
    }

    /// Wait while a leadership transfer runs here (D38), at most `limit`.
    pub(crate) async fn transfer_settled(&self, limit: Duration) {
        let mut rx = self.transfer.subscribe();
        let _ = tokio::time::timeout(limit, rx.wait_for(|t| !*t)).await;
    }

    pub fn leader_addr(&self) -> Option<String> {
        self.node.as_ref().and_then(|n| n.leader_addr())
    }

    /// Redeem a console ticket on the leader, which issued it
    /// (spec/11-security.md decision 21): `false` for a ticket that is
    /// unknown, used, expired, or another principal's or VM's.
    pub async fn redeem_console_ticket(
        &self,
        principal: &crate::authz::Ent,
        vm: &str,
        ticket: &str,
    ) -> Result<bool, String> {
        let addr = match self.leader_addr() {
            Some(a) => a,
            None => self
                .wait_for_leader(Duration::from_secs(3))
                .await
                .ok_or("the cluster has no leader right now")?,
        };
        let body = serde_json::to_vec(&serde_json::json!({
            "principal": principal,
            "vm": vm,
            "ticket": ticket,
        }))
        .map_err(|e| e.to_string())?;
        let r = self
            .client
            .request(
                crate::cluster::net::Target::server(&addr),
                hyper::Method::POST,
                "/cluster/v1/console-ticket",
                &[("content-type", "application/json".into())],
                Bytes::from(body),
            )
            .await
            .map_err(|e| e.to_string())?;
        if !r.status.is_success() {
            return Err(format!("the leader answered {}", r.status));
        }
        Ok(serde_json::from_slice::<serde_json::Value>(&r.body)
            .ok()
            .and_then(|v| v["redeemed"].as_bool())
            .unwrap_or(false))
    }

    /// The server to send writes and reads to: this one when it leads, else
    /// the leader. Agents ask any server they know of (§8).
    pub fn set_api(&self, router: axum::Router) {
        let _ = self.api.set(router);
    }

    pub fn set_app(&self, app: Arc<crate::api::App>) {
        let _ = self.app.set(app);
    }

    pub fn set_secrets(&self, s: Arc<dyn SecretsKey>) {
        let _ = self.secrets.set(s);
    }

    pub(crate) fn stop_rx(&self) -> tokio::sync::watch::Receiver<bool> {
        self.stop.subscribe()
    }

    pub fn shutdown(&self) {
        self.stop.send_replace(true);
    }

    pub async fn stop(&self) {
        self.shutdown();
        if let Some(n) = &self.node {
            n.shutdown().await;
        }
    }

    /// POST to the leader as a server (following one "not the leader").
    pub async fn post_leader(&self, path: &str, body: Bytes) -> Result<super::net::Reply, String> {
        let mut addr = self.leader_addr().ok_or("no leader")?;
        for _ in 0..2 {
            let r = self
                .client
                .request_timeout(
                    crate::cluster::net::Target::server(&addr),
                    hyper::Method::POST,
                    path,
                    &[("content-type", "application/json".into())],
                    body.clone(),
                    Duration::from_secs(30),
                )
                .await
                .map_err(|e| e.to_string())?;
            if r.status == hyper::StatusCode::MISDIRECTED_REQUEST
                && let Some(l) = serde_json::from_slice::<serde_json::Value>(&r.body)
                    .ok()
                    .and_then(|v| v["leader"].as_str().map(String::from))
            {
                addr = l;
                continue;
            }
            return Ok(r);
        }
        Err("no leader".into())
    }

    pub fn signing_ca(&self) -> Option<Ca> {
        self.ca.lock().unwrap().clone()
    }

    /// Wait until this node knows who leads, for a bounded time.
    pub async fn wait_for_leader(&self, timeout: Duration) -> Option<String> {
        let node = self.node.as_ref()?;
        node.wait_for_leader(timeout).await.ok()?;
        node.leader_addr()
    }

    /// Linearizable reads (§6.4): after this returns, the local replica has
    /// applied everything committed before the call. On the leader a heartbeat
    /// round to a quorum; on a follower, the leader's read index and a wait.
    pub async fn read_barrier(self: &Arc<Self>) -> Result<(), String> {
        let Some(node) = self.node.clone() else {
            return Err("this node is not a server".into());
        };
        // Right after an election or a restart there is briefly no leader.
        if node.leader().is_none() {
            let _ = node.wait_for_leader(Duration::from_secs(3)).await;
        }
        let me = self.clone();
        let idx = self
            .barrier
            .clone()
            .index(move || {
                let (me, node) = (me.clone(), node.clone());
                async move {
                    me.transfer_settled(super::transfer::settle_limit(&node))
                        .await;
                    if node.is_leader() {
                        let (read, _) = node
                            .raft
                            .get_read_log_id(glidex_raftstore::openraft::ReadPolicy::ReadIndex)
                            .await
                            .map_err(|e| e.to_string())?;
                        return Ok(read.log_id().index);
                    }
                    let mut addr = node.leader_addr();
                    for _ in 0..30 {
                        if addr.is_some() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        addr = node.leader_addr();
                    }
                    let Some(addr) = addr else {
                        return Err("no leader".into());
                    };
                    let r = me
                        .client
                        .request(
                            crate::cluster::net::Target::server(&addr),
                            hyper::Method::POST,
                            "/cluster/v1/read-index",
                            &[],
                            Bytes::new(),
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    if !r.status.is_success() {
                        return Err(format!("leader answered {}", r.status));
                    }
                    let v: serde_json::Value =
                        serde_json::from_slice(&r.body).map_err(|e| e.to_string())?;
                    v["index"]
                        .as_u64()
                        .ok_or_else(|| "bad read index".to_string())
                }
            })
            .await?;
        let node = self.node.as_ref().unwrap();
        node.raft
            .wait(Some(Duration::from_secs(10)))
            .applied_index_at_least(Some(idx), "read barrier")
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Whether this cluster ever issued the certificate with `serial`.
    pub fn was_issued(&self, serial: &str) -> bool {
        let Ok(txn) = self.db.begin_read() else {
            return false;
        };
        txn.open_table(crate::store::TableId::IssuedCerts.definition())
            .ok()
            .is_some_and(|t| t.get(serial).ok().flatten().is_some())
    }

    /// Verify a peer's certificate against what the leader issued (D20) and
    /// the deny list: a certificate the CA signed but the cluster never
    /// issued is refused. Agents hold both tables too (D33). A server
    /// certificate must also belong to a node listed as a current server.
    pub fn check_peer(&self, peer: &PeerCert) -> Result<(), &'static str> {
        use redb::ReadableTableMetadata;
        let Ok(txn) = self.db.begin_read() else {
            return Err("store unavailable");
        };
        let denied = txn
            .open_table(crate::store::TableId::NodeDenylist.definition())
            .ok()
            .is_some_and(|t| t.get(peer.serial.as_str()).ok().flatten().is_some());
        if denied {
            return Err(super::server::REVOKED);
        }
        // A node that has not received its first snapshot has an empty
        // registry and holds nothing to protect; it must still be able to
        // take the leader's first messages. From then on the registry decides.
        if let Ok(t) = txn.open_table(crate::store::TableId::IssuedCerts.definition()) {
            let empty = t.is_empty().unwrap_or(true);
            if !empty && t.get(peer.serial.as_str()).ok().flatten().is_none() {
                // Nor can it judge a certificate from a CA it has never
                // recorded one from: the replica is older than that CA, as on
                // a server rejoined after its forget rotated the CA
                // (glidex#638). Only a holder of that CA's key can have
                // issued it, and a server that left never had the key of
                // the CA its leave started (D20); the handshake has checked
                // it against the installed bundle.
                //
                // While it catches up, the first certificates of that CA may
                // arrive before the leader's own. Refusing the leader then
                // would keep the rest from ever arriving (glidex#657).
                if self.registry_predates_issuer(&t, peer)
                    || self.registry_predates_own_cert(&t, peer)
                {
                    return Ok(());
                }
                return Err("certificate was not issued by this cluster");
            }
            if !empty && peer.server && !Self::is_current_server(&txn, &peer.node_id) {
                return Err("certificate is not a current server's");
            }
        }
        Ok(())
    }

    /// No certificate in the registry `t` comes from the CA that signed
    /// `peer`'s, by the installed bundle.
    fn registry_predates_issuer(
        &self,
        t: &redb::ReadOnlyTable<&'static str, &'static [u8]>,
        peer: &PeerCert,
    ) -> bool {
        use redb::ReadableTable;
        let Some(issuer) = self
            .files
            .read(self.files.trust())
            .ok()
            .and_then(|trust| super::pki::issuer_of(&peer.der, &trust))
        else {
            return false;
        };
        let Ok(rows) = t.iter() else { return false };
        !rows.flatten().any(|(_, v)| {
            serde_json::from_slice::<serde_json::Value>(v.value())
                .is_ok_and(|v| v["issuer"].as_str() == Some(issuer.as_str()))
        })
    }

    /// The registry `t` doesn't hold this node's own certificate yet, and
    /// the CA that signed it signed `peer`'s too, by the installed bundle.
    ///
    /// A certificate is recorded before it is handed out, so such a registry
    /// is older than this node's join or rejoin, and may lack what that CA
    /// signed before it. Applying our own row ends this.
    fn registry_predates_own_cert(
        &self,
        t: &redb::ReadOnlyTable<&'static str, &'static [u8]>,
        peer: &PeerCert,
    ) -> bool {
        let Some(own) = self.own_cert_der() else {
            return false;
        };
        let Ok(serial) = super::pki::inspect_node_cert(&own).map(|c| c.serial) else {
            return false;
        };
        if !matches!(t.get(serial.as_str()), Ok(None)) {
            return false;
        }
        let Ok(trust) = self.files.read(self.files.trust()) else {
            return false;
        };
        let issuer = super::pki::issuer_of(&own, &trust);
        issuer.is_some() && issuer == super::pki::issuer_of(&peer.der, &trust)
    }

    /// `node` is listed as a server and isn't a tombstone. Removing or
    /// forgetting a node changes its row in the write that denies its
    /// certificates, so this holds before the deny list reaches an agent.
    fn is_current_server(txn: &redb::ReadTransaction, node: &str) -> bool {
        let Ok(t) = txn.open_table(crate::store::TableId::Nodes.definition()) else {
            return false;
        };
        t.get(node)
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice::<crate::node::Node>(v.value()).ok())
            .is_some_and(|n| {
                n.spec.role == crate::node::NodeRole::Server && !n.status.phase.is_tombstone()
            })
    }
}

/// Sends a follower's simple writes to the leader (see [`crate::store::Forwarder`]).
struct LeaderForwarder {
    cluster: std::sync::Weak<Cluster>,
    runtime: tokio::runtime::Handle,
}

impl LeaderForwarder {
    fn post(&self, path: &str, body: Vec<u8>) -> Result<Bytes, crate::store::StoreError> {
        use crate::store::StoreError;
        let c = self
            .cluster
            .upgrade()
            .ok_or(StoreError::NotLeader { leader: None })?;
        let path = path.to_string();
        crate::cluster::wait_on(&self.runtime, async move {
            let Some(addr) = c.leader_addr() else {
                return Err(StoreError::NotLeader { leader: None });
            };
            let r = c
                .client
                .request(
                    crate::cluster::net::Target::server(&addr),
                    hyper::Method::POST,
                    &path,
                    &[("content-type", "application/json".into())],
                    Bytes::from(body),
                )
                .await
                .map_err(|e| StoreError::Io(std::io::Error::other(e.to_string())))?;
            if r.status.is_success() {
                Ok(r.body)
            } else {
                Err(StoreError::Io(std::io::Error::other(format!(
                    "the leader answered {}: {}",
                    r.status,
                    String::from_utf8_lossy(&r.body)
                ))))
            }
        })
        .unwrap_or_else(|| {
            Err(StoreError::Io(std::io::Error::other(
                "the control plane is shutting down",
            )))
        })
    }
}

impl crate::store::Forwarder<crate::store::Glidex> for LeaderForwarder {
    fn write_raw(&self, ops: Vec<crate::store::Op>) -> Result<(), crate::store::StoreError> {
        let body = serde_json::to_vec(&ops)
            .map_err(|e| crate::store::StoreError::Io(std::io::Error::other(e.to_string())))?;
        self.post("/cluster/v1/raw", body).map(|_| ())
    }

    fn status_write(&self, ws: &crate::store::WriteSet) -> Result<u64, crate::store::StoreError> {
        let body = serde_json::to_vec(ws)
            .map_err(|e| crate::store::StoreError::Io(std::io::Error::other(e.to_string())))?;
        let out = self.post("/cluster/v1/status-write", body)?;
        Ok(serde_json::from_slice::<serde_json::Value>(&out)
            .ok()
            .and_then(|v| v["index"].as_u64())
            .unwrap_or(0))
    }

    fn call(
        &self,
        op: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, crate::store::StoreError> {
        let body = serde_json::to_vec(&serde_json::json!({ "op": op, "args": args }))
            .map_err(|e| crate::store::StoreError::Io(std::io::Error::other(e.to_string())))?;
        let out = self.post("/cluster/v1/auth", body)?;
        serde_json::from_slice(&out)
            .map_err(|e| crate::store::StoreError::Io(std::io::Error::other(e.to_string())))
    }
}
