//! CA rotation and certificate renewal (spec/14-clustering.md §12.5).
//!
//! The state is one row of `ca_bundle`: the trust bundle every node installs,
//! which CA signs now and which older ones are still trusted. A rotation is
//! four moves, each visible in that row so a new leader resumes:
//! (1) new CA key to every server, (2) trust {old, new}, (3) every node
//! renews its certificate against the new CA, (4) retire the old CA.

use super::net::TlsMaterial;
use super::pki::{self, Ca, NodeKey};
use super::runtime::{Cluster, ClusterError};
use crate::node::{NodeRole, NodeStore};
use crate::store::{Origin, TableId};
use bytes::Bytes;
use redb::ReadableTable;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const STATE_KEY: &str = "state";
/// Renew a node certificate this long before it expires.
const RENEW_BEFORE_SECS: i64 = 30 * 86400;
/// Start rotating a CA this long before it expires.
const ROTATE_BEFORE_SECS: i64 = 365 * 86400;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaState {
    /// Public certificates every node trusts.
    pub trust_pem: String,
    /// The CA that signs now.
    pub signing_fp: String,
    /// Older CAs still in the bundle until every node has renewed.
    #[serde(default)]
    pub retiring: Vec<String>,
    pub started_at: u64,
    /// Retire the old CAs at this time even if some node has not renewed.
    #[serde(default)]
    pub retire_at: Option<u64>,
    /// The servers that had left when this rotation started: it covers
    /// them, so one that left in the same second doesn't start another.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub covers: Vec<String>,
}

/// Who the leader's own rotations are started as (after a server left, or
/// before the CA expires; spec/34-operations.md O19).
pub const SYSTEM_CA: &str = "system:ca";

/// A rotation started: its answer, and the `rotate-ca` operation that
/// follows it (new, or the running one, `false`), below feature level 6
/// none.
pub struct Rotated {
    pub answer: Value,
    pub operation: Option<(crate::operations::Op, bool)>,
}

fn other(e: impl std::fmt::Display) -> ClusterError {
    ClusterError::Other(e.to_string())
}

/// Whether the CA state whose bundle is `trust_pem` is older than the node
/// certificate `cert_der`: none of its CAs signed it.
fn state_behind_cert(cert_der: &[u8], trust_pem: &str) -> bool {
    pki::issuer_of(cert_der, trust_pem).is_none()
}

/// The certificate (PEM) of the CA in `bundle` that signed `cert_der`, and no
/// other: what a node may take from an answer it couldn't authenticate.
fn issuer_cert(cert_der: &[u8], bundle: &str) -> Option<String> {
    pki::pem_bundle_ders(bundle)
        .ok()?
        .into_iter()
        .map(|d| pki::pem_of(&d))
        .find(|pem| pki::issuer_of(cert_der, pem).is_some())
}

/// Whether `cert_der` comes from a CA the state still trusts but no longer
/// signs with (a rotation's step 3). A certificate from a CA the state
/// doesn't know at all is newer than the state, not stale.
fn issued_by_retiring_ca(cert_der: &[u8], trust_pem: &str, signing_fp: &str) -> bool {
    pki::issuer_of(cert_der, trust_pem).is_some_and(|fp| fp != signing_fp)
}

fn normalize(pem: &str) -> String {
    pem.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `rotate-ca` operation a rotation to `fp` goes with (D37): the
/// running one, which follows the newer CA from now on (O19), and `false`;
/// or a new one as `actor`, to write with the state, and `true`.
pub fn rotation_operation(
    db: &Arc<crate::store::Db>,
    fp: &str,
    grace_secs: u64,
    actor: &str,
) -> Result<(crate::operations::Op, bool), ClusterError> {
    use crate::operations::{CLUSTER_TARGET, Operations, Work};
    let running = Operations::new(db.clone())
        .running_on(CLUSTER_TARGET)
        .map_err(other)?
        .filter(|o| matches!(o.spec.work, Work::RotateCa { .. }));
    if let Some(o) = running {
        return Ok((o, false));
    }
    let op = crate::operations::new_op(
        Work::RotateCa {
            signing_fp: fp.to_string(),
            grace_secs,
        },
        CLUSTER_TARGET.to_string(),
        actor.to_string(),
        crate::operations::Scope::default(),
        None,
        glidex_ops::now_ms(),
    );
    Ok((op, true))
}

/// Writes CA state `st`, and operation `op` with it in the same write (a
/// rotation's start, D37), so neither is stored without the other.
pub fn write_ca_state(
    db: &crate::store::Db,
    st: &CaState,
    op: Option<&crate::operations::Op>,
) -> Result<(), ClusterError> {
    let io =
        |e: serde_json::Error| crate::store::StoreError::Io(std::io::Error::other(e.to_string()));
    db.write(Origin::Api, |tx| -> Result<(), crate::store::StoreError> {
        tx.open_table(TableId::CaBundle.definition())?
            .insert(STATE_KEY, serde_json::to_vec(st).map_err(io)?.as_slice())?;
        if let Some(op) = op {
            tx.open_table(TableId::Operations.definition())?.insert(
                op.meta.id.as_str(),
                crate::operations::row(op).map_err(io)?.as_slice(),
            )?;
        }
        Ok(())
    })
    .map_err(other)
}

/// The CA state as the store has it (`None` before the first rotation).
pub fn read_ca_state(db: &crate::store::Db) -> Option<CaState> {
    let txn = db.begin_read().ok()?;
    let t = txn.open_table(TableId::CaBundle.definition()).ok()?;
    let v = t.get(STATE_KEY).ok()??;
    serde_json::from_slice(v.value()).ok()
}

/// The nodes CA `fp` issued a node certificate to (`issued_certs`; a DPU
/// chassis's certificate isn't one): how far a rotation's step 3 is.
pub fn issued_by(db: &crate::store::Db, fp: &str) -> std::collections::BTreeSet<String> {
    let Ok(txn) = db.begin_read() else {
        return Default::default();
    };
    let Ok(t) = txn.open_table(TableId::IssuedCerts.definition()) else {
        return Default::default();
    };
    t.iter()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|(_, v)| serde_json::from_slice::<Value>(v.value()).ok())
        .filter(|v| v["issuer"] == fp && v["kind"].as_str().is_none_or(|k| k == "node"))
        .filter_map(|v| v["node"].as_str().map(String::from))
        .collect()
}

impl Cluster {
    pub fn ca_state(&self) -> Option<CaState> {
        read_ca_state(&self.db)
    }

    /// The fingerprint tokens pin and joiners expect: the signing CA.
    pub fn signing_fp(&self) -> String {
        self.ca_state()
            .map(|s| s.signing_fp)
            .unwrap_or_else(|| self.identity.ca_fingerprint.clone())
    }

    fn write_state_with(
        &self,
        st: &CaState,
        op: Option<&crate::operations::Op>,
    ) -> Result<(), ClusterError> {
        write_ca_state(&self.db, st, op)
    }

    /// A server takes a new CA: its key becomes the signing key, the old key
    /// is kept until the rotation ends, and the certificate joins the trust file.
    pub fn install_signing_ca(&self, ca: Ca) -> Result<(), ClusterError> {
        let key = self.files.ca_key();
        if key.exists() {
            let old = key.with_extension("key.old");
            if !old.exists() {
                std::fs::rename(&key, &old).map_err(other)?;
            }
        }
        self.files.save_ca_key(ca.key_pem())?;
        let trust = self.files.read(self.files.trust()).unwrap_or_default();
        let fp = ca.public_key_fingerprint()?;
        if !pki::pem_bundle_ders(&trust)?.iter().any(|d| {
            pki::public_key_fingerprint(&pki::pem_of(d)).ok().as_deref() == Some(fp.as_str())
        }) {
            pki::write_private(
                &self.files.trust(),
                format!("{}\n{}", trust.trim_end(), ca.cert_pem).as_bytes(),
            )?;
        }
        *self.ca.lock().unwrap() = Some(ca);
        self.reload_tls()
    }

    fn next_key_path(&self) -> std::path::PathBuf {
        self.files.ca_key().with_extension("key.next")
    }

    fn next_cert_path(&self) -> std::path::PathBuf {
        crate::paths::file_in(&self.files.dir, "ca-next.crt")
    }

    /// Step 1 on a server: keep the new CA beside the current one. It only
    /// becomes the signing CA once the replicated state names it, so a
    /// rotation that fails half way leaves every server signing as before.
    pub fn stage_next_ca(&self, ca: &Ca) -> Result<(), ClusterError> {
        pki::write_private(&self.next_key_path(), ca.key_pem().as_bytes())?;
        pki::write_private(&self.next_cert_path(), ca.cert_pem.as_bytes())?;
        Ok(())
    }

    /// When the state names the staged CA as the signing one, switch to it.
    /// This node's certificate, DER; `None` when it can't be read.
    pub(super) fn own_cert_der(&self) -> Option<Vec<u8>> {
        let pem = self.files.read(self.files.cert()).ok()?;
        pki::pem_bundle_ders(&pem).ok()?.into_iter().next()
    }

    fn activate_next(&self, st: &CaState) {
        let current = self
            .signing_ca()
            .and_then(|c| c.public_key_fingerprint().ok());
        if current.as_deref() == Some(st.signing_fp.as_str()) {
            return;
        }
        let (Ok(key), Ok(cert)) = (
            std::fs::read_to_string(self.next_key_path()),
            std::fs::read_to_string(self.next_cert_path()),
        ) else {
            return;
        };
        let Ok(ca) = Ca::from_pem(&cert, &key) else {
            return;
        };
        if ca.public_key_fingerprint().ok().as_deref() != Some(st.signing_fp.as_str()) {
            return;
        }
        match self.install_signing_ca(ca) {
            Ok(()) => {
                let _ = std::fs::remove_file(self.next_key_path());
                let _ = std::fs::remove_file(self.next_cert_path());
                tracing::info!("this server signs with the new CA");
            }
            Err(e) => tracing::warn!("switching to the new CA: {}", e),
        }
    }

    fn reload_tls(&self) -> Result<(), ClusterError> {
        let m = TlsMaterial::from_pem(
            &self.files.read(self.files.cert())?,
            &self.files.read(self.files.key())?,
            &self.files.read(self.files.trust())?,
        )?;
        self.tls.reload(m)?;
        Ok(())
    }

    /// Rotate the secrets key (spec/19-tenancy.md §13, leader): a new key to
    /// every other server with the current one as its previous, then here,
    /// then every data key re-wrapped in one write. Until that write each
    /// server opens the data keys with the previous key, so a rotation cut
    /// short loses nothing and can be run again.
    pub async fn rotate_secrets_key(&self) -> Result<Value, ClusterError> {
        let _one = self.ca_op.lock().await;
        let node = self
            .node
            .as_ref()
            .ok_or_else(|| other("only a server rotates the secrets key"))?;
        if !node.is_leader() {
            return Err(other("this is not the leader"));
        }
        let s = self
            .secrets
            .get()
            .ok_or_else(|| other("nothing holds the secrets key here"))?;
        s.can_rotate().map_err(other)?;
        let (current, _) = s.kek();
        let new = zeroize::Zeroizing::new(crate::auth::random_bytes(
            crate::directory::secrets::KEK_LEN,
        ));
        use base64::Engine;
        let b64 = |v: &[u8]| base64::engine::general_purpose::STANDARD.encode(v);
        let body = json!({ "kek": b64(&new), "previous": b64(&current) }).to_string();
        let nodes = NodeStore::new(self.db.clone()).list().map_err(other)?;
        let mut servers = 0;
        for n in nodes.iter().filter(|n| {
            n.spec.role == NodeRole::Server
                && !n.status.phase.is_tombstone()
                && n.meta.id != self.identity.node_id
        }) {
            let addr = n
                .status
                .advertise
                .ok_or_else(|| other(format!("{} has no address", n.spec.name)))?;
            let r = self
                .client
                .request(
                    crate::cluster::net::Target::node(&n.meta.id, addr),
                    hyper::Method::PUT,
                    "/cluster/v1/secrets-key",
                    &[("content-type", "application/json".into())],
                    body.clone().into(),
                )
                .await
                .map_err(other)?;
            if !r.status.is_success() {
                return Err(other(format!(
                    "{} did not take the new secrets key: {}",
                    n.spec.name, r.status
                )));
            }
            servers += 1;
        }
        s.install_kek(&new, Some(&current)).map_err(other)?;
        let rewrapped = s.rewrap().map_err(other)?;
        tracing::info!(servers, rewrapped, "rotated the secrets key");
        Ok(json!({ "kek_id": s.kek_id(), "servers": servers + 1, "rewrapped": rewrapped }))
    }

    /// Steps 1–2 (leader): a new CA, its key to every server, then trust
    /// both, as `actor` (a person's request, or [`SYSTEM_CA`] for the
    /// leader's own). With OP4's operations on (spec/34-operations.md D32),
    /// the state's write also writes a `rotate-ca` operation (D37), unless
    /// one runs already: that one follows the new CA from now on (O19).
    /// Answers the rotation and the operation, with whether it is new.
    pub async fn rotate_ca(
        &self,
        grace_secs: Option<u64>,
        actor: &str,
    ) -> Result<Rotated, ClusterError> {
        let mut last = self.ca_op.lock().await;
        let r = self.rotate_ca_locked(grace_secs, actor).await;
        *last = r.is_err().then(std::time::Instant::now);
        r
    }

    async fn rotate_ca_locked(
        &self,
        grace_secs: Option<u64>,
        actor: &str,
    ) -> Result<Rotated, ClusterError> {
        let node = self
            .node
            .as_ref()
            .ok_or_else(|| other("only a server rotates the CA"))?;
        if !node.is_leader() {
            return Err(other("this is not the leader"));
        }
        let new = Ca::generate(&self.identity.cluster_id)?;
        let new_fp = new.public_key_fingerprint()?;
        let nodes = NodeStore::new(self.db.clone()).list().map_err(other)?;
        let body = json!({ "key_pem": new.key_pem(), "cert_pem": new.cert_pem }).to_string();
        for n in nodes.iter().filter(|n| {
            n.spec.role == NodeRole::Server
                && !n.status.phase.is_tombstone()
                && n.meta.id != self.identity.node_id
        }) {
            let addr = n
                .status
                .advertise
                .ok_or_else(|| other(format!("{} has no address", n.spec.name)))?;
            let r = self
                .client
                .request(
                    crate::cluster::net::Target::node(&n.meta.id, addr),
                    hyper::Method::PUT,
                    "/cluster/v1/ca",
                    &[("content-type", "application/json".into())],
                    body.clone().into(),
                )
                .await
                .map_err(other)?;
            if !r.status.is_success() {
                return Err(other(format!(
                    "{} did not take the new CA key: {}",
                    n.spec.name, r.status
                )));
            }
        }
        self.stage_next_ca(&new)?;
        let prev = self.ca_state();
        let old_bundle = prev
            .as_ref()
            .map(|s| s.trust_pem.clone())
            .unwrap_or_else(|| self.files.read(self.files.trust()).unwrap_or_default());
        let old_fps: Vec<String> = pki::pem_bundle_ders(&old_bundle)?
            .iter()
            .filter_map(|d| pki::public_key_fingerprint(&pki::pem_of(d)).ok())
            .collect();
        let now = crate::tenancy::now();
        let grace = grace_secs.unwrap_or(self.config.ca_rotation_grace_secs);
        let st = CaState {
            trust_pem: format!("{}\n{}", new.cert_pem.trim_end(), old_bundle.trim_end()),
            signing_fp: new_fp.clone(),
            retiring: old_fps,
            started_at: now,
            retire_at: Some(now + grace),
            covers: self.retired_servers(),
        };
        let op = self.rotation_operation(&new_fp, grace, actor)?;
        self.write_state_with(&st, op.as_ref().filter(|(_, new)| *new).map(|(o, _)| o))?;
        // Every server (this one first) switches once it sees the state.
        self.activate_next(&st);
        tracing::warn!(new_ca = %&new_fp[..12], "CA rotation started");
        Ok(Rotated {
            answer: json!({ "signing_ca": new_fp, "retiring": st.retiring.len(), "retire_at": st.retire_at }),
            operation: op,
        })
    }

    /// The `rotate-ca` operation a rotation goes with; none below feature
    /// level 6 (D32).
    fn rotation_operation(
        &self,
        fp: &str,
        grace_secs: u64,
        actor: &str,
    ) -> Result<Option<(crate::operations::Op, bool)>, ClusterError> {
        if self.feature_level() < crate::operations::OP4_OPERATIONS_FEATURE_LEVEL {
            return Ok(None);
        }
        rotation_operation(&self.db, fp, grace_secs, actor).map(Some)
    }

    /// Install the replicated trust bundle on this node (step 2), and let
    /// servers drop an old key once nothing is retiring (step 4).
    pub fn trust_sync(&self) {
        let Some(st) = self.ca_state() else { return };
        if self.node.is_some() {
            self.activate_next(&st);
        }
        // A state that doesn't know the CA of our own certificate is older
        // than the certificate: a rejoined node whose replica predates the
        // rotation its forget started. Installing that bundle would refuse
        // every current peer, so replication could never bring the newer
        // state (glidex#631). Wait for it instead.
        if let Some(der) = self.own_cert_der()
            && state_behind_cert(&der, &st.trust_pem)
        {
            if !self.ca_state_behind.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "the replicated CA bundle doesn't hold the CA of this node's certificate: \
                     keeping the installed bundle until this node catches up"
                );
            }
            return;
        }
        if self.ca_state_behind.swap(false, Ordering::Relaxed) {
            tracing::info!("the replicated CA bundle has caught up with this node's certificate");
        }
        let have = self.files.read(self.files.trust()).unwrap_or_default();
        if normalize(&have) != normalize(&st.trust_pem) {
            if let Err(e) = pki::write_private(&self.files.trust(), st.trust_pem.as_bytes())
                .map_err(other)
                .and_then(|_| self.reload_tls())
            {
                tracing::warn!("installing the CA bundle: {}", e);
            } else {
                tracing::info!("CA trust bundle updated");
            }
        }
        if st.retiring.is_empty() {
            let old = self.files.ca_key().with_extension("key.old");
            if old.exists() {
                let _ = std::fs::remove_file(old);
            }
        }
    }

    /// Mend an installed bundle that doesn't hold the CA of this node's own
    /// certificate (glidex#638). Such a node refuses every peer, so it can't
    /// learn a newer bundle from its replica, and #634 keeps what is
    /// installed. The CA is fetched without trusting the connection, from
    /// the cluster's servers, and only the one CA certificate whose key
    /// signed this node's certificate is installed: an answer can't add
    /// another CA. Returns whether the bundle was replaced.
    pub async fn repair_trust(&self) -> bool {
        let Some(der) = self.own_cert_der() else {
            return false;
        };
        let have = self.files.read(self.files.trust()).unwrap_or_default();
        if pki::issuer_of(&der, &have).is_some() {
            return false;
        }
        let mut addrs = self.identity.seeds.clone();
        addrs.extend(self.leader_addr());
        addrs.extend(
            NodeStore::new(self.db.clone())
                .list()
                .unwrap_or_default()
                .into_iter()
                .filter(|n| n.spec.role == NodeRole::Server && n.meta.id != self.identity.node_id)
                .filter_map(|n| n.status.advertise.map(|a| a.to_string())),
        );
        let mut seen = std::collections::HashSet::new();
        addrs.retain(|a| seen.insert(a.clone()));
        for addr in addrs {
            let Ok(bundle) = super::net::fetch_ca_untrusted(&addr).await else {
                continue;
            };
            let Some(ca) = issuer_cert(&der, &bundle) else {
                continue;
            };
            match pki::write_private(&self.files.trust(), ca.as_bytes())
                .map_err(other)
                .and_then(|_| self.reload_tls())
            {
                Ok(()) => {
                    tracing::warn!(
                        from = %addr,
                        "the installed CA bundle didn't hold the CA of this node's certificate: installed that CA"
                    );
                    return true;
                }
                Err(e) => {
                    tracing::warn!("installing the CA of this node's certificate: {}", e);
                    return false;
                }
            }
        }
        false
    }

    /// Step 3 (every node): get a certificate from the signing CA when ours is
    /// from another or close to expiry.
    pub async fn renew_if_needed(&self) -> Result<bool, ClusterError> {
        let cert_pem = self.files.read(self.files.cert())?;
        let der = pki::pem_bundle_ders(&cert_pem)?
            .into_iter()
            .next()
            .ok_or_else(|| other("no certificate"))?;
        let info = pki::inspect_node_cert(&der)?;
        let trust = self.files.read(self.files.trust())?;
        let stale_issuer = self
            .ca_state()
            .is_some_and(|st| issued_by_retiring_ca(&der, &st.trust_pem, &st.signing_fp));
        if !stale_issuer && pki::seconds_left(&info) > RENEW_BEFORE_SECS {
            return Ok(false);
        }
        let key = NodeKey::generate()?;
        let csr = key.csr(&[self.identity.advertise.ip()], &[])?;
        let r = self
            .post_any(
                "/cluster/v1/renew",
                json!({ "csr": csr }).to_string().into(),
            )
            .await?;
        if !r.status.is_success() {
            return Err(other(format!(
                "renewal refused: {} {}",
                r.status,
                String::from_utf8_lossy(&r.body)
            )));
        }
        let v: Value = serde_json::from_slice(&r.body).map_err(other)?;
        let cert = v["cert_pem"]
            .as_str()
            .ok_or_else(|| other("no certificate in the answer"))?;
        let trust = v["trust_pem"].as_str().unwrap_or(&trust);
        self.files.save_node_cert(cert, &key.key_pem(), trust)?;
        self.reload_tls()?;
        tracing::info!("node certificate renewed");
        Ok(true)
    }

    /// A certificate for this node's DPU chassis (spec/31-dpu.md §8.3) from
    /// the signing CA, for `csr`, the DPU's. Returns the certificate and
    /// the trust bundle; no key is involved here.
    pub async fn dpu_chassis_cert(&self, csr: &str) -> Result<(String, String), ClusterError> {
        let r = self
            .post_any(
                "/cluster/v1/dpu-chassis-cert",
                json!({ "csr": csr }).to_string().into(),
            )
            .await?;
        if !r.status.is_success() {
            return Err(other(format!(
                "DPU chassis certificate refused: {} {}",
                r.status,
                String::from_utf8_lossy(&r.body)
            )));
        }
        let v: Value = serde_json::from_slice(&r.body).map_err(other)?;
        let cert = v["cert_pem"]
            .as_str()
            .ok_or_else(|| other("no certificate in the answer"))?;
        let trust = v["trust_pem"]
            .as_str()
            .ok_or_else(|| other("no trust bundle in the answer"))?;
        Ok((cert.to_string(), trust.to_string()))
    }

    /// POST to the leader, or to a seed when this node has none of its own.
    pub async fn post_any(
        &self,
        path: &str,
        body: bytes::Bytes,
    ) -> Result<super::net::Reply, ClusterError> {
        if let Some(l) = self.leader_addr() {
            let _ = l;
            return self.post_leader(path, body).await.map_err(other);
        }
        let mut last = other("no server to ask");
        for seed in self.identity.seeds.clone() {
            let mut addr = seed;
            for _ in 0..2 {
                match self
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
                {
                    Ok(r) if r.status == hyper::StatusCode::MISDIRECTED_REQUEST => {
                        match serde_json::from_slice::<Value>(&r.body)
                            .ok()
                            .and_then(|v| v["leader"].as_str().map(String::from))
                        {
                            Some(l) if l != addr => addr = l,
                            _ => break,
                        }
                    }
                    Ok(r) => return Ok(r),
                    Err(e) => {
                        last = other(e);
                        break;
                    }
                }
            }
        }
        Err(last)
    }

    /// Step 4 and expiry (leader): retire old CAs when every node renewed or
    /// the grace is over; start a rotation a year before the CA expires.
    pub async fn ca_leader_tick(&self) {
        let Some(node) = &self.node else { return };
        if !node.is_leader() {
            return;
        }
        // A server that left since the last rotation started holds the key:
        // rotate, and keep retrying (a minute apart) until it works.
        if self.rotation_due() {
            let recent = self
                .ca_op
                .lock()
                .await
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60));
            if !recent {
                match self.rotate_if_due().await {
                    Some(Ok(_)) => tracing::warn!("rotated the CA after a server left"),
                    Some(Err(e)) => {
                        tracing::warn!("rotating the CA after a server left (will retry): {}", e)
                    }
                    // Another rotation covered it meanwhile.
                    None => {}
                }
            }
            return;
        }
        let _one = self.ca_op.lock().await;
        let Some(st) = self.ca_state() else {
            self.maybe_rotate_for_expiry().await;
            return;
        };
        if st.retiring.is_empty() {
            self.maybe_rotate_for_expiry().await;
            return;
        }
        let now = crate::tenancy::now();
        let nodes = NodeStore::new(self.db.clone()).list().unwrap_or_default();
        // A node's own certificate only: a DPU chassis's from the new CA
        // isn't the node renewing.
        let current = issued_by(&self.db, &st.signing_fp);
        let pending = nodes
            .iter()
            .filter(|n| !n.status.phase.is_tombstone())
            .any(|n| !current.contains(&n.meta.id) && n.meta.id != self.identity.node_id);
        let own_done = self.own_issuer_is(&st.signing_fp);
        if (pending || !own_done) && st.retire_at.is_none_or(|t| now < t) {
            return;
        }
        let mut next = st.clone();
        next.retiring.clear();
        next.retire_at = None;
        // Only the signing CA stays in the bundle.
        if let Some(own) = self.signing_ca() {
            next.trust_pem = own.cert_pem.clone();
        }
        // Only if the state is still the one this decision was made on.
        let r = self.db.write(
            Origin::Api,
            |tx| -> Result<bool, crate::store::StoreError> {
                let mut t = tx.open_table(TableId::CaBundle.definition())?;
                let cur: Option<CaState> = t
                    .get(STATE_KEY)?
                    .and_then(|v| serde_json::from_slice(v.value()).ok());
                if cur.as_ref() != Some(&st) {
                    return Ok(false);
                }
                t.insert(
                    STATE_KEY,
                    serde_json::to_vec(&next)
                        .map_err(|e| {
                            crate::store::StoreError::Io(std::io::Error::other(e.to_string()))
                        })?
                        .as_slice(),
                )?;
                Ok(true)
            },
        );
        match r {
            Ok(true) => tracing::warn!("CA rotation finished: the old CA is no longer trusted"),
            Ok(false) => {}
            Err(e) => tracing::warn!("retiring the old CA: {}", e),
        }
    }

    /// Leader: rotate if a server left that no rotation covers yet, deciding
    /// under the CA lock. The CA tick, a removal's own task and a token's
    /// settle can all see the same departure; deciding before the lock, the
    /// one that waited rotated again for a server already covered (#932).
    pub async fn rotate_if_due(&self) -> Option<Result<Rotated, ClusterError>> {
        let mut last = self.ca_op.lock().await;
        if !self.rotation_due() {
            return None;
        }
        let r = self.rotate_ca_locked(None, SYSTEM_CA).await;
        *last = r.is_err().then(std::time::Instant::now);
        Some(r)
    }

    /// Whether a server was retired (removed, forgotten, departed) after the
    /// current CA started signing: it may hold the key (§12.5).
    fn rotation_due(&self) -> bool {
        let st = self.ca_state();
        let since = st.as_ref().map(|s| s.started_at).unwrap_or(0);
        let covered = st.map(|s| s.covers).unwrap_or_default();
        self.retired_servers_since(since)
            .iter()
            .any(|n| !covered.contains(n))
    }

    /// Servers retired (their certificates denied as they left) at or after
    /// `since`: each may hold the CA key.
    fn retired_servers_since(&self, since: u64) -> Vec<String> {
        let nodes = NodeStore::new(self.db.clone()).list().unwrap_or_default();
        let Ok(txn) = self.db.begin_read() else {
            return Vec::new();
        };
        let Ok(t) = txn.open_table(TableId::NodeDenylist.definition()) else {
            return Vec::new();
        };
        let Ok(it) = t.iter() else { return Vec::new() };
        let rows: Vec<Value> = it
            .flatten()
            .filter_map(|(_, v)| serde_json::from_slice::<Value>(v.value()).ok())
            .collect();
        let mut out: Vec<String> = rows
            .iter()
            .filter(|d| {
                let node = d["node"].as_str().unwrap_or("");
                // Certificates replaced at a rejoin are no reason: the node is still a member.
                d["at"].as_u64().unwrap_or(0) >= since
                    && d["why"] != "replaced at rejoin"
                    && nodes.iter().any(|n| {
                        n.meta.id == node
                            && n.spec.role == NodeRole::Server
                            && n.status.phase.is_tombstone()
                    })
            })
            .filter_map(|d| d["node"].as_str().map(String::from))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Every server that has left, for a new rotation to cover.
    fn retired_servers(&self) -> Vec<String> {
        self.retired_servers_since(0)
    }

    /// The CA a token issued now must pin (§12.5): a rotation that is due
    /// (a server left) runs first, so the token names the CA that will
    /// sign, not one about to be replaced. The leader does it; another
    /// server asks the leader. On failure, the CA that signs now.
    pub async fn ca_for_token(&self) -> String {
        let Some(node) = &self.node else {
            return self.signing_fp();
        };
        if node.is_leader() {
            return self.settle_ca().await;
        }
        match self
            .post_leader("/cluster/v1/ca/settle", Bytes::new())
            .await
        {
            Ok(r) if r.status.is_success() => serde_json::from_slice::<Value>(&r.body)
                .ok()
                .and_then(|v| v["signing_fp"].as_str().map(String::from))
                .unwrap_or_else(|| self.signing_fp()),
            Ok(r) => {
                tracing::warn!("the leader did not settle the CA for a token: {}", r.status);
                self.signing_fp()
            }
            Err(e) => {
                tracing::warn!("asking the leader to settle the CA for a token: {}", e);
                self.signing_fp()
            }
        }
    }

    /// Leader: run a rotation that is due, under the same lock as the CA
    /// tick (so the two never both start one), and return the signing CA.
    pub async fn settle_ca(&self) -> String {
        match self.rotate_if_due().await {
            Some(Ok(_)) => tracing::warn!("rotated the CA before issuing a token: a server left"),
            Some(Err(e)) => tracing::warn!(
                "rotating the CA before issuing a token (the token keeps the current CA): {}",
                e
            ),
            None => {}
        }
        self.signing_fp()
    }

    fn own_issuer_is(&self, fp: &str) -> bool {
        let (Ok(cert), Ok(trust)) = (
            self.files.read(self.files.cert()),
            self.files.read(self.files.trust()),
        ) else {
            return false;
        };
        pki::pem_bundle_ders(&cert)
            .ok()
            .and_then(|d| d.into_iter().next())
            .and_then(|d| pki::issuer_of(&d, &trust))
            .is_some_and(|x| x == fp)
    }

    async fn maybe_rotate_for_expiry(&self) {
        let Some(ca) = self.signing_ca() else { return };
        let Ok(der) = pki::pem_bundle_ders(&ca.cert_pem).map(|mut v| v.remove(0)) else {
            return;
        };
        let Ok((_, c)) = x509_parser::parse_x509_certificate(&der) else {
            return;
        };
        if c.validity().not_after.timestamp() - (crate::tenancy::now() as i64) < ROTATE_BEFORE_SECS
            && let Err(e) = self.rotate_ca(None, SYSTEM_CA).await
        {
            tracing::warn!("rotating the CA before it expires: {}", e);
        }
    }

    /// Run on every node: install the bundle, renew certificates; and on the
    /// leader, finish rotations.
    pub fn start_ca_tasks(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3));
            let mut stop = me.stop_rx();
            loop {
                tokio::select! { _ = tick.tick() => {}, _ = stop.changed() => return }
                // A stop cancels work in flight: a runtime being replaced must let go of its files.
                let round = async {
                    me.repair_trust().await;
                    let c = me.clone();
                    let _ = tokio::task::spawn_blocking(move || c.trust_sync()).await;
                    if let Err(e) = me.renew_if_needed().await {
                        tracing::debug!("certificate renewal: {}", e);
                    }
                    me.ca_leader_tick().await;
                };
                tokio::select! { _ = round => {}, _ = stop.changed() => return }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node certificate from `ca`, as DER.
    fn cert_from(ca: &Ca) -> Vec<u8> {
        let key = NodeKey::generate().unwrap();
        let csr = key.csr(&[], &[]).unwrap();
        let (pem, _) = ca.sign_node(&csr, "n1", true, 1, &[]).unwrap();
        pki::pem_bundle_ders(&pem).unwrap().remove(0)
    }

    #[test]
    fn a_ca_state_older_than_the_node_certificate_is_not_acted_on() {
        // After a rotation both CAs carry the cluster's name: only the key
        // tells them apart.
        let old = Ca::generate("c1").unwrap();
        let new = Ca::generate("c1").unwrap();
        let (old_fp, new_fp) = (
            old.public_key_fingerprint().unwrap(),
            new.public_key_fingerprint().unwrap(),
        );
        let both = format!("{}{}", old.cert_pem, new.cert_pem);

        // glidex#631: a rejoined node holds a new-CA certificate, while its
        // replica still has the state from before the rotation: {old},
        // signing with old. Neither its bundle nor a renewal may follow it.
        let rejoined = cert_from(&new);
        assert!(state_behind_cert(&rejoined, &old.cert_pem));
        assert!(!issued_by_retiring_ca(&rejoined, &old.cert_pem, &old_fp));

        // Caught up: {new}, or {old, new} during the window, is installed.
        assert!(!state_behind_cert(&rejoined, &new.cert_pem));
        assert!(!state_behind_cert(&rejoined, &both));
        assert!(!issued_by_retiring_ca(&rejoined, &both, &new_fp));

        // A rotation's step 3 as before: an old-CA certificate, under
        // {old, new} signing with new, is renewed, and the bundle installed.
        let before = cert_from(&old);
        assert!(!state_behind_cert(&before, &both));
        assert!(issued_by_retiring_ca(&before, &both, &new_fp));
        assert!(!issued_by_retiring_ca(&before, &old.cert_pem, &old_fp));
    }

    #[test]
    fn only_the_ca_of_the_node_certificate_is_taken_from_an_unauthenticated_answer() {
        let old = Ca::generate("c1").unwrap();
        let new = Ca::generate("c1").unwrap();
        let other = Ca::generate("c1").unwrap();
        let mine = cert_from(&new);
        let fp = |pem: &str| pki::public_key_fingerprint(pem).unwrap();

        // glidex#638: the installed bundle is the pre-rotation CA, so it
        // doesn't hold the CA of this node's certificate.
        assert!(pki::issuer_of(&mine, &old.cert_pem).is_none());

        // The answer holds that CA among others: only it is taken.
        let answer = format!("{}{}{}", other.cert_pem, new.cert_pem, old.cert_pem);
        let got = issuer_cert(&mine, &answer).unwrap();
        assert_eq!(pki::pem_bundle_ders(&got).unwrap().len(), 1);
        assert_eq!(fp(&got), new.public_key_fingerprint().unwrap());
        assert!(pki::issuer_of(&mine, &got).is_some());

        // An answer without it (another cluster, or someone in the middle)
        // gives nothing to install.
        assert!(issuer_cert(&mine, &format!("{}{}", other.cert_pem, old.cert_pem)).is_none());
        assert!(issuer_cert(&mine, "").is_none());
    }
}
